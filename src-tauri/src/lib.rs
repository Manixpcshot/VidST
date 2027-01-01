//! VidST — a screen recording studio for Windows.
//!
//! The Rust side owns capture, encoding and updates; the WebView UI drives it through the
//! commands below.
//!
//! Every command that touches the Windows capture or audio stack runs on a blocking-friendly
//! thread, never on the Tauri IPC thread: enumerating displays loads COM and creates a
//! `Direct3D11` device, and starting a recording creates an encoder — both take long enough to
//! freeze the window if they run where the IPC call lands.

pub mod audio;
pub mod format;
pub mod recording;

#[cfg(not(target_os = "windows"))]
compile_error!("VidST records the Windows desktop: build it for a Windows target.");

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tauri::{Emitter, Manager, State};

use format::{
    AppInfo, AudioDeviceInfo, MonitorInfo, RecordSettings, RecordStats, RecordingResult,
    WindowInfo,
};
use recording::Recorder;

/// Everything the app keeps alive between commands.
pub struct AppState {
    recorder: Arc<Mutex<Option<Recorder>>>,
    output_dir: Mutex<String>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            recorder: Arc::new(Mutex::new(None)),
            output_dir: Mutex::new(initial_output_dir()),
        }
    }
}

/// `Videos/VidST` inside the user's home.
fn initial_output_dir() -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    std::path::Path::new(&home)
        .join("Videos")
        .join("VidST")
        .to_string_lossy()
        .to_string()
}

/// Runs `work` on a blocking thread so a slow Windows call cannot freeze the WebView.
async fn blocker<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| format!("task failed: {e}"))?
}

#[tauri::command]
fn app_info() -> AppInfo {
    AppInfo {
        name: "VidST".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        platform: std::env::consts::OS.into(),
        target: format!("{}-{}", std::env::consts::ARCH, std::env::consts::OS),
    }
}

#[tauri::command]
async fn list_monitors() -> Result<Vec<MonitorInfo>, String> {
    blocker(|| Ok(recording::list_monitors())).await
}

#[tauri::command]
async fn list_windows() -> Result<Vec<WindowInfo>, String> {
    blocker(|| Ok(recording::list_windows())).await
}

#[tauri::command]
async fn list_audio_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    blocker(|| {
        let mut devices = audio::list_output_devices();
        devices.extend(audio::list_input_devices());
        Ok(devices)
    })
    .await
}

#[tauri::command]
fn default_output_dir(state: State<'_, AppState>) -> String {
    let dir = state.output_dir.lock().clone();
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[tauri::command]
fn set_output_dir(state: State<'_, AppState>, dir: String) -> String {
    *state.output_dir.lock() = dir.clone();
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[tauri::command]
fn is_recording(state: State<'_, AppState>) -> bool {
    state.recorder.lock().is_some()
}

#[tauri::command]
async fn start_recording(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    settings: RecordSettings,
) -> Result<(), String> {
    let slot = state.recorder.clone();
    if slot.lock().is_some() {
        return Err("a recording is already running".into());
    }

    let mut settings = settings;
    if settings.output_path.trim().is_empty() {
        let dir = state.output_dir.lock().clone();
        let _ = std::fs::create_dir_all(&dir);
        settings.output_path = std::path::Path::new(&dir)
            .join(format!("{}.mp4", default_file_stem()))
            .to_string_lossy()
            .to_string();
    }

    // Building the encoder and the capture session takes a few hundred milliseconds; keep it
    // off the IPC thread.
    let recorder = blocker(move || Recorder::start(settings)).await?;
    let stats = recorder.stats();
    *slot.lock() = Some(recorder);

    let _ = app.emit("record-started", stats);
    Ok(())
}

/// Polled by the UI while recording to drive the timer, meter and counters.
#[tauri::command]
fn recording_stats(state: State<'_, AppState>) -> Option<RecordStats> {
    state.recorder.lock().as_ref().map(Recorder::stats)
}

#[tauri::command]
async fn stop_recording(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
) -> Result<RecordingResult, String> {
    let recorder = state.recorder.lock().take();
    let Some(recorder) = recorder else {
        return Err("no recording is running".into());
    };

    // Flushing the encoder writes the trailing index of the MP4 and can take a moment.
    let result = blocker(move || recorder.stop()).await?;
    let _ = app.emit("record-stopped", &result);
    Ok(result)
}

/// A readable file name for a recording: `VidST-2027-01-01-084512`.
fn default_file_stem() -> String {
    // `SystemTime` has no calendar; borrow the local clock through a short-lived `chrono`-free
    // formatter by reading the Unix timestamp and converting it with a small civil-date
    // conversion, which keeps the dependency list short.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs() as i64;
    let millis = now.subsec_millis();
    let (year, month, day) = civil_from_days(secs.div_euclid(86_400));
    let second_of_day = secs.rem_euclid(86_400);
    let hour = second_of_day / 3600;
    let minute = (second_of_day % 3600) / 60;
    let second = second_of_day % 60;
    format!("VidST-{year:04}-{month:02}-{day:02}-{hour:02}{minute:02}{second:02}-{millis:03}")
}

/// Howard Hinnant's days-to-civil-date algorithm (UTC).
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Auto-update plumbing: expose the plugin to the WebView and check once at start-up.
fn spawn_update_check(app: tauri::AppHandle) {
    let checked = Arc::new(AtomicBool::new(false));
    tauri::async_runtime::spawn(async move {
        if checked.swap(true, Ordering::SeqCst) {
            return;
        }
        use tauri_plugin_updater::UpdaterExt;
        match app.updater() {
            Ok(updater) => match updater.check().await {
                Ok(Some(update)) => {
                    let _ = app.emit("update-available", &update.version);
                }
                Ok(None) => {}
                Err(e) => eprintln!("[vidst] update check failed: {e}"),
            },
            Err(e) => eprintln!("[vidst] updater unavailable: {e}"),
        }
    });
}

/// Builds and runs the application.
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_process::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(AppState::default())
        .setup(|app| {
            spawn_update_check(app.handle().clone());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            app_info,
            list_monitors,
            list_windows,
            list_audio_devices,
            default_output_dir,
            set_output_dir,
            is_recording,
            start_recording,
            recording_stats,
            stop_recording,
        ])
        .run(tauri::generate_context!())
        .expect("error while running VidST");
}
