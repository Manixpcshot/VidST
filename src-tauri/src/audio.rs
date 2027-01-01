//! WASAPI capture of the desktop output (loopback) and the microphone, plus the mixer.
//!
//! The split between *capturing* and *mixing* is the thing that makes this glitch-free, and it
//! is how OBS and Tinycorder do it:
//!
//! * A **capture thread** (one per channel) only reads packets from its endpoint and appends
//!   the samples to a buffer. It never decides when a block ends. A loopback endpoint sends
//!   nothing at all while the desktop is quiet, and a microphone sends a 10 ms packet that does
//!   not line up with the video clock — neither of which can be allowed to decide the timing of
//!   the audio track.
//! * A **mixer thread** follows the recording clock: every 10 ms it works out how many frames
//!   *should* have been produced by now and mixes exactly that many, padding with silence where
//!   an input had not delivered. The audio track therefore always has the length the video has,
//!   no matter how irregular the endpoints are.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use wasapi::{AudioClient, Direction, DeviceEnumerator, SampleType, StreamMode, WaveFormat};

use crate::format::{AudioDeviceInfo, MixerChannel, MixerChannelState};

/// Sample rate every source is converted to, and the rate the encoder is configured with.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channels in the mixed output.
pub const CHANNELS: u16 = 2;
/// A cushion of this many samples (10 ms) is kept in front of the mixer so a packet that
/// arrives a little late still lands in the right block. Without it every packet boundary that
/// fell short became a gap of silence — a click in the file.
const CUSHION: usize = SAMPLE_RATE as usize / 100 * CHANNELS as usize;
/// How far an input may run ahead of the clock before the excess is dropped: more than this is
/// delay nobody needs, left by a stall or by a device a little faster than the PC.
const MAX_LATENCY: usize = SAMPLE_RATE as usize / 10 * CHANNELS as usize;
/// Bound on what a single input may buffer, so a stalled mixer cannot grow memory.
const MAX_BUFFERED: usize = SAMPLE_RATE as usize * CHANNELS as usize * 2;
/// Blocks longer than this (a stalled mixer) place the audio at the end of the block, in its
/// own time, instead of at the start where it would be seconds early.
const MAX_IN_TIME: usize = SAMPLE_RATE as usize * CHANNELS as usize / 2;
/// A gap in the capture stream at least this long means the endpoint had nothing to give: the
/// meter drops to zero instead of holding the last packet's level.
const SILENT_AFTER: Duration = Duration::from_millis(50);
/// Meter fall rate, matching OBS's default peak meter (about 20 dB in 1.7 s).
const DECAY_DB_PER_SECOND: f32 = 11.76;
/// How long the peak marker stays before it starts falling too.
const HOLD: Duration = Duration::from_millis(1200);
/// The quietest level reported, used as "silence".
const FLOOR_DB: f32 = -96.0;
/// Limiter: how long the reduction is held, and how fast it is given back.
const LIMITER_HOLD: f32 = 0.05;
const LIMITER_RELEASE: f32 = 0.2;

/// Which endpoint a channel reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// Render endpoint, loopback: what the desktop is playing.
    Desktop,
    /// Capture endpoint: the microphone.
    Microphone,
}

impl SourceKind {
    fn direction(self) -> Direction {
        match self {
            SourceKind::Desktop => Direction::Render,
            SourceKind::Microphone => Direction::Capture,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SourceKind::Desktop => "Desktop Audio",
            SourceKind::Microphone => "Microphone",
        }
    }

    fn mixer_channel(self) -> MixerChannel {
        match self {
            SourceKind::Desktop => MixerChannel::DesktopAudio,
            SourceKind::Microphone => MixerChannel::Microphone,
        }
    }
}

/// Per-channel mixer settings, readable and writable while a recording is running.
#[derive(Debug, Clone)]
pub struct ChannelSettings {
    /// Capture this channel at all.
    pub enabled: bool,
    /// Endpoint id, or empty for the system default.
    pub device_id: String,
    /// Linear gain, 0.0 ..= 2.0 (1.0 is 0 dB).
    pub volume: f32,
    pub muted: bool,
}

impl Default for ChannelSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            device_id: String::new(),
            volume: 1.0,
            muted: false,
        }
    }
}

/// A metered level in dB, with OBS-style decay and a hold marker.
struct Level {
    peak: AtomicU32,
    hold: AtomicU32,
    hold_until: Mutex<Instant>,
    last: Mutex<Instant>,
}

impl Level {
    fn new() -> Self {
        Self {
            peak: AtomicU32::new(FLOOR_DB.to_bits()),
            hold: AtomicU32::new(FLOOR_DB.to_bits()),
            hold_until: Mutex::new(Instant::now()),
            last: Mutex::new(Instant::now()),
        }
    }

    fn record(&self, db: f32) {
        let now = Instant::now();
        let mut last = self.last.lock();
        let elapsed = now.duration_since(*last).as_secs_f32().min(0.5);
        *last = now;
        drop(last);

        let previous = f32::from_bits(self.peak.load(Ordering::Relaxed));
        let decayed = (previous - DECAY_DB_PER_SECOND * elapsed).max(FLOOR_DB);
        let next = db.max(decayed).max(FLOOR_DB);
        self.peak.store(next.to_bits(), Ordering::Relaxed);

        let mut until = self.hold_until.lock();
        let hold = f32::from_bits(self.hold.load(Ordering::Relaxed));
        if db >= hold {
            self.hold.store(db.to_bits(), Ordering::Relaxed);
            *until = now + HOLD;
        } else if now > *until {
            let next_hold = (hold - DECAY_DB_PER_SECOND * elapsed).max(FLOOR_DB);
            self.hold.store(next_hold.to_bits(), Ordering::Relaxed);
        }
    }

    /// Drops the meter to silence, for a channel that stopped or is disabled.
    fn clear(&self) {
        self.peak.store(FLOOR_DB.to_bits(), Ordering::Relaxed);
        self.hold.store(FLOOR_DB.to_bits(), Ordering::Relaxed);
    }

    fn read(&self) -> (Option<f32>, Option<f32>) {
        let peak = f32::from_bits(self.peak.load(Ordering::Relaxed));
        let hold = f32::from_bits(self.hold.load(Ordering::Relaxed));
        if peak <= FLOOR_DB + 0.01 {
            (None, None)
        } else {
            (Some(peak), Some(hold.max(peak)))
        }
    }
}

/// What a capture thread hands to the mixer.
struct InputShared {
    /// Captured samples waiting to be mixed, interleaved stereo.
    buffer: Mutex<VecDeque<f32>>,
    /// Set while the capture thread reads this input.
    active: AtomicBool,
}

impl InputShared {
    fn new() -> Self {
        Self {
            buffer: Mutex::new(VecDeque::new()),
            active: AtomicBool::new(false),
        }
    }
}

/// State shared between the capture threads, the mixer and the commands.
struct EngineShared {
    stop: AtomicBool,
    desktop: Mutex<ChannelSettings>,
    microphone: Mutex<ChannelSettings>,
    desktop_level: Level,
    microphone_level: Level,
    desktop_input: Arc<InputShared>,
    microphone_input: Arc<InputShared>,
    /// Bumped when a device id changes so its capture thread reopens the endpoint.
    desktop_generation: AtomicU64,
    microphone_generation: AtomicU64,
    /// Name of the endpoint actually in use, per channel.
    desktop_device: Mutex<Option<String>>,
    microphone_device: Mutex<Option<String>>,
    /// Where mixed blocks go while recording.
    sink: Mutex<Option<SyncSender<Vec<i16>>>>,
    /// When the current recording started, so the mixer can follow its clock.
    recording_started: Mutex<Option<Instant>>,
}

impl EngineShared {
    fn settings(&self, kind: SourceKind) -> ChannelSettings {
        match kind {
            SourceKind::Desktop => self.desktop.lock().clone(),
            SourceKind::Microphone => self.microphone.lock().clone(),
        }
    }

    fn level(&self, kind: SourceKind) -> &Level {
        match kind {
            SourceKind::Desktop => &self.desktop_level,
            SourceKind::Microphone => &self.microphone_level,
        }
    }

    fn input(&self, kind: SourceKind) -> &Arc<InputShared> {
        match kind {
            SourceKind::Desktop => &self.desktop_input,
            SourceKind::Microphone => &self.microphone_input,
        }
    }

    fn device_name(&self, kind: SourceKind) -> Option<String> {
        match kind {
            SourceKind::Desktop => self.desktop_device.lock().clone(),
            SourceKind::Microphone => self.microphone_device.lock().clone(),
        }
    }

    fn set_device_name(&self, kind: SourceKind, name: Option<String>) {
        match kind {
            SourceKind::Desktop => *self.desktop_device.lock() = name,
            SourceKind::Microphone => *self.microphone_device.lock() = name,
        }
    }

    fn generation(&self, kind: SourceKind) -> u64 {
        match kind {
            SourceKind::Desktop => self.desktop_generation.load(Ordering::Relaxed),
            SourceKind::Microphone => self.microphone_generation.load(Ordering::Relaxed),
        }
    }
}

/// The always-on audio engine: two capture threads and the mixer.
pub struct AudioEngine {
    shared: Arc<EngineShared>,
    captures: Vec<JoinHandle<()>>,
    mixer: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Starts the engine with the given channel settings.
    pub fn start(desktop: ChannelSettings, microphone: ChannelSettings) -> Self {
        let shared = Arc::new(EngineShared {
            stop: AtomicBool::new(false),
            desktop: Mutex::new(desktop),
            microphone: Mutex::new(microphone),
            desktop_level: Level::new(),
            microphone_level: Level::new(),
            desktop_input: Arc::new(InputShared::new()),
            microphone_input: Arc::new(InputShared::new()),
            desktop_generation: AtomicU64::new(0),
            microphone_generation: AtomicU64::new(0),
            desktop_device: Mutex::new(None),
            microphone_device: Mutex::new(None),
            sink: Mutex::new(None),
            recording_started: Mutex::new(None),
        });

        // One capture thread per channel: a stalled or slow endpoint can only affect itself.
        let mut captures = Vec::new();
        for kind in [SourceKind::Desktop, SourceKind::Microphone] {
            let shared = shared.clone();
            captures.push(
                thread::Builder::new()
                    .name(format!("audio-capture-{}", kind.label()))
                    .spawn(move || capture_loop(shared, kind))
                    .expect("spawn audio capture thread"),
            );
        }

        let mixer = thread::Builder::new()
            .name("audio-mixer".into())
            .spawn({
                let shared = shared.clone();
                move || mix_loop(shared)
            })
            .ok();

        Self {
            shared,
            captures,
            mixer,
        }
    }

    /// Whether a channel is currently capturing.
    pub fn is_enabled(&self, kind: SourceKind) -> bool {
        self.shared.settings(kind).enabled
    }

    /// Applies `change` to a channel's settings, leaving the other fields untouched.
    ///
    /// A changed device takes effect immediately: its capture thread notices the bumped
    /// generation and reopens the endpoint.
    pub fn update(&self, kind: SourceKind, change: impl FnOnce(&mut ChannelSettings)) {
        let (slot, generation) = match kind {
            SourceKind::Desktop => (&self.shared.desktop, &self.shared.desktop_generation),
            SourceKind::Microphone => (&self.shared.microphone, &self.shared.microphone_generation),
        };
        let mut slot = slot.lock();
        let previous_device = slot.device_id.clone();
        change(&mut slot);
        if slot.device_id != previous_device {
            generation.fetch_add(1, Ordering::Relaxed);
            drop(slot);
            self.shared.level(kind).clear();
            self.shared.set_device_name(kind, None);
            self.shared.input(kind).buffer.lock().clear();
        }
    }

    /// Sets the fader position (linear gain) of a channel.
    pub fn set_volume(&self, kind: SourceKind, volume: f32) {
        let volume = volume.clamp(0.0, 2.0);
        self.update(kind, |settings| settings.volume = volume);
    }

    /// Mutes or unmutes a channel.
    pub fn set_muted(&self, kind: SourceKind, muted: bool) {
        self.update(kind, |settings| settings.muted = muted);
    }

    /// Enables or disables capture on a channel.
    pub fn set_enabled(&self, kind: SourceKind, enabled: bool) {
        self.update(kind, |settings| settings.enabled = enabled);
    }

    /// Points a channel at a different endpoint. An empty id means the system default.
    pub fn set_device(&self, kind: SourceKind, device_id: String) {
        self.update(kind, |settings| settings.device_id = device_id);
    }

    /// Starts handing mixed blocks to `sink`. The recording clock starts now, so the mixer
    /// produces audio in step with the video the encoder is about to receive.
    pub fn attach_sink(&self, sink: SyncSender<Vec<i16>>) -> AudioSink {
        {
            let mut start = self.shared.recording_started.lock();
            *start = Some(Instant::now());
        }
        *self.shared.sink.lock() = Some(sink);
        AudioSink {
            shared: self.shared.clone(),
        }
    }

    /// Snapshot of both channels for the mixer UI.
    pub fn channels(&self) -> Vec<MixerChannelState> {
        [SourceKind::Desktop, SourceKind::Microphone]
            .into_iter()
            .map(|kind| {
                let settings = self.shared.settings(kind);
                let (peak_db, hold_db) = self.shared.level(kind).read();
                let device = self.shared.device_name(kind);
                MixerChannelState {
                    channel: kind.mixer_channel(),
                    label: kind.label().to_string(),
                    volume: settings.volume,
                    muted: settings.muted,
                    peak_db,
                    hold_db,
                    active: settings.enabled && self.shared.input(kind).active.load(Ordering::Relaxed),
                    device,
                    input_peak_db: peak_db,
                }
            })
            .collect()
    }

    /// Stops the capture threads and the mixer.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        // Wake a capture thread that is parked on its event wait.
        for kind in [SourceKind::Desktop, SourceKind::Microphone] {
            self.shared.input(kind).active.store(false, Ordering::Relaxed);
        }
        for handle in self.captures.drain(..) {
            let _ = handle.join();
        }
        if let Some(handle) = self.mixer.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Keeps mixed blocks flowing into a recording. Dropping it detaches the sink.
pub struct AudioSink {
    shared: Arc<EngineShared>,
}

impl Drop for AudioSink {
    fn drop(&mut self) {
        *self.shared.sink.lock() = None;
        *self.shared.recording_started.lock() = None;
    }
}

/// Lists the active playback devices (desktop audio endpoints).
pub fn list_output_devices() -> Vec<AudioDeviceInfo> {
    list_devices(Direction::Render)
}

/// Lists the active recording devices (microphone endpoints).
pub fn list_input_devices() -> Vec<AudioDeviceInfo> {
    list_devices(Direction::Capture)
}

fn list_devices(direction: Direction) -> Vec<AudioDeviceInfo> {
    // COM is per-thread, so keep enumeration off the caller's thread.
    thread::spawn(move || -> Vec<AudioDeviceInfo> {
        let _ = wasapi::initialize_mta();
        let Ok(enumerator) = DeviceEnumerator::new() else {
            return Vec::new();
        };
        let default_id = enumerator
            .get_default_device(direction)
            .and_then(|d| d.get_id())
            .ok();
        let Ok(collection) = enumerator.get_device_collection(direction) else {
            return Vec::new();
        };
        collection
            .into_iter()
            .flatten()
            .filter_map(|device| {
                let id = device.get_id().ok()?;
                let name = device.get_friendlyname().ok()?;
                Some(AudioDeviceInfo {
                    is_default: default_id.as_deref() == Some(id.as_str()),
                    id,
                    name,
                })
            })
            .collect()
    })
    .join()
    .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// Capture: one thread per channel, only ever reading packets
// ---------------------------------------------------------------------------------------

fn capture_loop(shared: Arc<EngineShared>, kind: SourceKind) {
    let _ = wasapi::initialize_mta();

    let mut opened: Option<Speaker> = None;
    let mut seen_generation = u64::MAX;
    let mut retry_at = Instant::now();

    while !shared.stop.load(Ordering::Relaxed) {
        let settings = shared.settings(kind);
        let generation = shared.generation(kind);
        let input = shared.input(kind);

        if !settings.enabled {
            if opened.take().is_some() {
                shared.level(kind).clear();
                shared.set_device_name(kind, None);
                input.active.store(false, Ordering::Relaxed);
                input.buffer.lock().clear();
                seen_generation = u64::MAX;
            }
            thread::sleep(Duration::from_millis(50));
            continue;
        }

        // (Re)open on first use, when the device changed, or after a failed attempt.
        if opened.is_none() && (seen_generation != generation || Instant::now() >= retry_at) {
            seen_generation = generation;
            match Speaker::open(kind, &settings.device_id) {
                Ok((speaker, name)) => {
                    shared.set_device_name(kind, Some(name));
                    input.active.store(true, Ordering::Relaxed);
                    opened = Some(speaker);
                }
                Err(e) => {
                    eprintln!("[vidst] {} unavailable: {e}", kind.label());
                    shared.set_device_name(kind, None);
                    shared.level(kind).clear();
                    input.active.store(false, Ordering::Relaxed);
                    // Do not spin on a device that refuses to open.
                    retry_at = Instant::now() + Duration::from_secs(1);
                    thread::sleep(Duration::from_millis(100));
                    continue;
                }
            }
        }

        let Some(speaker) = opened.as_mut() else {
            thread::sleep(Duration::from_millis(20));
            continue;
        };

        read_packets(speaker, &shared, kind, input);
    }
}

/// Reads every packet the endpoint has ready and appends it to the channel's buffer.
fn read_packets(speaker: &mut Speaker, shared: &EngineShared, kind: SourceKind, input: &InputShared) {
    let mut fresh: Vec<f32> = Vec::new();

    // Every packet waiting, not one per wake-up: otherwise a delay is never caught up.
    loop {
        let before = speaker.raw.len();
        match speaker.capture.read_from_device_to_deque(&mut speaker.raw) {
            Ok(_) => {}
            Err(_) => break,
        }
        if speaker.raw.len() == before {
            break;
        }
        let usable = speaker.raw.len() / 4 * 4;
        if usable == 0 {
            continue;
        }
        let bytes: Vec<u8> = speaker.raw.drain(..usable).collect();
        for chunk in bytes.chunks_exact(4) {
            let sample = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
            // A NaN or infinite sample would poison the mix, so clean it out here.
            fresh.push(if sample.is_finite() { sample } else { 0.0 });
        }
    }

    if fresh.is_empty() {
        // A loopback delivers nothing at all while the desktop is quiet, so this is silence —
        // not a dropped packet — and the meter has to fall to zero. The mix buffer is left
        // alone: clearing it here would throw away the cushion the mixer relies on and cut the
        // first packets of the next sound off their start.
        if speaker.last_data.elapsed() >= SILENT_AFTER {
            shared.level(kind).clear();
        }
    } else {
        // The meter follows the raw input, before the fader, like OBS shows it.
        let mut peak = 0.0f32;
        for sample in &fresh {
            let level = sample.abs();
            if level > peak {
                peak = level;
            }
        }
        let db = if peak <= 0.0 {
            FLOOR_DB
        } else {
            (20.0 * peak.log10()).max(FLOOR_DB)
        };
        shared.level(kind).record(db);

        let settings = shared.settings(kind);
        if !settings.muted {
            let gain = settings.volume;
            let mut buffer = input.buffer.lock();
            buffer.extend(fresh.iter().map(|s| s * gain));
            // Bound latency: a device far ahead of the clock must not build a backlog.
            let excess = buffer.len().saturating_sub(MAX_BUFFERED);
            if excess > 0 {
                buffer.drain(..excess);
            }
        }
        // A muted channel still consumes its packets, it just contributes nothing: the audio
        // track has to keep its length so the encoder's sample clock stays with the video.
        speaker.last_data = Instant::now();
    }

    // Wait for the next packet. A microphone signals an event every period; a loopback has to
    // be polled. Looking every 10 ms (5 ms is half-detection against 10 ms packets) keeps the
    // first packets of a new sound from waiting too long.
    match speaker.event.as_ref() {
        Some(event) => {
            let _ = event.wait_for_event(10);
        }
        None => {
            let period = if speaker.last_data.elapsed() >= SILENT_AFTER {
                Duration::from_millis(10)
            } else {
                Duration::from_millis(5)
            };
            thread::sleep(period);
        }
    }
}

/// One open WASAPI capture stream.
struct Speaker {
    client: AudioClient,
    capture: wasapi::AudioCaptureClient,
    /// Only event-driven streams get a handle; `SetEventHandle` is not meant for the polling
    /// loopback stream and can fail there.
    event: Option<wasapi::Handle>,
    /// Bytes read from the device but not yet turned into samples.
    raw: VecDeque<u8>,
    /// When this source last delivered real data.
    last_data: Instant,
}

impl Speaker {
    fn open(kind: SourceKind, device_id: &str) -> Result<(Self, String), String> {
        let direction = kind.direction();
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;
        let device = if device_id.is_empty() {
            enumerator
                .get_default_device(direction)
                .map_err(|e| e.to_string())?
        } else {
            enumerator
                .get_device(device_id)
                .map_err(|e| format!("{e}"))?
        };
        let name = device
            .get_friendlyname()
            .unwrap_or_else(|_| kind.label().to_string());
        let mut client = device.get_iaudioclient().map_err(|e| e.to_string())?;

        let format = WaveFormat::new(
            32,
            32,
            SampleType::Float,
            SAMPLE_RATE as usize,
            CHANNELS as usize,
            None,
        );

        // A microphone always sends packets (silence too), every 10 ms: woken when each one is
        // ready instead of looking every few ms. Desktop sound is still polled: its loopback
        // sends nothing while nothing plays.
        let mode = match kind {
            SourceKind::Desktop => StreamMode::PollingShared {
                autoconvert: true,
                buffer_duration_hns: 1_000_000,
            },
            SourceKind::Microphone => StreamMode::EventsShared {
                autoconvert: true,
                buffer_duration_hns: 1_000_000,
            },
        };

        client
            .initialize_client(&format, Direction::Capture, mode, None)
            .map_err(|e| e.to_string())?;

        let event = match mode {
            StreamMode::EventsShared { .. } => {
                Some(client.set_get_eventhandle().map_err(|e| e.to_string())?)
            }
            _ => None,
        };
        let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
        client.start_stream().map_err(|e| e.to_string())?;

        Ok((
            Self {
                client,
                capture,
                event,
                raw: VecDeque::new(),
                last_data: Instant::now(),
            },
            name,
        ))
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
    }
}

// ---------------------------------------------------------------------------------------
// Mixer: driven by the recording clock, pads whatever is missing
// ---------------------------------------------------------------------------------------

/// Where an input stands relative to the mixer, and how to correct a clock that drifts.
#[derive(Clone)]
struct Backlog {
    /// The least this input had left after a block, over the last second.
    least: usize,
    /// How many samples have been mixed since that window started.
    mixed: usize,
    /// Whether the input has sound waiting to go on with. One that ran dry waits for a block
    /// and a cushion before it is mixed again, so a packet that arrives a little late does not
    /// end up as a gap of silence in the middle of a block.
    primed: bool,
    /// What the input had left after the last block, to tell when nothing more came.
    left: usize,
    /// For how many samples nothing more has come.
    waited: usize,
    /// Frames taken fewer (or more) than a block has, stretched (or squeezed) to fill it, for a
    /// device whose clock is a little slower or faster than the PC's.
    stretch: isize,
}

impl Backlog {
    /// For an input whose buffer was just emptied, as when the mixer starts.
    fn dry() -> Self {
        Self {
            primed: false,
            ..Self::default()
        }
    }
}

impl Default for Backlog {
    fn default() -> Self {
        Self {
            least: usize::MAX,
            mixed: 0,
            primed: true,
            left: 0,
            waited: 0,
            stretch: 0,
        }
    }
}

/// Limits interleaved stereo to full scale with a shared gain, so loud overlaps do not clip
/// flat (a hard clip is audible as distortion, and it was what the mix used to do).
struct Limiter {
    gain: f32,
    hold: u32,
    release: f32,
}

impl Limiter {
    fn new() -> Self {
        Self {
            gain: 1.0,
            hold: 0,
            release: 1.0 - (-1.0 / (LIMITER_RELEASE * SAMPLE_RATE as f32)).exp(),
        }
    }

    fn process(&mut self, mix: &mut [f32]) -> bool {
        let mut over = false;
        for frame in mix.chunks_mut(CHANNELS as usize) {
            let peak = frame.iter().fold(0.0f32, |p, s| p.max(s.abs()));
            let fit = if peak > 1.0 { 1.0 / peak } else { 1.0 };
            over |= peak > 1.0;
            if fit <= self.gain {
                if fit < 1.0 {
                    self.hold = (LIMITER_HOLD * SAMPLE_RATE as f32) as u32;
                }
                self.gain = fit;
            } else if self.hold > 0 {
                self.hold -= 1;
            } else {
                self.gain += (fit - self.gain) * self.release;
            }
            if self.gain < 1.0 {
                frame.iter_mut().for_each(|s| *s *= self.gain);
            }
        }
        over
    }
}

/// The mixer thread. It waits for a recording to start, then produces exactly the number of
/// samples the elapsed recording time calls for.
fn mix_loop(shared: Arc<EngineShared>) {
    let mut produced: u64 = 0;
    let mut mix: Vec<f32> = Vec::new();
    let mut backlogs = [Backlog::dry(), Backlog::dry()];
    let mut limiter = Limiter::new();
    let mut attached = false;

    while !shared.stop.load(Ordering::Relaxed) {
        let recording = shared.sink.lock().is_some();
        if !recording {
            // Nothing wants audio: idle cheaply and forget where the clock was.
            attached = false;
            produced = 0;
            backlogs = [Backlog::dry(), Backlog::dry()];
            thread::sleep(Duration::from_millis(20));
            continue;
        }

        // The clock is read for the first time here, not when the sink was attached: a recording
        // can start and be abandoned in the few milliseconds before this thread wakes, and the
        // elapsed time of that attempt must not be mixed into the next one.
        if !attached {
            if shared.recording_started.lock().is_none() {
                thread::sleep(Duration::from_millis(5));
                continue;
            }
            attached = true;
            produced = 0;
            backlogs = [Backlog::dry(), Backlog::dry()];
            // Drop what was buffered before the recording began: it is not part of it.
            for kind in [SourceKind::Desktop, SourceKind::Microphone] {
                shared.input(kind).buffer.lock().clear();
            }
        }

        // One mixing tick: three times finer than the 30 ms OBS mixes at, so a late packet
        // still lands inside the tick it belongs to.
        thread::sleep(Duration::from_millis(10));

        // The same clock the video frames are stamped with.
        let Some(start) = *shared.recording_started.lock() else {
            continue;
        };

        // How many samples the recording's clock calls for by now, and how many are still due.
        let due = (start.elapsed().as_secs_f64() * SAMPLE_RATE as f64) as u64;
        let frames_due = due.saturating_sub(produced);
        if frames_due == 0 {
            continue;
        }
        produced = due;
        // A stall longer than a second is history, not audio: catch up by at most that much.
        // Only an actual catch-up is cut — never the first block, which bounds how far the
        // audio may run ahead of the picture — so a recording of a fraction of a second keeps
        // its whole audio track instead of losing the tail with the video.
        let frames_due = if produced > 0 {
            frames_due.min(SAMPLE_RATE as u64)
        } else {
            frames_due
        };
        let samples = frames_due as usize * CHANNELS as usize;

        mix_block(&shared, samples, &mut mix, &mut backlogs);
        limiter.process(&mut mix);

        let Some(sink) = shared.sink.lock().clone() else {
            continue;
        };
        let block: Vec<i16> = mix
            .iter()
            .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
            .collect();

        // The channel is bounded: when the encoder is behind this waits instead of dropping
        // audio. It gives up as soon as the recording stops, so shutdown never hangs.
        let mut pending = block;
        loop {
            match sink.try_send(pending) {
                Ok(()) => break,
                Err(TrySendError::Full(returned)) => {
                    if shared.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    pending = returned;
                    thread::sleep(Duration::from_millis(2));
                }
                Err(TrySendError::Disconnected(_)) => break,
            }
        }
    }
}

/// Mixes exactly `samples` (a multiple of the channel count) out of the two inputs.
///
/// Anything an input cannot supply is silence — never a gap in the timeline, because the
/// encoder stamps audio by sample count: the number of samples sent *is* the audio's clock.
fn mix_block(shared: &EngineShared, samples: usize, out: &mut Vec<f32>, backlogs: &mut [Backlog; 2]) {
    out.clear();
    out.resize(samples, 0.0);

    for (index, kind) in [SourceKind::Desktop, SourceKind::Microphone].into_iter().enumerate() {
        let input = shared.input(kind);
        let backlog = &mut backlogs[index];
        let mut buf = input.buffer.lock();

        // Bound latency at once if a device delivers far faster than the clock.
        let excess = buf.len().saturating_sub(samples + MAX_LATENCY);
        if excess > 0 {
            buf.drain(..excess);
        }

        // A short sound that never fills a block and a cushion is mixed once nothing more comes.
        if !backlog.primed {
            let waiting = !buf.is_empty() && buf.len() == backlog.left;
            backlog.waited = if waiting { backlog.waited + samples } else { 0 };
            backlog.primed = buf.len() >= samples + CUSHION || backlog.waited >= samples + CUSHION;
        }
        if backlog.stretch != 0 && backlog.primed && buf.len() >= samples + 2 * CHANNELS as usize {
            stretch_block(&mut buf, samples / CHANNELS as usize, backlog.stretch);
        }

        let take = if backlog.primed { buf.len().min(samples) } else { 0 };
        // Ran dry: it waits for a cushion again before going on.
        backlog.primed &= take == samples;

        // A block longer than an input can hold follows a stall of the mixer (a disk that did
        // not answer): what is left is the newest sound, which goes at the block's end, in its
        // time, instead of at the start where it would be seconds early.
        let at = if samples > MAX_IN_TIME { samples - take } else { 0 };
        for (slot, sample) in (at..).zip(buf.drain(..take)) {
            out[slot] += sample;
        }

        // Once a second, give back the delay that was never needed, keeping a cushion.
        backlog.least = backlog.least.min(buf.len());
        backlog.mixed += samples;
        if !backlog.primed {
            // Nothing in hand between two sounds says nothing of the clock.
            backlog.least = usize::MAX;
            backlog.mixed = 0;
            backlog.stretch = 0;
        }
        if backlog.mixed >= SAMPLE_RATE as usize * CHANNELS as usize {
            let extra = if backlog.least > CUSHION + 2 * CUSHION {
                backlog.least - CUSHION
            } else {
                0
            };
            let extra = extra - extra % CHANNELS as usize;
            if extra > 0 {
                buf.drain(..extra);
            }
            // The clocks of the device and the PC are never quite the same: what is in hand
            // slowly runs out (a gap) or grows (a cut). One frame a block is 0.2 %, which is
            // not heard.
            backlog.stretch = match backlog.least {
                least if least < CUSHION / 2 => 1,
                least if extra == 0 && least > CUSHION + CUSHION / 2 => -1,
                _ => 0,
            };
            backlog.least = usize::MAX;
            backlog.mixed = 0;
        }
        backlog.left = buf.len();
    }
}

/// Makes the first `frames - stretch` frames of `buf` be `frames`, so a device and the PC clock
/// can be kept together without dropping or repeating whole blocks.
fn stretch_block(buf: &mut VecDeque<f32>, frames: usize, stretch: isize) {
    let from = frames.saturating_add_signed(-stretch);
    if from == 0 || from == frames {
        return;
    }
    let channels = CHANNELS as usize;
    let available = buf.len() / channels;
    if available < frames.max(from) {
        return;
    }
    let block: Vec<f32> = (0..frames * channels)
        .map(|i| {
            let frame = i / channels;
            let channel = i % channels;
            let place = frame as f32 * from as f32 / frames as f32;
            let base = place.floor() as usize;
            let next = (base + 1).min(from - 1);
            let fraction = place - place.floor();
            buf[base * channels + channel] * (1.0 - fraction) + buf[next * channels + channel] * fraction
        })
        .collect();
    buf.drain(..from * channels);
    for sample in block.into_iter().rev() {
        buf.push_front(sample);
    }
}

/// Converts a linear gain to decibels, for the UI's numeric readout.
pub fn gain_to_db(gain: f32) -> f32 {
    if gain <= 0.0001 {
        FLOOR_DB
    } else {
        (20.0 * gain.log10()).max(FLOOR_DB)
    }
}
