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
            MinimumUpdateIntervalSettings::Custom(Duration::from_millis(1000 / PREVIEW_FPS as u64)),
            DirtyRegionSettings::Default,
            ColorFormat::Bgra8,
            PreviewFlags {
                app: app.clone(),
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
        })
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
    app: tauri::AppHandle,
    shared: Arc<Shared>,
}

struct PreviewHandler {
    flags: PreviewFlags,
    last_sent: Instant,
    /// Built once and reused: constructing the WIC encoder per frame is measurable work.
    encoder: Option<ImageEncoder>,
    /// Scratch buffers reused per frame instead of allocated fresh.
    pixels: Vec<u8>,
    scaled: Vec<u8>,
}

impl GraphicsCaptureApiHandler for PreviewHandler {
    type Flags = PreviewFlags;
    type Error = String;

    fn new(ctx: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            flags: ctx.flags,
            last_sent: Instant::now() - Duration::from_secs(1),
            encoder: None,
            pixels: Vec::new(),
            scaled: Vec::new(),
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
        // Windows delivers frames whenever the screen changes, which can be ~120 Hz. The
        // preview only needs a few per second, so most frames are dropped here.
        if self.last_sent.elapsed() < Duration::from_millis(1000 / PREVIEW_FPS as u64) {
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
                let message = format!("preview could not read a frame: {e}");
                self.flags.shared.fail(message);
                return Ok(());
            }
        };

        let row_pitch = buffer.row_pitch() as usize;
        let raw = buffer.as_raw_buffer();
        let row_bytes = width as usize * 4;
        self.pixels.resize(row_bytes * height as usize, 0);
        for y in 0..height as usize {
            let start = y * row_pitch;
            let end = start + row_bytes;
            if end <= raw.len() {
                self.pixels[y * row_bytes..(y + 1) * row_bytes].copy_from_slice(&raw[start..end]);
            }
        }

        // Downscale before encoding so the WebView receives something small.
        let (out_width, out_height) = downscale_into(
            &self.pixels,
            width,
            height,
            MAX_PREVIEW_WIDTH,
            &mut self.scaled,
        );

        if self.encoder.is_none() {
            match ImageEncoder::new(ImageFormat::Jpeg, ImageEncoderPixelFormat::Bgra8) {
                Ok(encoder) => self.encoder = Some(encoder),
                Err(e) => {
                    self.flags.shared.fail(format!("preview encoder unavailable: {e}"));
                    return Ok(());
                }
            }
        }
        let Some(encoder) = self.encoder.as_ref() else {
            return Ok(());
        };

        match encoder.encode(&self.scaled, out_width, out_height) {
            Ok(jpeg) => {
                let payload = PreviewFrame {
                    width: out_width,
                    height: out_height,
                    data: base64(&jpeg),
                    timestamp: unix_millis(),
                };
                let _ = self.flags.app.emit("preview-frame", payload);
                self.flags.shared.delivered.store(true, Ordering::Relaxed);
            }
            Err(e) => {
                self.flags.shared.fail(format!("preview encode failed: {e}"));
            }
        }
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
