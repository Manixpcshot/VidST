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
pub mod preview;
pub mod recording;

#[cfg(not(target_os = "windows"))]
compile_error!("VidST records the Windows desktop: build it for a Windows target.");

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;
use tauri::{Emitter, Manager, State};

use format::{
    AppInfo, AudioDeviceInfo, MixerChannel, MixerChannelState, MonitorInfo, RecordSettings,
    RecordStats, RecordingResult, WindowInfo,
};
use audio::{AudioEngine, ChannelSettings, SourceKind};
use recording::Recorder;

/// Everything the app keeps alive between commands.
pub struct AppState {
    recorder: Arc<Mutex<Option<Recorder>>>,
    output_dir: Mutex<String>,
    /// The always-on audio mixer (desktop audio + microphone), like OBS's mixer dock.
    audio: Arc<AudioEngine>,
    /// The studio preview session, when one is running.
    preview: Arc<Mutex<Option<preview::Preview>>>,
    /// Keeps the mixer connected to the running recording.
    audio_sink: Mutex<Option<audio::AudioSink>>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            recorder: Arc::new(Mutex::new(None)),
            output_dir: Mutex::new(initial_output_dir()),
            audio: Arc::new(AudioEngine::start(
                ChannelSettings::default(),
                ChannelSettings::default(),
            )),
            preview: Arc::new(Mutex::new(None)),
            audio_sink: Mutex::new(None),
        }
    }
}

/// Maps the wire channel name to the mixer channel.
fn source_of(channel: MixerChannel) -> SourceKind {
    match channel {
        MixerChannel::DesktopAudio => SourceKind::Desktop,
        MixerChannel::Microphone => SourceKind::Microphone,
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

/// Playback endpoints (for the Desktop Audio channel).
#[tauri::command]
async fn list_playback_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    blocker(|| Ok(audio::list_output_devices())).await
}

/// Microphone endpoints.
#[tauri::command]
async fn list_microphone_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    blocker(|| Ok(audio::list_input_devices())).await
}

/// Live state of both mixer channels, polled by the UI for the meters.
#[tauri::command]
fn mixer_state(state: State<'_, AppState>) -> Vec<MixerChannelState> {
    state.audio.channels()
}

/// Turns a channel on or off (OBS's per-channel on/off switch).
#[tauri::command]
fn set_channel_enabled(
    state: State<'_, AppState>,
    channel: MixerChannel,
    enabled: bool,
) -> Result<(), String> {
    state.audio.set_enabled(source_of(channel), enabled);
    Ok(())
}

/// Sets a channel's fader position. `volume` is linear gain, 0.0 ..= 2.0.
#[tauri::command]
fn set_channel_volume(
    state: State<'_, AppState>,
    channel: MixerChannel,
    volume: f32,
) -> Result<(), String> {
    state.audio.set_volume(source_of(channel), volume);
    Ok(())
}

/// Mutes or unmutes a channel.
#[tauri::command]
fn set_channel_muted(
    state: State<'_, AppState>,
    channel: MixerChannel,
    muted: bool,
) -> Result<(), String> {
    state.audio.set_muted(source_of(channel), muted);
    Ok(())
}

/// Points a channel at a different endpoint; an empty id means the system default.
#[tauri::command]
fn set_channel_device(
    state: State<'_, AppState>,
    channel: MixerChannel,
    device_id: String,
) -> Result<(), String> {
    state.audio.set_device(source_of(channel), device_id);
    Ok(())
}

/// Starts (or restarts) the studio preview for the given capture target.
#[tauri::command]
async fn start_preview(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    target: format::CaptureTarget,
    monitor_index: u32,
    window_handle: i64,
    cursor: bool,
) -> Result<(), String> {
    let previews = state.preview.clone();
    blocker(move || {
        // Drop the previous session first: two capture sessions on one item is wasteful and
        // the old one would keep emitting frames for the old target.
        *previews.lock() = None;

        let preview = preview::Preview::start(
            app,
            preview::PreviewTarget {
                target,
                monitor_index,
                window_handle,
                cursor,
            },
        )?;
        *previews.lock() = Some(preview);
        Ok(())
    })
    .await
}

/// Stops the studio preview.
#[tauri::command]
fn stop_preview(state: State<'_, AppState>) -> Result<(), String> {
    *state.preview.lock() = None;
    Ok(())
}

/// Whether a preview session is alive. A session ends by itself when the captured window closes
/// or the display layout changes, and the studio uses this to start a new one.
#[tauri::command]
fn preview_running(state: State<'_, AppState>) -> bool {
    state
        .preview
        .lock()
        .as_ref()
        .is_some_and(|preview| preview.is_running())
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

    // Point the live mixer at what the user chose in the UI, so the meters in the studio and
    // the audio in the file are the same channels.
    state.audio.update(SourceKind::Desktop, |channel| {
        channel.enabled = settings.system_audio;
        channel.device_id = settings.desktop_device_id.clone();
        channel.volume = settings.desktop_volume.clamp(0.0, 2.0);
        channel.muted = settings.desktop_muted;
    });
    state.audio.update(SourceKind::Microphone, |channel| {
        channel.enabled = settings.microphone;
        channel.device_id = settings.microphone_device_id.clone();
        channel.volume = settings.microphone_volume.clamp(0.0, 2.0);
        channel.muted = settings.microphone_muted;
    });

    // Blocks from the mixer reach the encoder through this channel; the guard detaches it.
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<i16>>(512);
    let wants_audio = settings.system_audio || settings.microphone;

    // Building the encoder and the capture session takes a few hundred milliseconds; keep it
    // off the IPC thread.
    let recorder = blocker(move || Recorder::start(settings, if wants_audio { Some(rx) } else { None }))
        .await;
    let recorder = match recorder {
        Ok(recorder) => recorder,
        Err(e) => return Err(e),
    };

    // The mixer's clock starts here, not before the encoder was built: the audio track's zero
    // has to be the same moment as the video's, or the sound runs ahead of the picture by
    // however long the encoder took to open.
    let sink = state.audio.attach_sink(tx);

    let stats = recorder.stats();
    *slot.lock() = Some(recorder);
    // The sink outlives this command; hold it in the state so dropping the recording detaches
    // it rather than this scope.
    *state.audio_sink.lock() = Some(sink);

    let _ = app.emit("record-started", stats);
    Ok(())
}

/// Polled by the UI while recording to drive the timer, meter and counters.
#[tauri::command]
fn recording_stats(state: State<'_, AppState>) -> Option<RecordStats> {
    let channels = state.audio.channels();
    state.recorder.lock().as_ref().map(|recorder| {
        let mut stats = recorder.stats();
        stats.channels = channels;
        stats
    })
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

    // Detach the mixer first: its clock stops with the video's, so the audio track ends where
    // the picture does instead of carrying on while the encoder is being flushed.
    *state.audio_sink.lock() = None;

    // Flushing the encoder writes the trailing index of the MP4 and can take a moment.
    let result = blocker(move || recorder.stop()).await;
    let result = result?;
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
            list_playback_devices,
            list_microphone_devices,
            mixer_state,
            set_channel_enabled,
            set_channel_volume,
            set_channel_muted,
            set_channel_device,
            start_preview,
            stop_preview,
            preview_running,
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
