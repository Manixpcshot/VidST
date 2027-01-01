//! Screen / window capture and the recording pipeline.
//!
//! Frames come from Windows Graphics Capture (`windows-capture`), audio from WASAPI, and both
//! are muxed into an MP4 by the Media Foundation encoder in the same crate.
//!
//! Windows Graphics Capture only delivers a frame when the screen *changes*, and at whatever
//! rate the compositor picks (~120 Hz when something moves, nothing at all on a still screen).
//! Encoding at that rate would give a video with the wrong duration, so the capture callback
//! here only stores the newest frame, and a separate pipeline thread feeds the encoder at
//! exactly the requested frame rate — repeating the last frame while the screen is still.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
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
    UnsupportedOptionPolicy,
};
use windows_capture::window::Window;

use crate::audio;
use crate::format::{
    CaptureTarget, MonitorInfo, RecordSettings, RecordStats, RecordingResult, WindowInfo,
};

/// How often the pipeline checks for work while the screen is still.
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

/// State shared between the capture callback, the pipeline thread and the UI.
struct Shared {
    /// The newest captured frame, waiting to be encoded.
    latest: Mutex<Option<FrameBuffer>>,
    /// Size of the captured canvas, in even pixels: what Windows delivered, before any scaling.
    /// This is OBS's "Base (Canvas) Resolution".
    width: AtomicU64,
    height: AtomicU64,
    /// Size the encoder was configured with, after the output scaling. This is what the file's
    /// video track is; the pipeline scales each frame into it, so the recording is the size the
    /// user asked for instead of whatever the display happened to be (a 150 % scaled laptop
    /// panel used to record at 2560×1600 whether that was wanted or not).
    output_width: AtomicU64,
    output_height: AtomicU64,
    /// Frames handed to the encoder.
    encoded: AtomicU64,
    /// Frames the pipeline had to skip because the machine fell behind.
    dropped: AtomicU64,
    /// Set while a recording is running; the pipeline stops when it clears.
    running: AtomicBool,
    /// True once the pipeline is about to encode a frame and wants the freshest pixels.
    ///
    /// Windows Graphics Capture delivers frames whenever the screen changes — up to ~120 Hz —
    /// and `Frame::buffer()` maps a fresh staging texture every call. Reading and copying at
    /// that rate burns CPU for frames that will be thrown away, so the callback only reads the
    /// last frame delivered in each interval the pacer actually uses, and otherwise just notes
    /// that the screen changed.
    wants_frame: AtomicBool,
    /// Set when the screen changed since the last read, so the pacer knows to read again.
    dirty: AtomicBool,
    /// Smoothed peak of the audio being recorded, for the UI meter (0..1).
    audio_peak: AtomicU64,
    /// A spare pixel buffer, recycled between frames so the capture callback does not
    /// allocate a multi-megabyte Vec every time the screen moves.
    scratch: Mutex<Option<Vec<u8>>>,
    /// The first error, reported to the UI and used to stop the threads.
    failure: Mutex<Option<String>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            latest: Mutex::new(None),
            width: AtomicU64::new(0),
            height: AtomicU64::new(0),
            output_width: AtomicU64::new(0),
            output_height: AtomicU64::new(0),
            encoded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            running: AtomicBool::new(true),
            wants_frame: AtomicBool::new(true),
            dirty: AtomicBool::new(true),
            scratch: Mutex::new(None),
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

    /// Locks in the video size. The capture callback sets it from the first frame, and the
    /// pipeline sets the even-rounded value the encoder was configured with.
    fn set_video_size(&self, width: u32, height: u32) {
        self.width.store(width as u64, Ordering::Relaxed);
        self.height.store(height as u64, Ordering::Relaxed);
    }

    fn video_size(&self) -> (u32, u32) {
        (
            self.width.load(Ordering::Relaxed) as u32,
            self.height.load(Ordering::Relaxed) as u32,
        )
    }

    fn set_output_size(&self, width: u32, height: u32) {
        self.output_width.store(width as u64, Ordering::Relaxed);
        self.output_height.store(height as u64, Ordering::Relaxed);
    }

    fn output_size(&self) -> (u32, u32) {
        (
            self.output_width.load(Ordering::Relaxed) as u32,
            self.output_height.load(Ordering::Relaxed) as u32,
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
    pipeline: Option<JoinHandle<()>>,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: Arc<Shared>,
    output_path: String,
    started: Instant,
    has_audio: bool,
}

impl Recorder {
    /// Starts capturing and encoding. Frames start landing in the output file immediately.
    /// Starts capturing and encoding. Audio blocks come from the shared mixer through `audio`.
    pub fn start(settings: RecordSettings, audio: Option<Receiver<Vec<i16>>>) -> Result<Self, String> {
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

        // Audio is captured by the always-on mixer in `audio.rs`, which also drives the
        // meters in the studio UI; here we only consume the blocks it hands over.
        let has_audio = audio.is_some();
        let audio_rx = audio;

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

        // ---- pipeline: owns the encoder, the frame clock and the audio stream ------------
        let pipeline = spawn_pipeline(
            settings.clone(),
            fps,
            encoder.clone(),
            shared.clone(),
            audio_rx,
        );

        // Wait briefly for the first frame and the encoder, so a broken capture surfaces in the
        // UI instead of silently producing an empty file, and so the size the file will have is
        // already known when this returns.
        let deadline = Instant::now() + Duration::from_secs(5);
        while (shared.video_size().0 == 0 || shared.output_size().0 == 0) && Instant::now() < deadline {
            if let Some(failure) = shared.failure.lock().clone() {
                stop_threads(Some(control), pipeline, encoder.clone(), &shared);
                return Err(failure);
            }
            thread::sleep(Duration::from_millis(25));
        }

        if shared.video_size().0 == 0 || shared.output_size().0 == 0 {
            let failure = shared.failure.lock().clone().unwrap_or_else(|| {
                "no frames arrived from the capture session: the screen may be protected, \
                 minimized, or blocked by Windows"
                    .to_string()
            });
            stop_threads(Some(control), pipeline, encoder.clone(), &shared);
            return Err(failure);
        }

        Ok(Self {
            control: Some(control),
            pipeline: Some(pipeline),
            encoder,
            shared,
            output_path: settings.output_path,
            started: Instant::now(),
            has_audio,
        })
    }

    /// Current recording statistics.
    pub fn stats(&self) -> RecordStats {
        let (width, height) = self.shared.output_size();
        let (canvas_width, canvas_height) = self.shared.video_size();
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
            canvas_width,
            canvas_height,
            channels: Vec::new(),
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
        // 2. End the pipeline thread, which releases the encoder.
        if let Some(thread) = self.pipeline.take() {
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

        // Media Foundation leaves a valid container header even when the encode produced
        // nothing, which a player then refuses to open. Say so plainly instead of handing over
        // a file that cannot be played.
        if stats.output_bytes == 0 {
            return Err(
                "the recording finished but the file is empty: the encoder produced no output"
                    .into(),
            );
        }
        if stats.frames == 0 {
            return Err(
                "no frame reached the encoder, so the file has no video track".into(),
            );
        }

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
        if let Some(thread) = self.pipeline.take() {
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
    pipeline: JoinHandle<()>,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: &Shared,
) {
    shared.running.store(false, Ordering::Relaxed);
    if let Some(control) = control {
        let _ = control.stop();
    }
    let _ = pipeline.join();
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

        // Only read the pixels when the pacer is about to encode: on a moving screen this
        // arrives at up to 120 Hz and each read maps a whole staging texture.
        if !self.flags.shared.wants_frame.swap(false, Ordering::Relaxed) {
            // Remember that the screen changed; the pacer will ask for the newest pixels on
            // its next tick, which keeps the recording on time without copying every frame.
            self.flags.shared.dirty.store(true, Ordering::Relaxed);
            return Ok(());
        }

        // Every frame is copied at *its own* size. Freezing the canvas at the first frame's size
        // copied a resized window's rows with the wrong stride — the picture sheared and the
        // bottom of it was cut off. The pipeline scales whatever arrives into the output size, so
        // a window that resizes mid-recording now just gets scaled.
        let out_width = even(width).max(2);
        let out_height = even(height).max(2);
        let first = self.flags.shared.video_size() != (out_width, out_height);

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
        let needed = row_bytes * out_height as usize;

        // Reuse the buffer from the previous frame: allocating (and zeroing) several
        // megabytes per frame is measurable CPU when the screen is moving.
        let mut pixels = {
            let mut slot = self.flags.shared.scratch.lock();
            let mut buffer = slot.take().unwrap_or_default();
            buffer.resize(needed, 0);
            buffer
        };

        // Copy the visible rows top-down here, dropping the padding beyond the visible width
        // (`row_pitch > width * 4`). This is the capture's own size — the base canvas. The
        // pipeline scales it into the output size and reverses the rows in `scale_into`, right
        // before the frame goes to the encoder.
        for y in 0..out_height as usize {
            let start = y * row_pitch;
            let end = start + row_bytes;
            if end <= raw.len() {
                pixels[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(&raw[start..end]);
            }
        }

        if first {
            self.flags.shared.set_video_size(out_width, out_height);
        }

        // Swap the freshest pixels in and keep the previous buffer for reuse. Both happen
        // under one lock so the pacer can never take a frame that is half written.
        {
            let mut latest = self.flags.shared.latest.lock();
            if let Some(previous) = latest.take() {
                *self.flags.shared.scratch.lock() = Some(previous.pixels);
            }
            *latest = Some(FrameBuffer {
                width: out_width,
                height: out_height,
                pixels,
            });
        }
        self.flags.shared.dirty.store(false, Ordering::Relaxed);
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

/// Owns the encoder and feeds it at the requested frame rate, draining audio in-between.
///
/// Timestamps are in 100 ns ticks relative to the first frame: Media Foundation drops frames
/// whose timestamps go backwards or repeat, so a still screen must still advance the clock.
fn spawn_pipeline(
    settings: RecordSettings,
    fps: u32,
    encoder: Arc<Mutex<Option<VideoEncoder>>>,
    shared: Arc<Shared>,
    audio: Option<Receiver<Vec<i16>>>,
) -> JoinHandle<()> {
    let fps = fps.max(1);
    thread::spawn(move || {
        // The encoder must be built with the exact size the buffers will have: Media
        // Foundation rejects a sample whose size differs from the stream it was configured
        // with (`E_INVALIDARG`) and leaves a file no player can open. The first frame decides
        // the size, so wait for it instead of guessing.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if shared.video_size().0 > 0 {
                break;
            }
            if shared.failure.lock().is_some() {
                return;
            }
            if Instant::now() >= deadline {
                shared.fail("no video frame arrived before the encoder started".into());
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }

        // The captured canvas: what Windows actually delivers (OBS calls this the base canvas).
        let (captured_width, captured_height) = shared.video_size();
        let captured_width = even(captured_width).max(2);
        let captured_height = even(captured_height).max(2);
        if captured_width < 64 || captured_height < 64 {
            shared.fail(format!(
                "the captured area is only {captured_width}×{captured_height} pixels: H.264 needs \
                 at least 64×64, so pick a larger window or record the whole display"
            ));
            return;
        }

        // The output size (OBS calls this the scaled resolution). 0 means "same as the capture",
        // which is the unscaled case. The video track is the size the user chose — not whatever
        // the display is — and each frame is scaled into it below.
        let (width, height) = output_size(
            &settings,
            captured_width,
            captured_height,
        );
        match create_encoder(&settings, width, height, fps) {
            Ok(new_encoder) => *encoder.lock() = Some(new_encoder),
            Err(e) => {
                shared.fail(e);
                return;
            }
        }
        shared.set_video_size(captured_width, captured_height);
        shared.set_output_size(width, height);

        let frame_period = Duration::from_millis(1000 / fps as u64);
        // Frame timestamps come from the same wall clock the audio mixer follows, so the two
        // tracks cannot drift apart: the audio side produces samples from the elapsed recording
        // time, and each video frame is stamped with that same elapsed time. Counting fixed
        // steps instead let a slow frame silently shift video against audio.
        let mut last_frame_at = Instant::now();
        let started = last_frame_at;
        let mut last_ticks: i64 = -1;
        let mut last_frame: Option<FrameBuffer> = None;
        // Reused output buffer for the vertical flip, so each encoded frame does not allocate.
        let mut flip_scratch: Vec<u8> = Vec::new();

        // The encoder lives on this thread for the whole recording, so video and audio never
        // race for it. The mutex stays held until the recording ends, which is safe because no
        // other thread ever waits on it while running.
        let mut guard = encoder.lock();
        let Some(encoder) = guard.as_mut() else {
            return;
        };

        loop {
            if !shared.is_running() || shared.failure.lock().is_some() {
                return;
            }

            // ---- audio: the mixer already paces itself against the recording clock -------
            if let Some(rx) = audio.as_ref() {
                loop {
                    match rx.try_recv() {
                        Ok(samples) if !samples.is_empty() => {
                            // Interleaved 16-bit little-endian, exactly what the encoder wants.
                            let mut bytes = Vec::with_capacity(samples.len() * 2);
                            let mut peak = 0.0f32;
                            let mut energy = 0.0f32;
                            for sample in &samples {
                                bytes.extend_from_slice(&sample.to_le_bytes());
                                let level = *sample as f32 / i16::MAX as f32;
                                energy += level * level;
                                if level.abs() > peak {
                                    peak = level.abs();
                                }
                            }
                            let rms = (energy / samples.len() as f32).sqrt();
                            let previous = shared.peak();
                            shared.set_peak(previous * 0.8 + rms.min(0.75) * 0.2);

                            if let Err(e) = encoder.send_audio_buffer(&bytes, 0) {
                                shared.fail(format!("the encoder rejected audio: {e}"));
                                return;
                            }
                        }
                        Ok(_) => break,
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => break,
                    }
                }
            }

            // ---- video: one frame every 1/fps, repeating the newest capture --------------
            let elapsed = last_frame_at.elapsed();
            if elapsed < frame_period {
                thread::sleep(TICK.min(frame_period - elapsed));
                continue;
            }

            // A stalled machine skips the frames that are already late rather than bursting.
            let late = (elapsed.as_millis() / frame_period.as_millis().max(1)) as u64;
            if late > 1 {
                shared.dropped.fetch_add(late - 1, Ordering::Relaxed);
            }
            last_frame_at = Instant::now();

            // Ask the capture callback for fresh pixels on this tick. It is a swap, not a
            // lock: if a frame was already read, the pacer just reuses the last one.
            shared.wants_frame.store(true, Ordering::Relaxed);
            if let Some(frame) = shared.latest.lock().take() {
                last_frame = Some(frame);
            }
            let Some(frame) = last_frame.as_ref() else {
                continue;
            };

            // The frame is always scaled into the configured output size: that is what makes
            // the file the resolution the user picked rather than the display's own, and it
            // also means a capture that changes size cannot desync the encoder.
            //
            // `send_frame_buffer` wants bottom-up rows: Media Foundation treats a buffer with
            // no explicit stride as bottom-up, so the rows are written in reverse order.
            scale_into(
                &frame.pixels,
                frame.width,
                frame.height,
                width,
                height,
                &mut flip_scratch,
            );

            // 100 ns ticks since the first frame. Media Foundation drops a frame whose
            // timestamp repeats or goes backwards, so this must always advance.
            let ticks = (started.elapsed().as_nanos() / 100) as i64;
            let ticks = ticks.max(last_ticks + 1);
            last_ticks = ticks;

            match encoder.send_frame_buffer(&flip_scratch, ticks) {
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

/// Decides the size of the video track.
///
/// An explicit request wins, rounded down to even (H.264 codes in 2×2 chroma blocks). With no
/// request — or an unusable one — the capture's own size is used, which is the unscaled case.
/// The width is kept even for the same reason; the aspect ratio is whatever the user asked for,
/// exactly as OBS lets the output resolution differ from the canvas.
fn output_size(settings: &RecordSettings, captured_width: u32, captured_height: u32) -> (u32, u32) {
    let width = even(settings.output_width).max(2);
    let height = even(settings.output_height).max(2);
    if width >= 64 && height >= 64 {
        (width, height)
    } else {
        (even(captured_width).max(2), even(captured_height).max(2))
    }
}

/// Writes a top-down BGRA frame into `out` as bottom-up rows of `out_width` × `out_height`,
/// scaling it to fill. Media Foundation reads a buffer with no explicit stride as bottom-up,
/// which is why the rows land in reverse order here.
///
/// This is the downscale between OBS's canvas and its output. Each output pixel is the average
/// of the source pixels it covers — the filter OBS calls "area", the right one for shrinking,
/// because picking one pixel or interpolating four throws most of the source away and makes
/// fine detail shimmer. The average is done in two passes (each source row is reduced across
/// first, then those rows are averaged down) so a 4K → 1080p frame costs about one pass over
/// the source rather than one pass per output pixel.
fn scale_into(
    pixels: &[u8],
    width: u32,
    height: u32,
    out_width: u32,
    out_height: u32,
    out: &mut Vec<u8>,
) {
    let row_bytes = out_width as usize * 4;
    out.resize(row_bytes * out_height as usize, 0);
    if width == 0 || height == 0 || out_width == 0 || out_height == 0 {
        return;
    }

    // Anything past the pixels actually present is not read: the capture can change size under
    // us, and a short buffer must not be read out of bounds.
    let usable_rows = (pixels.len() / (width as usize * 4)).min(height as usize) as u32;
    if usable_rows == 0 {
        return;
    }
    let height = usable_rows;
    let source_row = width as usize * 4;

    // Same size in and out: a straight copy, in reverse row order. (A frame that arrived short
    // is not an identity case: it has fewer rows than the output wants, so it goes through the
    // averaging path and is stretched to fill.)
    if width == out_width && height == out_height {
        for y in 0..out_height as usize {
            let source_start = y * source_row;
            let target_start = (out_height as usize - 1 - y) * row_bytes;
            out[target_start..target_start + row_bytes]
                .copy_from_slice(&pixels[source_start..source_start + source_row]);
        }
        return;
    }

    // Fixed-point step from output to source: 16 fractional bits is plenty for any screen size.
    // Each output pixel covers `x0..x1` of the source, and the edges are held inside the frame
    // so the last column and row never read past it.
    let step_x = ((width as u64) << 16) / out_width as u64;
    let step_y = ((height as u64) << 16) / out_height as u64;

    let mut spans_x: Vec<(usize, usize)> = Vec::with_capacity(out_width as usize);
    for x in 0..out_width as usize {
        let x0 = ((x as u64 * step_x) >> 16).min(width as u64 - 1) as usize;
        let x1 = ((((x + 1) as u64 * step_x) >> 16) as usize)
            .max(x0 + 1)
            .min(width as usize);
        spans_x.push((x0, x1));
    }

    // Row accumulators, reused for every output row.
    let mut sums: Vec<u32> = vec![0; out_width as usize * 4];

    for y in 0..out_height as usize {
        let y0 = ((y as u64 * step_y) >> 16).min(height as u64 - 1) as usize;
        let y1 = ((((y + 1) as u64 * step_y) >> 16) as usize)
            .max(y0 + 1)
            .min(height as usize);
        let span_y = y1 - y0;

        sums.fill(0);
        for sy in y0..y1 {
            let row = sy * source_row;
            for (x, &(x0, x1)) in spans_x.iter().enumerate() {
                let mut b = 0u32;
                let mut g = 0u32;
                let mut r = 0u32;
                let mut a = 0u32;
                for sx in x0..x1 {
                    let index = row + sx * 4;
                    b += pixels[index] as u32;
                    g += pixels[index + 1] as u32;
                    r += pixels[index + 2] as u32;
                    a += pixels[index + 3] as u32;
                }
                let slot = x * 4;
                sums[slot] += b;
                sums[slot + 1] += g;
                sums[slot + 2] += r;
                sums[slot + 3] += a;
            }
        }

        let target_start = (out_height as usize - 1 - y) * row_bytes;
        for (x, &(x0, x1)) in spans_x.iter().enumerate() {
            let count = (span_y * (x1 - x0)) as u32;
            if count == 0 {
                continue;
            }
            let slot = x * 4;
            out[target_start + slot] = (sums[slot] / count) as u8;
            out[target_start + slot + 1] = (sums[slot + 1] / count) as u8;
            out[target_start + slot + 2] = (sums[slot + 2] / count) as u8;
            out[target_start + slot + 3] = (sums[slot + 3] / count) as u8;
        }
    }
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

    // Keep to the settings the library's own examples use: the container, H.264 profile and
    // rate control are then whatever Media Foundation defaults to for the machine.
    let video = VideoSettingsBuilder::new(width, height)
        .sub_type(VideoSettingsSubType::H264)
        .bitrate(bitrate)
        .frame_rate(fps.clamp(1, 120));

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
