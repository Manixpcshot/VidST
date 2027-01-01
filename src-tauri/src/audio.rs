//! WASAPI capture of the desktop output (loopback) and the microphone.
//!
//! Like OBS, the mixer runs for as long as the app does: every channel is opened, its level is
//! metered continuously, and blocks are only handed to the encoder while a recording is
//! running. That is what lets the UI show a live mixer (fader position, moving meter, mute)
//! before the user ever presses record.
//!
//! Every enabled source opens in shared mode with automatic format conversion to 48 kHz
//! stereo 32-bit float, and the blocks are mixed down to interleaved stereo 16-bit PCM — the
//! format the Media Foundation AAC encoder takes.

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
/// Frames in one mixing block (10 ms), which is also the granularity the encoder receives.
const BLOCK_FRAMES: usize = SAMPLE_RATE as usize / 100;
/// Samples per mixing block (frames × channels).
const BLOCK_SAMPLES: usize = BLOCK_FRAMES * CHANNELS as usize;
/// Wall-clock duration of one mixing block.
const BLOCK_DURATION: Duration = Duration::from_millis(10);
/// How long a source may deliver nothing before silence is manufactured for it. A loopback
/// endpoint sends nothing at all while the desktop is quiet, which would otherwise stall the
/// mix and (because the encoder stamps audio by sample count) pull the sound out of step.
const SILENCE_AFTER: Duration = Duration::from_millis(40);
/// Meter fall rate, mirroring OBS's default peak meter (about 20 dB in 1.7 s).
const DECAY_DB_PER_SECOND: f32 = 11.76;
/// How long the peak marker stays before it starts falling too.
const HOLD: Duration = Duration::from_millis(1200);
/// The quietest level we report, used as "silence".
const FLOOR_DB: f32 = -96.0;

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

/// State shared between the audio thread and the commands that read or change the mixer.
struct EngineShared {
    stop: AtomicBool,
    /// True while an encoder is listening, so blocks are only mixed when they are wanted.
    recording: AtomicBool,
    desktop: Mutex<ChannelSettings>,
    microphone: Mutex<ChannelSettings>,
    desktop_level: Level,
    microphone_level: Level,
    /// Bumped when a device id changes so the thread reopens that endpoint.
    desktop_generation: AtomicU64,
    microphone_generation: AtomicU64,
    /// Name of the endpoint actually in use, per channel.
    desktop_device: Mutex<Option<String>>,
    microphone_device: Mutex<Option<String>>,
    /// Where mixed blocks go while recording.
    sink: Mutex<Option<SyncSender<Vec<i16>>>>,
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

    fn device_name(&self, kind: SourceKind) -> Option<String> {
        match kind {
            SourceKind::Desktop => self.desktop_device.lock().clone(),
            SourceKind::Microphone => self.microphone_device.lock().clone(),
        }
    }

    fn generation(&self, kind: SourceKind) -> u64 {
        match kind {
            SourceKind::Desktop => self.desktop_generation.load(Ordering::Relaxed),
            SourceKind::Microphone => self.microphone_generation.load(Ordering::Relaxed),
        }
    }
}

/// The always-on audio mixer. Dropping it stops the capture thread.
pub struct AudioEngine {
    shared: Arc<EngineShared>,
    handle: Option<JoinHandle<()>>,
}

impl AudioEngine {
    /// Starts the mixer with the given channel settings.
    pub fn start(desktop: ChannelSettings, microphone: ChannelSettings) -> Self {
        let shared = Arc::new(EngineShared {
            stop: AtomicBool::new(false),
            recording: AtomicBool::new(false),
            desktop: Mutex::new(desktop),
            microphone: Mutex::new(microphone),
            desktop_level: Level::new(),
            microphone_level: Level::new(),
            desktop_generation: AtomicU64::new(0),
            microphone_generation: AtomicU64::new(0),
            desktop_device: Mutex::new(None),
            microphone_device: Mutex::new(None),
            sink: Mutex::new(None),
        });

        let handle = thread::spawn({
            let shared = shared.clone();
            move || run(shared)
        });

        Self {
            shared,
            handle: Some(handle),
        }
    }

    /// Whether a channel is currently capturing.
    pub fn is_enabled(&self, kind: SourceKind) -> bool {
        self.shared.settings(kind).enabled
    }

    /// Applies `change` to a channel's settings, leaving the other fields untouched.
    ///
    /// A changed device takes effect immediately: the capture thread notices the bumped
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
            *match kind {
                SourceKind::Desktop => self.shared.desktop_device.lock(),
                SourceKind::Microphone => self.shared.microphone_device.lock(),
            } = None;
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

    /// Starts handing mixed blocks to `sink`. The returned guard removes the sink when dropped.
    pub fn attach_sink(&self, sink: SyncSender<Vec<i16>>) -> AudioSink {
        *self.shared.sink.lock() = Some(sink);
        self.shared.recording.store(true, Ordering::Relaxed);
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
                    active: settings.enabled && device.is_some(),
                    device,
                    input_peak_db: peak_db,
                }
            })
            .collect()
    }

    /// Stops the capture thread.
    pub fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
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
        self.shared.recording.store(false, Ordering::Relaxed);
        *self.shared.sink.lock() = None;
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

/// The capture thread: opens whatever is enabled and mixes it.
fn run(shared: Arc<EngineShared>) {
    let _ = wasapi::initialize_mta();

    let mut desktop: Option<Speaker> = None;
    let mut microphone: Option<Speaker> = None;
    let mut desktop_generation = u64::MAX;
    let mut microphone_generation = u64::MAX;

    let mut last_tick = Instant::now();

    while !shared.stop.load(Ordering::Relaxed) {
        // ---- open, reopen or close each channel to match its settings ---------------------
        for kind in [SourceKind::Desktop, SourceKind::Microphone] {
            let settings = shared.settings(kind);
            let generation = shared.generation(kind);
            let slot = match kind {
                SourceKind::Desktop => &mut desktop,
                SourceKind::Microphone => &mut microphone,
            };
            let seen = match kind {
                SourceKind::Desktop => &mut desktop_generation,
                SourceKind::Microphone => &mut microphone_generation,
            };

            if !settings.enabled {
                if slot.take().is_some() {
                    shared.level(kind).clear();
                    *seen = u64::MAX;
                    match kind {
                        SourceKind::Desktop => *shared.desktop_device.lock() = None,
                        SourceKind::Microphone => *shared.microphone_device.lock() = None,
                    }
                }
                continue;
            }

            if *seen != generation || slot.is_none() {
                *slot = None;
                *seen = generation;
                match Speaker::open(kind, &settings.device_id) {
                    Ok((speaker, name)) => {
                        match kind {
                            SourceKind::Desktop => *shared.desktop_device.lock() = Some(name),
                            SourceKind::Microphone => *shared.microphone_device.lock() = Some(name),
                        }
                        *slot = Some(speaker);
                    }
                    Err(e) => {
                        eprintln!("[vidst] {} unavailable: {e}", kind.label());
                        match kind {
                            SourceKind::Desktop => *shared.desktop_device.lock() = None,
                            SourceKind::Microphone => *shared.microphone_device.lock() = None,
                        }
                        shared.level(kind).clear();
                        // Do not spin on a device that refuses to open.
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            }
        }

        // ---- read what the endpoints have ready -------------------------------------------
        if let Some(speaker) = desktop.as_mut() {
            speaker.drain();
        }
        if let Some(speaker) = microphone.as_mut() {
            speaker.drain();
        }

        let ready = desktop
            .as_ref()
            .map(Speaker::ready_blocks)
            .unwrap_or(0)
            .max(microphone.as_ref().map(Speaker::ready_blocks).unwrap_or(0))
            .min(8);

        if ready == 0 {
            // Nothing to mix: wait for the next block rather than spinning. A microphone
            // signals an event every period; the loopback has to be polled.
            let mut waited = false;
            for speaker in [desktop.as_ref(), microphone.as_ref()].into_iter().flatten() {
                if let Some(event) = speaker.event.as_ref() {
                    let _ = event.wait_for_event(10);
                    waited = true;
                }
            }
            if !waited {
                thread::sleep(BLOCK_DURATION);
            }

            // A quiet desktop produces nothing on loopback; fill in silence after a short
            // while so audio keeps pace with video.
            for speaker in [desktop.as_mut(), microphone.as_mut()].into_iter().flatten() {
                if speaker.quiet_for() >= SILENCE_AFTER {
                    speaker.push_silence();
                    continue;
                }
            }
        }

        // ---- mix --------------------------------------------------------------------------
        let blocks = if ready > 0 { ready } else { 1 };
        for _ in 0..blocks {
            let desktop_block = desktop.as_mut().map(Speaker::take_block);
            let microphone_block = microphone.as_mut().map(Speaker::take_block);

            let desktop_settings = shared.settings(SourceKind::Desktop);
            let microphone_settings = shared.settings(SourceKind::Microphone);

            if let Some(block) = desktop_block.as_ref() {
                if desktop_settings.enabled {
                    shared
                        .desktop_level
                        .record(peak_db(block, desktop_settings.volume, desktop_settings.muted));
                }
            }
            if let Some(block) = microphone_block.as_ref() {
                if microphone_settings.enabled {
                    shared.microphone_level.record(peak_db(
                        block,
                        microphone_settings.volume,
                        microphone_settings.muted,
                    ));
                }
            }

            if !shared.recording.load(Ordering::Relaxed) {
                continue;
            }
            let Some(sink) = shared.sink.lock().clone() else {
                continue;
            };

            let mixed = mix_block(
                desktop_block.as_deref(),
                desktop_settings.enabled,
                desktop_settings.volume,
                desktop_settings.muted,
                microphone_block.as_deref(),
                microphone_settings.enabled,
                microphone_settings.volume,
                microphone_settings.muted,
            );

            // The channel is bounded: when the encoder is behind this waits instead of
            // dropping audio, which would pull the sound ahead of the video. It gives up as
            // soon as the recording stops, so shutdown never hangs.
            let mut pending = mixed;
            loop {
                match sink.try_send(pending) {
                    Ok(()) => break,
                    Err(TrySendError::Full(returned)) => {
                        if shared.stop.load(Ordering::Relaxed)
                            || !shared.recording.load(Ordering::Relaxed)
                        {
                            break;
                        }
                        pending = returned;
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(TrySendError::Disconnected(_)) => break,
                }
            }
        }

        last_tick = Instant::now();
        let _ = last_tick;
    }
}

/// Peak of a block in dBFS, after the fader has been applied (silence when muted).
fn peak_db(block: &[f32], volume: f32, muted: bool) -> f32 {
    if muted || volume <= 0.0 {
        return FLOOR_DB;
    }
    let mut peak = 0.0f32;
    for sample in block {
        let level = (sample * volume).abs();
        if level > peak {
            peak = level;
        }
    }
    if peak <= 0.0 {
        FLOOR_DB
    } else {
        (20.0 * peak.log10()).max(FLOOR_DB)
    }
}

/// Mixes the enabled channels into one interleaved 16-bit block.
fn mix_block(
    desktop: Option<&[f32]>,
    desktop_enabled: bool,
    desktop_volume: f32,
    desktop_muted: bool,
    microphone: Option<&[f32]>,
    microphone_enabled: bool,
    microphone_volume: f32,
    microphone_muted: bool,
) -> Vec<i16> {
    let mut mix = vec![0.0f32; BLOCK_SAMPLES];

    for (block, enabled, volume, muted) in [
        (desktop, desktop_enabled, desktop_volume, desktop_muted),
        (microphone, microphone_enabled, microphone_volume, microphone_muted),
    ] {
        let Some(block) = block else { continue };
        if !enabled {
            continue;
        }
        // A muted channel still consumes its block, it just contributes nothing: the audio
        // track has to keep its length so the encoder's sample clock stays with the video.
        if muted {
            continue;
        }
        for (slot, sample) in mix.iter_mut().zip(block.iter()) {
            *slot += *sample * volume;
        }
    }

    // Two loud sources can add up past full scale; clip instead of letting it wrap around.
    mix.iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}

/// One open WASAPI capture stream plus the samples it has read but not yet handed over.
struct Speaker {
    kind: SourceKind,
    client: AudioClient,
    capture: wasapi::AudioCaptureClient,
    /// Only event-driven streams get a handle; `SetEventHandle` is not meant for the polling
    /// loopback stream and can fail there.
    event: Option<wasapi::Handle>,
    /// Raw bytes read from the device, waiting to be turned into floats.
    raw: VecDeque<u8>,
    /// Float samples waiting to be mixed, in interleaved stereo.
    pending: VecDeque<f32>,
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

        // Loopback only delivers data while something is playing, so poll it; a microphone
        // signals an event every period.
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

        let event = match kind {
            SourceKind::Microphone => Some(client.set_get_eventhandle().map_err(|e| e.to_string())?),
            SourceKind::Desktop => None,
        };
        let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
        client.start_stream().map_err(|e| e.to_string())?;

        Ok((
            Self {
                kind,
                client,
                capture,
                event,
                raw: VecDeque::new(),
                pending: VecDeque::new(),
                last_data: Instant::now(),
            },
            name,
        ))
    }

    /// Reads everything the device has ready and appends it to the pending queue.
    fn drain(&mut self) {
        loop {
            let before = self.raw.len();
            if self.capture.read_from_device_to_deque(&mut self.raw).is_err() {
                break;
            }
            if self.raw.len() == before {
                break;
            }
        }

        let usable = self.raw.len() / 4 * 4;
        if usable > 0 {
            let bytes: Vec<u8> = self.raw.drain(..usable).collect();
            for chunk in bytes.chunks_exact(4) {
                self.pending.push_back(f32::from_le_bytes([
                    chunk[0], chunk[1], chunk[2], chunk[3],
                ]));
            }
            self.last_data = Instant::now();
        }
    }

    /// Whole 10 ms blocks ready to hand over.
    fn ready_blocks(&self) -> usize {
        self.pending.len() / BLOCK_SAMPLES
    }

    /// How long this source has been without data.
    fn quiet_for(&self) -> Duration {
        self.last_data.elapsed()
    }

    /// Adds one block of silence, for a source that is not producing anything.
    fn push_silence(&mut self) {
        for _ in 0..BLOCK_SAMPLES {
            self.pending.push_back(0.0);
        }
        self.last_data = Instant::now();
    }

    /// Pops one block, padded with silence when the endpoint is behind.
    fn take_block(&mut self) -> Vec<f32> {
        let take = BLOCK_SAMPLES.min(self.pending.len());
        let mut block: Vec<f32> = self.pending.drain(..take).collect();
        block.resize(BLOCK_SAMPLES, 0.0);
        block
    }
}

impl Drop for Speaker {
    fn drop(&mut self) {
        let _ = self.client.stop_stream();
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
