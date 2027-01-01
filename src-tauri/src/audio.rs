//! WASAPI capture of the system output (loopback) and the default microphone.
//!
//! Every enabled source is opened in shared mode with automatic format conversion to
//! 48 kHz stereo 32-bit float, then mixed down to interleaved stereo 16-bit PCM, which is
//! what the Media Foundation AAC encoder wants.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasapi::{AudioClient, Direction, DeviceEnumerator, SampleType, StreamMode, WaveFormat};

use crate::format::AudioDeviceInfo;

/// Sample rate every source is converted to, and the rate the encoder is configured with.
pub const SAMPLE_RATE: u32 = 48_000;
/// Channels in the mixed output.
pub const CHANNELS: u16 = 2;
/// Frames in one mixing block (10 ms).
const BLOCK_FRAMES: usize = SAMPLE_RATE as usize / 100;
/// Samples in one mixing block.
const BLOCK_SAMPLES: usize = BLOCK_FRAMES * CHANNELS as usize;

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
    // COM is per-thread; keep the enumeration off the UI/main thread.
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
    /// Starts one capture thread for every enabled source. `sink` receives interleaved
    /// stereo 16-bit PCM chunks at [`SAMPLE_RATE`].
    pub fn start(system: bool, microphone: bool, sink: Sender<Vec<i16>>) -> Result<Self, String> {
        if !system && !microphone {
            return Err("no audio source enabled".into());
        }

        let stop = Arc::new(AtomicBool::new(false));
        let handle = thread::spawn({
            let stop = stop.clone();
            move || {
                let _ = wasapi::initialize_mta();
                let mut sources: Vec<Speaker> = Vec::new();

                for (enabled, kind) in [(system, SourceKind::System), (microphone, SourceKind::Microphone)] {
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

                    // How many whole blocks are ready. Sources that are ahead are drained
                    // first; the ones that are behind are padded with silence so that the
                    // mix never falls out of step with the video clock.
                    let blocks = sources
                        .iter()
                        .map(Speaker::ready_blocks)
                        .max()
                        .unwrap_or(0)
                        .min(8);

                    if blocks == 0 {
                        // Nothing ready yet: wait instead of spinning.
                        if sources.iter().all(|s| s.kind == SourceKind::System) {
                            thread::sleep(Duration::from_millis(5));
                        } else {
                            for source in sources.iter() {
                                let _ = source.event.wait_for_event(10);
                            }
                        }
                        continue;
                    }

                    for _ in 0..blocks {
                        let pcm = mix_block(&mut sources);
                        if sink.send(pcm).is_err() {
                            return;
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
    event: wasapi::Handle,
    raw: VecDeque<u8>,
    pending: VecDeque<f32>,
    /// When the endpoint last delivered real data (or was last padded).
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
        let event = client.set_get_eventhandle().map_err(|e| e.to_string())?;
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

    /// Whole 10 ms blocks ready to be mixed.
    fn ready_blocks(&self) -> usize {
        self.pending.len() / BLOCK_SAMPLES
    }

    /// Pops one block, padding with silence when the endpoint is behind.
    fn take_block(&mut self) -> Vec<f32> {
        let take = BLOCK_SAMPLES.min(self.pending.len());
        let mut block: Vec<f32> = self.pending.drain(..take).collect();
        if block.len() < BLOCK_SAMPLES {
            // A loopback endpoint sends nothing at all while the desktop is silent. Filling
            // the gap with silence keeps audio and video in step and gives the AAC encoder a
            // continuous stream.
            if self.kind == SourceKind::System && self.last_data.elapsed() >= Duration::from_millis(40)
            {
                block.resize(BLOCK_SAMPLES, 0.0);
            } else {
                block.resize(BLOCK_SAMPLES, 0.0);
            }
        }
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

    // Two loud sources can add up past full scale; clip instead of wrapping around.
    mix.iter()
        .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}
