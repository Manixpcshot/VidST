//! Screen / window capture and the recording pipeline.
//!
//! Frames come from Windows Graphics Capture (`windows-capture`), audio from WASAPI, and both
//! are muxed into an MP4 by the Media Foundation encoder in the same crate.
//!
//! Windows Graphics Capture only delivers a frame when the screen *changes*, and at whatever
//! rate the compositor picks (~120 Hz when something moves, nothing at all on a still screen).
//! Encoding at that rate would give a video with the wrong duration, so the capture callback
//! here only stores the newest frame, and a separate pacer thread feeds the encoder at exactly
//! the requested frame rate — repeating the last frame while the screen is still.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoRateControl,
    VideoSettingsBuilder, VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    UnsupportedOptionPolicy,
};
use windows_capture::window::Window;

use crate::audio::{self, AudioCapture};
use crate::format::{
    CaptureTarget, MonitorInfo, RecordSettings, RecordStats, RecordingResult, WindowInfo,
};

/// How often the pacer checks for a stop while the screen is still.
const TICK: Duration = Duration::from_millis(4);

/// Enumerates the displays that can be recorded.
///
/// COM is per-thread, so call this off the IPC/main thread.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let _ = wasapi::initialize_mta();
    let primary = Monitor::primary().ok();
    Monitor::enumerate()
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, monitor)| MonitorInfo {
            index: index as u32,
            name: monitor
                .name()
                .unwrap_or_else(|_| format!("Display {}", index + 1)),
            width: monitor.width().unwrap_or(0),
            height: monitor.height().unwrap_or(0),
            refresh_rate: monitor.refresh_rate().unwrap_or(0),
            is_primary: primary == Some(monitor),
        })
        .collect()
}

/// Enumerates the top-level windows that can be recorded.
pub fn list_windows() -> Vec<WindowInfo> {
    let _ = wasapi::initialize_mta();
    let own_pid = std::process::id();
    Window::enumerate()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|window| {
            let title = window.title().unwrap_or_default();
            if title.trim().is_empty() {
                return None;
            }
            let width = window.width().unwrap_or(0);
            let height = window.height().unwrap_or(0);
            if width < 64 || height < 64 {
                return None;
            }
            Some(WindowInfo {
                handle: window.as_raw_hwnd() as isize as i64,
                process_name: window.process_name().unwrap_or_default(),
                is_self: window.process_id().map(|pid| pid == own_pid).unwrap_or(false),
                title,
                width,
                height,
            })
        })
        .collect()
}

/// State shared between the capture callback, the pacer and the audio pump.
struct Shared {
    /// The newest captured frame, waiting to be encoded.
    latest: Mutex<Option<FrameBuffer>>,
    /// Video size in encoder pixels (always even).
    width: AtomicU64,
    height: AtomicU64,
    /// Frames handed to the encoder.
    encoded: AtomicU64,
    /// Frames the pacer had to skip because the machine fell behind.
    dropped: AtomicU64,
    /// Set while a recording is running; the pacer and audio pump stop when it clears.
    running: AtomicBool,
    /// Smoothed peak of the audio being recorded, for the UI meter (0..1).
    audio_peak: AtomicU64,
    /// The first error, reported to the UI and used to stop the threads.
    failure: Mutex<Option<String>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            width: AtomicU64::new(0),
            height: AtomicU64::new(0),
            encoded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            running: AtomicBool::new(true),
            audio_peak: AtomicU64::new(0),
            failure: Mutex::new(None),
        }
    }

    fn fail(&self, message: String) {
        let mut slot = self.failure.lock();
        if slot.is_none() {
            *slot = Some(message);
        }
        self.running.store(false, Ordering::Relaxed);
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn peak(&self) -> f32 {
        f32::from_bits(self.audio_peak.load(Ordering::Relaxed) as u32)
    }

    fn set_peak(&self, value: f32) {
        self.audio_peak
            .store(value.clamp(0.0, 1.0).to_bits() as u64, Ordering::Relaxed);
    }

    fn video_size(&self) -> (u32, u32) {
        (
            self.width.load(Ordering::Relaxed) as u32,
            self.height.load(Ordering::Relaxed) as u32,
        )
    }
}

/// One captured frame as plain BGRA pixels, so it can leave the capture thread.
struct FrameBuffer {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// Live handles of a running recording.
pub struct Recorder {
    control: Option<CaptureControl<Handler, String>>,
    audio: Option<AudioCapture>,
    audio_pump: Option<JoinHandle<()>>,
    pacer: Option<JoinHandle<()>>,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: Arc<Shared>,
    output_path: String,
    started: Instant,
    has_audio: bool,
}

impl Recorder {
    /// Starts capturing and encoding. Frames start landing in the output file immediately.
    pub fn start(settings: RecordSettings) -> Result<Self, String> {
        if settings.output_path.trim().is_empty() {
            return Err("no output path given".into());
        }
        if let Some(parent) = std::path::Path::new(&settings.output_path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("could not create {}: {e}", parent.display()))?;
            }
        }

        let fps = settings.fps.clamp(1, 120);
        let shared = Arc::new(Shared::new());
        let encoder: Arc<Mutex<Option<VideoEncoder>>> = Arc::new(Mutex::new(None));

        // ---- audio: WASAPI thread -> channel -> pump into the encoder --------------------
        let wants_audio = settings.system_audio || settings.microphone;
        let mut audio: Option<AudioCapture> = None;
        let mut audio_pump: Option<JoinHandle<()>> = None;

        if wants_audio {
            let (tx, rx): (Sender<Vec<i16>>, Receiver<Vec<i16>>) = mpsc::channel();
            match AudioCapture::start(settings.system_audio, settings.microphone, tx) {
                Ok(capture) => {
                    audio_pump = Some(spawn_audio_pump(rx, encoder.clone(), shared.clone()));
                    audio = Some(capture);
                }
                Err(e) => eprintln!("[vidst] audio disabled: {e}"),
            }
        }
        let has_audio = audio.is_some();

        // ---- capture ---------------------------------------------------------------------
        let item = resolve_item(&settings)?;

        let mut capture_settings = Settings::new(
            item,
            if settings.cursor {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::WithoutCursor
            },
            // Removing the capture border needs the `graphicsCapture` capability, which the
            // packaged NSIS installer grants but a build run from a terminal (or Windows 10)
            // does not have. Skipping unsupported options keeps recording from failing there.
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(
                (1000 / fps.max(1)) as u64,
            )),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            HandlerFlags {
                shared: shared.clone(),
            },
        );
        capture_settings = capture_settings.unsupported_option_policy(UnsupportedOptionPolicy::Skip);

        let control = Handler::start_free_threaded(capture_settings)
            .map_err(|e| format!("could not start capture: {e}"))?;

        // ---- pacer: owns the encoder and the frame clock ---------------------------------
        let pacer = spawn_pacer(settings.clone(), fps, encoder.clone(), shared.clone());

        // Wait briefly for the first frame, so a broken capture surfaces in the UI instead of
        // silently producing an empty file.
        let deadline = Instant::now() + Duration::from_secs(5);
        while shared.video_size().0 == 0 && Instant::now() < deadline {
            if let Some(failure) = shared.failure.lock().clone() {
                stop_threads(Some(control), audio, audio_pump, pacer, encoder.clone(), &shared);
                return Err(failure);
            }
            thread::sleep(Duration::from_millis(25));
        }

        if shared.video_size().0 == 0 {
            let failure = shared.failure.lock().clone().unwrap_or_else(|| {
                "no frames arrived from the capture session: the screen may be protected, \
                 minimized, or blocked by Windows"
                    .to_string()
            });
            stop_threads(Some(control), audio, audio_pump, pacer, encoder.clone(), &shared);
            return Err(failure);
        }

        Ok(Self {
            control: Some(control),
            audio,
            audio_pump,
            pacer: Some(pacer),
            encoder,
            shared,
            output_path: settings.output_path,
            started: Instant::now(),
            has_audio,
        })
    }

    /// Current recording statistics.
    pub fn stats(&self) -> RecordStats {
        let (width, height) = self.shared.video_size();
        RecordStats {
            elapsed_ms: self.started.elapsed().as_millis() as u64,
            frames: self.shared.encoded.load(Ordering::Relaxed),
            dropped_frames: self.shared.dropped.load(Ordering::Relaxed),
            output_bytes: std::fs::metadata(&self.output_path)
                .map(|m| m.len())
                .unwrap_or(0),
            audio_peak: self.shared.peak(),
            video_width: width,
            video_height: height,
        }
    }

    /// Any error raised by the capture/encode side.
    pub fn failure(&self) -> Option<String> {
        self.shared.failure.lock().clone()
    }

    /// Stops the capture, flushes the encoder and returns the finished file.
    pub fn stop(mut self) -> Result<RecordingResult, String> {
        self.shared.running.store(false, Ordering::Relaxed);

        // 1. Stop the capture thread; no more frames will be delivered.
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        // 2. Stop audio capture, which closes the PCM channel and ends the pump thread.
        if let Some(mut audio) = self.audio.take() {
            audio.stop();
        }
        if let Some(thread) = self.audio_pump.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.pacer.take() {
            let _ = thread.join();
        }
        // 3. Finish the encoder: this drains both streams and finalises the MP4.
        let encoder = self.encoder.lock().take();
        if let Some(encoder) = encoder {
            encoder
                .finish()
                .map_err(|e| format!("could not finish the recording: {e}"))?;
        }

        if let Some(failure) = self.shared.failure.lock().clone() {
            return Err(failure);
        }

        let stats = self.stats();

        Ok(RecordingResult {
            path: self.output_path.clone(),
            duration_ms: stats.elapsed_ms,
            frames: stats.frames,
            output_bytes: stats.output_bytes,
            width: stats.video_width,
            height: stats.video_height,
            has_audio: self.has_audio,
        })
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Best effort cleanup when a recording is dropped without calling `stop`.
        self.shared.running.store(false, Ordering::Relaxed);
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        if let Some(mut audio) = self.audio.take() {
            audio.stop();
        }
        if let Some(thread) = self.audio_pump.take() {
            let _ = thread.join();
        }
        if let Some(thread) = self.pacer.take() {
            let _ = thread.join();
        }
        if let Some(encoder) = self.encoder.lock().take() {
            let _ = encoder.finish();
        }
    }
}

/// Stops everything when start-up fails, so no thread outlives the error.
fn stop_threads(
    control: Option<CaptureControl<Handler, String>>,
    audio: Option<AudioCapture>,
    audio_pump: Option<JoinHandle<()>>,
    pacer: JoinHandle<()>,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: &Shared,
) {
    shared.running.store(false, Ordering::Relaxed);
    if let Some(control) = control {
        let _ = control.stop();
    }
    if let Some(mut audio) = audio {
        audio.stop();
    }
    if let Some(thread) = audio_pump {
        let _ = thread.join();
    }
    let _ = pacer.join();
    if let Some(encoder) = encoder.lock().take() {
        let _ = encoder.finish();
    }
}

/// Turns the requested target into something Windows Graphics Capture understands.
fn resolve_item(settings: &RecordSettings) -> Result<CaptureItem, String> {
    match settings.target {
        CaptureTarget::Screen => Monitor::primary()
            .map(CaptureItem::Monitor)
            .map_err(|e| format!("no display found: {e}")),
        CaptureTarget::Monitor => Monitor::enumerate()
            .map_err(|e| format!("could not list displays: {e}"))?
            .into_iter()
            .nth(settings.monitor_index as usize)
            .map(CaptureItem::Monitor)
            .ok_or_else(|| format!("display {} not found", settings.monitor_index + 1)),
        CaptureTarget::Window => {
            let window = Window::from_raw_hwnd(settings.window_handle as *mut core::ffi::c_void);
            if !window.is_valid() {
                return Err("that window is no longer available".into());
            }
            Ok(CaptureItem::Window(window))
        }
    }
}

/// The thing being captured.
enum CaptureItem {
    Monitor(Monitor),
    Window(Window),
}

impl TryInto<GraphicsCaptureItemType> for CaptureItem {
    type Error = String;

    fn try_into(self) -> Result<GraphicsCaptureItemType, Self::Error> {
        match self {
            CaptureItem::Monitor(monitor) => {
                let item: GraphicsCaptureItemType = monitor
                    .try_into()
                    .map_err(|e: windows_capture::windows_core::Error| e.to_string())?;
                Ok(item)
            }
            CaptureItem::Window(window) => {
                let item: GraphicsCaptureItemType = window
                    .try_into()
                    .map_err(|e: windows_capture::windows_core::Error| e.to_string())?;
                Ok(item)
            }
        }
    }
}

struct HandlerFlags {
    shared: Arc<Shared>,
}

/// Runs on the capture thread: copies each delivered frame into a plain buffer.
///
/// It never touches the encoder, so a slow encoder cannot stall Windows Graphics Capture.
struct Handler {
    flags: HandlerFlags,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = HandlerFlags;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self { flags: ctx.flags })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        let width = frame.width();
        let height = frame.height();
        if width == 0 || height == 0 {
            return Ok(());
        }

        // Only the first frame sets the video size; later frames must match or be cropped.
        let first = self.flags.shared.video_size().0 == 0;
        let out_width = if first {
            even(width)
        } else {
            self.flags.shared.video_size().0
        };
        let out_height = if first {
            even(height)
        } else {
            self.flags.shared.video_size().1
        };

        let mut buffer = match frame.buffer() {
            Ok(buffer) => buffer,
            Err(e) => {
                let message = format!("could not read the captured frame: {e}");
                self.flags.shared.fail(message.clone());
                return Err(message);
            }
        };

        let row_pitch = buffer.row_pitch() as usize;
        let raw = buffer.as_raw_buffer();
        let row_bytes = out_width as usize * 4;
        let mut pixels = Vec::with_capacity(row_bytes * out_height as usize);
        for y in 0..out_height as usize {
            let start = y * row_pitch;
            let end = start + row_bytes;
            if end <= raw.len() {
                pixels.extend_from_slice(&raw[start..end]);
            } else {
                pixels.resize(pixels.len() + row_bytes, 0);
            }
        }

        if first {
            self.flags
                .shared
                .width
                .store(out_width as u64, Ordering::Relaxed);
            self.flags
                .shared
                .height
                .store(out_height as u64, Ordering::Relaxed);
        }

        *self.flags.shared.latest.lock() = Some(FrameBuffer {
            width: out_width,
            height: out_height,
            pixels,
        });
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }

    fn on_options_skipped(&mut self, _options: &[windows_capture::settings::CaptureOption]) {}
}

fn even(value: u32) -> u32 {
    (value / 2) * 2
}

/// Builds the H.264 + AAC encoder and feeds it at the requested frame rate.
fn spawn_pacer(
    settings: RecordSettings,
    fps: u32,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: Arc<Shared>,
) -> JoinHandle<()> {
    let fps = fps.max(1);
    thread::spawn(move || {
        let (width, height) = shared.video_size();
        let (width, height) = (even(width).max(2), even(height).max(2));
        match create_encoder(&settings, width, height, fps) {
            Ok(new_encoder) => *encoder.lock() = Some(new_encoder),
            Err(e) => {
                shared.fail(e);
                return;
            }
        }

        let frame_duration = Duration::from_millis(1000 / fps as u64);
        let mut last_sent = Instant::now();
        let mut last_frame: Option<FrameBuffer> = None;

        // Keep the encoder locked for the whole run: audio goes through the other stream, and
        // holding it means a frame and its timestamp are never interleaved.
        let mut guard = encoder.lock();
        let Some(encoder) = guard.as_mut() else {
            return;
        };

        loop {
            if !shared.is_running() || shared.failure.lock().is_some() {
                return;
            }

            let elapsed = last_sent.elapsed();
            if elapsed < frame_duration {
                thread::sleep(TICK.min(frame_duration - elapsed));
                continue;
            }

            // A stalled machine skips the frames that are already late rather than bursting.
            let late = (elapsed.as_millis() / frame_duration.as_millis().max(1)) as u64;
            if late > 1 {
                shared.dropped.fetch_add(late - 1, Ordering::Relaxed);
            }
            last_sent = Instant::now();

            if let Some(frame) = shared.latest.lock().take() {
                last_frame = Some(frame);
            }
            let Some(frame) = last_frame.as_ref() else {
                continue;
            };

            match encoder.send_frame_buffer(&frame.pixels, 0) {
                Ok(()) => {
                    shared.encoded.fetch_add(1, Ordering::Relaxed);
                }
                Err(e) => {
                    shared.fail(format!("the encoder rejected a frame: {e}"));
                    return;
                }
            }
        }
    })
}

/// Builds the H.264 + AAC encoder for the given capture size.
fn create_encoder(
    settings: &RecordSettings,
    width: u32,
    height: u32,
    fps: u32,
) -> Result<VideoEncoder, String> {
    let width = even(width).max(2);
    let height = even(height).max(2);
    let bitrate = settings.video_bitrate.max(500_000);

    let video = VideoSettingsBuilder::new(width, height)
        .sub_type(VideoSettingsSubType::H264)
        .bitrate(bitrate)
        .frame_rate(fps.clamp(1, 120))
        // Variable bitrate keeps the file small when the screen is mostly still.
        .rate_control(VideoRateControl::PeakConstrainedVariableBitrate { peak: bitrate });

    let audio = if settings.system_audio || settings.microphone {
        AudioSettingsBuilder::new()
            .sample_rate(audio::SAMPLE_RATE)
            .channel_count(audio::CHANNELS as u32)
            .bit_per_sample(16)
            .bitrate(settings.audio_bitrate.max(64_000))
    } else {
        AudioSettingsBuilder::new()
            .sample_rate(audio::SAMPLE_RATE)
            .channel_count(audio::CHANNELS as u32)
            .bit_per_sample(16)
            .disabled(true)
    };

    VideoEncoder::new(
        video,
        audio,
        ContainerSettingsBuilder::new(),
        &settings.output_path,
    )
    .map_err(|e| format!("could not open the encoder: {e}"))
}

/// Reads 16-bit PCM chunks from the audio capture thread and feeds them to the encoder.
fn spawn_audio_pump(
    rx: Receiver<Vec<i16>>,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: Arc<Shared>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while shared.is_running() && shared.failure.lock().is_none() {
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(samples) if !samples.is_empty() => {
                    // Interleaved 16-bit little-endian, exactly what the encoder expects.
                    let mut bytes = Vec::with_capacity(samples.len() * 2);
                    let mut peak = 0.0f32;
                    for sample in &samples {
                        bytes.extend_from_slice(&sample.to_le_bytes());
                        let level = (*sample as f32 / i16::MAX as f32).abs();
                        if level > peak {
                            peak = level;
                        }
                    }
                    // Smooth the meter so the UI bar does not flicker.
                    let previous = shared.peak();
                    shared.set_peak((previous * 0.75).max(peak * 0.95));

                    let mut guard = encoder.lock();
                    if let Some(encoder) = guard.as_mut() {
                        if encoder.send_audio_buffer(&bytes, 0).is_err() {
                            return;
                        }
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    })
}
