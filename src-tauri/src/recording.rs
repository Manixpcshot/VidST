//! Screen / window capture and the recording pipeline.
//!
//! Frames come from Windows Graphics Capture (`windows-capture`); they are handed to a
//! hardware-accelerated H.264 encoder provided by the same crate. Audio is captured through
//! WASAPI (see [`crate::audio`]) on its own thread and pushed into the same encoder, which
//! muxes both streams into an MP4 (AAC for the sound).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{
    AudioSettingsBuilder, ContainerSettingsBuilder, VideoEncoder, VideoSettingsBuilder,
    VideoSettingsSubType,
};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use crate::audio::{self, AudioCapture};
use crate::format::{
    CaptureTarget, MonitorInfo, RecordSettings, RecordStats, RecordingResult, WindowInfo,
};

/// Enumerates the displays that can be recorded.
pub fn list_monitors() -> Vec<MonitorInfo> {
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

/// Live handles of a running recording.
pub struct Recorder {
    control: Option<CaptureControl<Handler, String>>,
    audio: Option<AudioCapture>,
    audio_thread: Option<JoinHandle<()>>,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    stats: Arc<Mutex<RecordStats>>,
    failure: Arc<Mutex<Option<String>>>,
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

        let encoder: Arc<Mutex<Option<VideoEncoder>>> = Arc::new(Mutex::new(None));
        let stats: Arc<Mutex<RecordStats>> = Arc::new(Mutex::new(RecordStats::default()));
        let failure: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));

        // ---- audio: WASAPI thread -> channel -> pump into the shared encoder -------------
        let wants_audio = settings.system_audio || settings.microphone;
        let mut audio: Option<AudioCapture> = None;
        let mut audio_thread: Option<JoinHandle<()>> = None;

        if wants_audio {
            let (tx, rx): (Sender<Vec<i16>>, Receiver<Vec<i16>>) = mpsc::channel();
            match AudioCapture::start(settings.system_audio, settings.microphone, tx) {
                Ok(capture) => {
                    let pump_encoder = encoder.clone();
                    let pump_stats = stats.clone();
                    let stop_pump = Arc::new(AtomicBool::new(false));
                    audio_thread = Some(spawn_audio_pump(
                        rx,
                        pump_encoder,
                        pump_stats,
                        stop_pump.clone(),
                    ));
                    audio = Some(capture);
                }
                Err(e) => {
                    eprintln!("[vidst] audio disabled: {e}");
                }
            }
        }
        let has_audio = audio.is_some();

        // ---- capture ---------------------------------------------------------------------
        let fps = settings.fps.clamp(1, 120);
        let flags = HandlerFlags {
            settings: settings.clone(),
            encoder: encoder.clone(),
            stats: stats.clone(),
            failure: failure.clone(),
        };

        let minimum_update = MinimumUpdateIntervalSettings::Custom(Duration::from_millis(
            (1000 / fps.max(1)) as u64,
        ));

        let item = resolve_item(&settings)?;

        let capture_settings = Settings::new(
            item,
            if settings.cursor {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::WithoutCursor
            },
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            minimum_update,
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            flags,
        );

        let control = Handler::start_free_threaded(capture_settings)
            .map_err(|e| format!("could not start capture: {e}"))?;

        Ok(Self {
            control: Some(control),
            audio,
            audio_thread,
            encoder,
            stats,
            failure,
            output_path: settings.output_path,
            started: Instant::now(),
            has_audio,
        })
    }

    /// Current recording statistics.
    pub fn stats(&self) -> RecordStats {
        let mut stats = self.stats.lock().clone();
        stats.elapsed_ms = self.started.elapsed().as_millis() as u64;
        // The MP4 is written as we go, so the size on disk tracks the recording live.
        stats.output_bytes = std::fs::metadata(&self.output_path)
            .map(|m| m.len())
            .unwrap_or(stats.output_bytes);
        stats
    }

    /// Any error raised by the capture/encode thread.
    pub fn failure(&self) -> Option<String> {
        self.failure.lock().clone()
    }

    /// Stops the capture, flushes the encoder and returns the finished file.
    pub fn stop(mut self) -> Result<RecordingResult, String> {
        // 1. Stop the capture thread; this returns once no more frames will be sent.
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        // 2. Stop audio capture, which closes the PCM channel and ends the pump thread.
        if let Some(mut audio) = self.audio.take() {
            audio.stop();
        }
        if let Some(thread) = self.audio_thread.take() {
            let _ = thread.join();
        }
        // 3. Finish the encoder: this drains both streams and finalises the MP4.
        if let Some(encoder) = self.encoder.lock().take() {
            encoder
                .finish()
                .map_err(|e| format!("could not finish the recording: {e}"))?;
        }

        if let Some(failure) = self.failure.lock().clone() {
            return Err(failure);
        }

        let stats = self.stats.lock().clone();
        let output_bytes = std::fs::metadata(&self.output_path)
            .map(|m| m.len())
            .unwrap_or(0);

        Ok(RecordingResult {
            path: self.output_path.clone(),
            duration_ms: self.started.elapsed().as_millis() as u64,
            frames: stats.frames,
            output_bytes,
            width: stats.video_width,
            height: stats.video_height,
            has_audio: self.has_audio,
        })
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // Best effort cleanup when a recording is dropped without calling `stop`.
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        if let Some(mut audio) = self.audio.take() {
            audio.stop();
        }
        if let Some(thread) = self.audio_thread.take() {
            let _ = thread.join();
        }
        if let Some(encoder) = self.encoder.lock().take() {
            let _ = encoder.finish();
        }
    }
}

/// Turns the requested target into something Windows Graphics Capture understands.
fn resolve_item(settings: &RecordSettings) -> Result<CaptureItem, String> {
    match settings.target {
        CaptureTarget::Screen => Monitor::enumerate()
            .map_err(|e| format!("could not list displays: {e}"))?
            .into_iter()
            .find(|m| {
                Monitor::primary()
                    .map(|primary| &primary == m)
                    .unwrap_or(false)
            })
            .or_else(|| Monitor::primary().ok())
            .map(CaptureItem::Monitor)
            .ok_or_else(|| "no display found".to_string()),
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

/// What the handler needs besides the capture session itself.
struct HandlerFlags {
    settings: RecordSettings,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    stats: Arc<Mutex<RecordStats>>,
    failure: Arc<Mutex<Option<String>>>,
}

/// Runs on the capture thread: receives frames and pushes them to the encoder.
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

        // Create the encoder on the first frame so it matches the real capture size.
        if self.flags.encoder.lock().is_none() {
            match create_encoder(&self.flags.settings, frame) {
                Ok(encoder) => {
                    let mut stats = self.flags.stats.lock();
                    stats.video_width = even(width);
                    stats.video_height = even(height);
                    drop(stats);
                    *self.flags.encoder.lock() = Some(encoder);
                }
                Err(e) => {
                    *self.flags.failure.lock() = Some(e.clone());
                    return Err(e);
                }
            }
        }

        let mut guard = self.flags.encoder.lock();
        let Some(encoder) = guard.as_mut() else {
            return Ok(());
        };

        match encoder.send_frame(frame) {
            Ok(()) => {
                self.flags.stats.lock().frames += 1;
                Ok(())
            }
            Err(e) => {
                let message = format!("encoder rejected a frame: {e}");
                *self.flags.failure.lock() = Some(message.clone());
                Err(message)
            }
        }
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        Ok(())
    }
}

fn even(value: u32) -> u32 {
    (value / 2) * 2
}

/// Builds the H.264 + AAC encoder for the given capture size.
fn create_encoder(settings: &RecordSettings, frame: &Frame) -> Result<VideoEncoder, String> {
    let width = even(frame.width()).max(2);
    let height = even(frame.height()).max(2);

    let video = VideoSettingsBuilder::new(width, height)
        .sub_type(VideoSettingsSubType::H264)
        .bitrate(settings.video_bitrate.max(500_000))
        .frame_rate(settings.fps.clamp(1, 120));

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
    stats: Arc<Mutex<RecordStats>>,
    stop: Arc<AtomicBool>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        while !stop.load(Ordering::Relaxed) {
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

                    let mut guard = encoder.lock();
                    if let Some(encoder) = guard.as_mut() {
                        if encoder.send_audio_buffer(&bytes, 0).is_err() {
                            return;
                        }
                        // Smooth the meter a little so the UI does not flicker.
                        let mut current = stats.lock();
                        current.audio_peak = (current.audio_peak * 0.7).max(peak * 0.9);
                    }
                }
                Ok(_) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
    })
}
