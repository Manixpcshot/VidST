//! WASAPI capture of the system output (loopback) and the default microphone.
//!
//! Every enabled source opens in shared mode with automatic format conversion to 48 kHz stereo
//! 32-bit float, and the blocks are mixed down to interleaved stereo 16-bit PCM — the format
//! the Media Foundation AAC encoder in `windows-capture` takes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use std::sync::mpsc::TrySendError;

use wasapi::{AudioClient, Direction, DeviceEnumerator, SampleType, StreamMode, WaveFormat};

use crate::format::AudioDeviceInfo;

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

/// Which endpoint a source reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceKind {
    /// Render endpoint, loopback: what the desktop is playing.
    System,
    /// Capture endpoint: the default microphone.
    Microphone,
}

/// Lists the active playback devices (system audio endpoints).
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

/// A running audio capture thread. Dropping it stops the thread.
pub struct AudioCapture {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AudioCapture {
    /// Starts one capture thread for every enabled source. `sink` receives interleaved stereo
    /// 16-bit PCM blocks of exactly 10 ms at [`SAMPLE_RATE`].
    pub fn start(system: bool, microphone: bool, sink: SyncSender<Vec<i16>>) -> Result<Self, String> {
        if !system && !microphone {
            return Err("no audio source enabled".into());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let handle = thread::spawn({
            let stop = stop.clone();
            move || {
                let _ = wasapi::initialize_mta();
                let mut sources: Vec<Speaker> = Vec::new();

                for (enabled, kind) in [
                    (system, SourceKind::System),
                    (microphone, SourceKind::Microphone),
                ] {
                    if !enabled {
                        continue;
                    }
                    match Speaker::open(kind) {
                        Ok(speaker) => sources.push(speaker),
                        Err(e) => eprintln!("[vidst] {kind:?} audio unavailable: {e}"),
                    }
                }

                if sources.is_empty() {
                    eprintln!("[vidst] no audio source could be opened, recording video only");
                    return;
                }

                while !stop.load(Ordering::Relaxed) {
                    for source in sources.iter_mut() {
                        source.drain();
                    }

                    // Every source produces whole 10 ms blocks. A quiet loopback produces
                    // none, so silence is filled in for it: audio must keep pace with video.
                    let blocks = sources.iter().map(Speaker::ready_blocks).max().unwrap_or(0);
                    let blocks = blocks.min(8);

                    if blocks == 0 {
                        // Wait for a block rather than spinning. The loopback has no event, so
                        // sleep exactly one block: that keeps the hand-over aligned with the
                        // encoder's clock instead of holding a multi-block backlog.
                        let has_event = sources.iter().any(|s| s.event.is_some());
                        if has_event {
                            for source in sources.iter() {
                                if let Some(event) = source.event.as_ref() {
                                    let _ = event.wait_for_event(10);
                                }
                            }
                        } else {
                            thread::sleep(BLOCK_DURATION);
                        }
                        // A quiet desktop produces nothing on loopback; fill in silence after a
                        // short while so audio keeps pace with video.
                        if sources.iter().all(|s| s.quiet_for() >= SILENCE_AFTER) {
                            for source in sources.iter_mut() {
                                source.push_silence();
                            }
                        }
                        continue;
                    }

                    for _ in 0..blocks {
                        let mut block = mix_block(&mut sources);
                        // The channel is bounded: when the encoder is behind this waits instead
                        // of dropping audio, which would pull the sound ahead of the video.
                        // It gives up as soon as the recording stops, so shutdown never hangs.
                        loop {
                            match sink.try_send(block) {
                                Ok(()) => break,
                                Err(TrySendError::Full(returned)) => {
                                    if stop.load(Ordering::Relaxed) {
                                        return;
                                    }
                                    block = returned;
                                    thread::sleep(Duration::from_millis(1));
                                }
                                Err(TrySendError::Disconnected(_)) => return,
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }

    /// Stops the capture thread and waits for it to finish.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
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
    fn open(kind: SourceKind) -> Result<Self, String> {
        let direction = match kind {
            SourceKind::System => Direction::Render,
            SourceKind::Microphone => Direction::Capture,
        };
        let enumerator = DeviceEnumerator::new().map_err(|e| e.to_string())?;
        let device = enumerator
            .get_default_device(direction)
            .map_err(|e| e.to_string())?;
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
            SourceKind::System => StreamMode::PollingShared {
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
            SourceKind::System => None,
        };
        let capture = client.get_audiocaptureclient().map_err(|e| e.to_string())?;
        client.start_stream().map_err(|e| e.to_string())?;

        Ok(Self {
            kind,
            client,
            capture,
            event,
            raw: VecDeque::new(),
            pending: VecDeque::new(),
            last_data: Instant::now(),
        })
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

/// Sums one block from every source and converts it to interleaved 16-bit PCM.
fn mix_block(sources: &mut [Speaker]) -> Vec<i16> {
    let mut mix = vec![0.0f32; BLOCK_SAMPLES];

    for source in sources.iter_mut() {
        let block = source.take_block();
        for (slot, sample) in mix.iter_mut().zip(block.iter()) {
            *slot += *sample;
        }
    }

    // Two loud sources can add up past full scale; clip instead of letting it wrap around.
    mix.iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}
