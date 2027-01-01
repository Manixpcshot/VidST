//! A low-rate capture used only to draw the studio preview.
//!
//! OBS shows the canvas before you record, so you can see what you are about to capture. This
//! does the same: a second Windows Graphics Capture session runs at a handful of frames per
//! second, scales nothing, and pushes a JPEG to the WebView a few times a second. It is
//! deliberately separate from the recording session — the recording path never shares a
//! device, an encoder or a thread with this one.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use tauri::{Emitter, Manager};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::encoder::{ImageEncoder, ImageEncoderPixelFormat, ImageFormat};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings,
    GraphicsCaptureItemType, MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
    UnsupportedOptionPolicy,
};
use windows_capture::window::Window;

use crate::format::CaptureTarget;

/// How often a preview frame is produced. The studio preview is a thumbnail, not a monitor:
/// at 5 fps and 640 px it costs a fraction of what 8 fps at 960 px did, and it still feels
/// live. The UI can pause it entirely from Settings.
const PREVIEW_FPS: u32 = 5;
/// Widest preview frame sent to the WebView. The UI scales it down anyway.
const MAX_PREVIEW_WIDTH: u32 = 640;
/// The time between two preview frames.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(1000 / PREVIEW_FPS as u64);

/// Everything the preview threads share.
struct Shared {
    /// Set while the preview should keep running.
    running: AtomicBool,
    /// The newest frame reached the WebView at least once.
    delivered: AtomicBool,
    failure: Mutex<Option<String>>,
}

impl Shared {
    fn fail(&self, message: String) {
        let mut slot = self.failure.lock();
        if slot.is_none() {
            *slot = Some(message);
        }
        self.running.store(false, Ordering::Relaxed);
    }
}

/// A running preview session. Dropping it stops the capture.
pub struct Preview {
    control: Option<CaptureControl<PreviewHandler, String>>,
    shared: Arc<Shared>,
    emit: Option<JoinHandle<()>>,
    /// Held so the encoding thread lives as long as the preview does.
    worker: Arc<Worker>,
}

impl Preview {
    /// Starts showing `target` in the UI. Returns once the session is requested; frames arrive
    /// through the `preview-frame` event as they are produced.
    pub fn start(app: tauri::AppHandle, settings: PreviewTarget) -> Result<Self, String> {
        let shared = Arc::new(Shared {
            running: AtomicBool::new(true),
            delivered: AtomicBool::new(false),
            failure: Mutex::new(None),
        });

        // The worker that encodes and emits, separate from the capture callback.
        let worker = Arc::new(Worker::spawn(app.clone(), shared.clone()));

        let item = resolve_item(&settings)?;
        let mut capture_settings = Settings::new(
            item,
            if settings.cursor {
                CursorCaptureSettings::WithCursor
            } else {
                CursorCaptureSettings::WithoutCursor
            },
            DrawBorderSettings::WithoutBorder,
            SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Custom(PREVIEW_INTERVAL),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            PreviewFlags {
                worker: worker.clone(),
                shared: shared.clone(),
            },
        );
        capture_settings = capture_settings.unsupported_option_policy(UnsupportedOptionPolicy::Skip);

        let control = PreviewHandler::start_free_threaded(capture_settings)
            .map_err(|e| format!("preview unavailable: {e}"))?;

        // A watchdog: a still screen produces no frames at all, so the UI is told when the
        // preview is alive but idle.
        let emit = thread::spawn({
            let shared = shared.clone();
            let app = app.clone();
            move || loop {
                thread::sleep(Duration::from_millis(500));
                if !shared.running.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(failure) = shared.failure.lock().clone() {
                    let _ = app.emit("preview-error", failure);
                    break;
                }
            }
        });

        Ok(Self {
            control: Some(control),
            shared,
            emit: Some(emit),
            worker,
        })
    }

    /// Whether the session is still alive: the captured window may have closed or the display
    /// layout may have changed, either of which ends it without the UI asking.
    pub fn is_running(&self) -> bool {
        self.shared.running.load(Ordering::Relaxed)
    }

    /// Stops the preview.
    pub fn stop(&mut self) {
        self.shared.running.store(false, Ordering::Relaxed);
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
        if let Some(thread) = self.emit.take() {
            let _ = thread.join();
        }
        // Dropping the last Arc<Worker> joins the encoding thread (via its own Drop), which
        // must happen after the capture has stopped, so no frame lands mid-shutdown.
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop();
    }
}

/// What the preview should show.
#[derive(Debug, Clone)]
pub struct PreviewTarget {
    pub target: CaptureTarget,
    pub monitor_index: u32,
    pub window_handle: i64,
    pub cursor: bool,
}

fn resolve_item(settings: &PreviewTarget) -> Result<CaptureItem, String> {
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

struct PreviewFlags {
    worker: Arc<Worker>,
    shared: Arc<Shared>,
}

struct PreviewHandler {
    flags: PreviewFlags,
    last_sent: Instant,
}

/// The newest pixels, waiting to be scaled, encoded and sent.
struct Pending {
    width: u32,
    height: u32,
    pixels: Vec<u8>,
}

/// The thread that turns captured pixels into a frame the WebView can draw.
///
/// Encoding is genuinely slow — a WMI/WIC JPEG round trip plus a base64 pass — and it used to
/// run inside the Windows Graphics Capture callback, which is a WinRT event handler that must
/// return quickly. Blocking it stalled the capture session and made the preview stutter, so the
/// callback now only copies pixels and hands them over.
struct Worker {
    pending: Arc<Mutex<Option<Pending>>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn spawn(app: tauri::AppHandle, shared: Arc<Shared>) -> Self {
        let pending: Arc<Mutex<Option<Pending>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));

        let thread = thread::Builder::new()
            .name("preview-encode".into())
            .spawn({
                let pending = pending.clone();
                let stop = stop.clone();
                move || {
                    // Built once and reused: constructing the WIC encoder per frame is
                    // measurable work, and so is allocating the scratch buffers.
                    // The capture frame is BGRA8 (windows_capture hands over WGC's buffer
                    // untouched) and this encoder maps Bgra8 straight to WIC's BGRA, so the
                    // channels are already in the order the JPEG writer expects.
                    let encoder = match ImageEncoder::new(
                        ImageFormat::Jpeg,
                        ImageEncoderPixelFormat::Bgra8,
                    ) {
                        Ok(encoder) => Some(encoder),
                        Err(e) => {
                            shared.fail(format!("preview encoder unavailable: {e}"));
                            None
                        }
                    };
                    let mut scaled: Vec<u8> = Vec::new();

                    while !stop.load(Ordering::Relaxed) {
                        // Wait for the next frame: the capture callback leaves one whenever the
                        // screen changes, at whatever rate Windows chooses — and it has already
                        // dropped the ones too close together, so everything handed over here is
                        // already at the preview rate and is sent at once. Throttling a second
                        // time would throw away the frame the callback just decided to send, and
                        // the screen may not change again for far longer than a frame period.
                        let frame = pending.lock().take();
                        let Some(frame) = frame else {
                            thread::sleep(Duration::from_millis(4));
                            continue;
                        };

                        let Some(encoder) = encoder.as_ref() else {
                            continue;
                        };

                        let (out_width, out_height) = downscale_into(
                            &frame.pixels,
                            frame.width,
                            frame.height,
                            MAX_PREVIEW_WIDTH,
                            &mut scaled,
                        );
                        match encoder.encode(&scaled, out_width, out_height) {
                            Ok(jpeg) => {
                                let payload = PreviewFrame {
                                    width: out_width,
                                    height: out_height,
                                    data: base64(&jpeg),
                                    timestamp: unix_millis(),
                                };
                                let _ = app.emit("preview-frame", payload);
                                shared.delivered.store(true, Ordering::Relaxed);
                            }
                            Err(e) => {
                                eprintln!("[vidst] preview encode failed: {e}");
                            }
                        }
                    }
                }
            })
            .ok();

        Self {
            pending,
            stop,
            thread,
        }
    }

    /// Hands freshly copied pixels to the worker. Only the newest frame matters.
    fn submit(&self, frame: Pending) {
        *self.pending.lock() = Some(frame);
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl GraphicsCaptureApiHandler for PreviewHandler {
    type Flags = PreviewFlags;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            flags: ctx.flags,
            last_sent: Instant::now() - Duration::from_secs(1),
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut Frame,
        _control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if !self.flags.shared.running.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Windows delivers frames whenever the screen changes, which can be ~120 Hz. Nothing
        // the preview needs happens more often than a few times a second, so the rest is skipped
        // here — before the expensive read — and the worker encodes at its own pace.
        //
        // The gate is deliberately a little shorter than the interval the capture session is
        // configured with: comparing against the exact same interval drops a frame whenever the
        // delivery is a fraction of a millisecond early, which is most of the time, and that
        // halves the preview rate.
        if self.last_sent.elapsed() < PREVIEW_INTERVAL * 3 / 4 {
            return Ok(());
        }
        self.last_sent = Instant::now();

        let width = frame.width();
        let height = frame.height();
        if width == 0 || height == 0 {
            return Ok(());
        }

        let mut buffer = match frame.buffer() {
            Ok(buffer) => buffer,
            Err(e) => {
                eprintln!("[vidst] preview could not read a frame: {e}");
                return Ok(());
            }
        };

        let row_pitch = buffer.row_pitch() as usize;
        let raw = buffer.as_raw_buffer();
        let row_bytes = width as usize * 4;
        let mut pixels = vec![0u8; row_bytes * height as usize];
        for y in 0..height as usize {
            let start = y * row_pitch;
            let end = start + row_bytes;
            if end <= raw.len() {
                pixels[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(&raw[start..end]);
            }
        }

        self.flags.worker.submit(Pending {
            width,
            height,
            pixels,
        });
        Ok(())
    }

    fn on_closed(&mut self) -> Result<(), Self::Error> {
        self.flags.shared.running.store(false, Ordering::Relaxed);
        Ok(())
    }

    fn on_options_skipped(&mut self, _options: &[windows_capture::settings::CaptureOption]) {}
}

/// Frame pushed to the UI. The JPEG travels as base64 so the event payload stays one compact
/// string instead of a JSON array of tens of thousands of numbers.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    /// Base64-encoded JPEG.
    pub data: String,
    pub timestamp: u64,
}

/// Standard base64. Written out here rather than pulling in a crate for one call.
fn base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn unix_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Box-filters the frame down to at most `max_width`, keeping the aspect ratio, writing into
/// `out` so no buffer is allocated per frame.
///
/// The factor is chosen once and then applied uniformly, so a 4K display costs one pass over
/// the pixels rather than one per output pixel.
fn downscale_into(
    pixels: &[u8],
    width: u32,
    height: u32,
    max_width: u32,
    out: &mut Vec<u8>,
) -> (u32, u32) {
    if width <= max_width {
        out.clear();
        out.extend_from_slice(pixels);
        return (width, height);
    }

    let factor = (width + max_width - 1) / max_width;
    let out_width = (width / factor).max(1);
    let out_height = (height / factor).max(1);
    out.resize(out_width as usize * out_height as usize * 4, 0);

    for oy in 0..out_height as usize {
        let sy0 = oy * factor as usize;
        for ox in 0..out_width as usize {
            let sx0 = ox * factor as usize;

            let mut sums = [0u32; 4];
            let mut count = 0u32;
            for dy in 0..factor as usize {
                let sy = sy0 + dy;
                if sy >= height as usize {
                    break;
                }
                let row = sy * width as usize;
                for dx in 0..factor as usize {
                    let sx = sx0 + dx;
                    if sx >= width as usize {
                        break;
                    }
                    let index = (row + sx) * 4;
                    if index + 3 < pixels.len() {
                        sums[0] += pixels[index] as u32;
                        sums[1] += pixels[index + 1] as u32;
                        sums[2] += pixels[index + 2] as u32;
                        sums[3] += pixels[index + 3] as u32;
                        count += 1;
                    }
                }
            }
            if count == 0 {
                continue;
            }
            let out_index = (oy * out_width as usize + ox) * 4;
            out[out_index] = (sums[0] / count) as u8;
            out[out_index + 1] = (sums[1] / count) as u8;
            out[out_index + 2] = (sums[2] / count) as u8;
            out[out_index + 3] = (sums[3] / count) as u8;
        }
    }

    (out_width, out_height)
}
