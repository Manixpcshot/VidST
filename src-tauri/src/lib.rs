//! VidST — a screen recording studio for Windows.
//!
//! The Rust side owns capture, encoding and updates; the WebView UI drives it through the
//! commands in [`commands`].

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
        let output_dir = initial_output_dir();
        Self {
            recorder: Arc::new(Mutex::new(None)),
            output_dir: Mutex::new(output_dir),
        }
    }
}

/// `Videos/VidST` inside the user's home, or the temp folder as a fallback.
fn initial_output_dir() -> String {
    let home = std::env::var("USERPROFILE")
        .or_else(|_| std::env::var("HOME"))
        .unwrap_or_else(|_| ".".to_string());
    let dir = std::path::Path::new(&home).join("Videos").join("VidST");
    dir.to_string_lossy().to_string()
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
fn list_monitors() -> Vec<MonitorInfo> {
    recording::list_monitors()
}

#[tauri::command]
fn list_windows() -> Vec<WindowInfo> {
    recording::list_windows()
}

#[tauri::command]
fn list_audio_devices() -> Vec<AudioDeviceInfo> {
    let mut devices = audio::list_output_devices();
    devices.extend(audio::list_input_devices());
    devices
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
fn start_recording(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    settings: RecordSettings,
) -> Result<(), String> {
    let mut slot = state.recorder.lock();
    if slot.is_some() {
        return Err("a recording is already running".into());
    }

    let mut settings = settings;
    if settings.output_path.trim().is_empty() {
        let stamp = chrono_stamp();
        settings.output_path = std::path::Path::new(&state.output_dir.lock().clone())
            .join(format!("VidST-{stamp}.mp4"))
            .to_string_lossy()
            .to_string();
    }

    let recorder = Recorder::start(settings)?;
    let stats = recorder.stats();
    *slot = Some(recorder);
    drop(slot);

    let _ = app.emit("record-started", stats);
    Ok(())
}

/// Polled by the UI while recording to drive the timer, meter and counters.
#[tauri::command]
fn recording_stats(state: State<'_, AppState>) -> Option<RecordStats> {
    let slot = state.recorder.lock();
    slot.as_ref().map(Recorder::stats)
}

#[tauri::command]
fn stop_recording(app: tauri::AppHandle, state: State<'_, AppState>) -> Result<RecordingResult, String> {
    let recorder = state.recorder.lock().take();
    let Some(recorder) = recorder else {
        return Err("no recording is running".into());
    };
    let result = recorder.stop()?;
    let _ = app.emit("record-stopped", &result);
    Ok(result)
}

/// Local time stamp used for default file names, e.g. `2027-01-01_14-05-33`.
fn chrono_stamp() -> String {
    // Avoids pulling in a date crate: seconds since the epoch is enough to be unique, and
    // Windows itself formats the readable part.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    let millis = now.subsec_millis();
    format!("{secs}-{millis}")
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
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_title("VidST Studio");
            }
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
