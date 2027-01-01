//! Shared data shapes that cross the Tauri IPC boundary.

use serde::{Deserialize, Serialize};

/// What the user wants to record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CaptureTarget {
    /// The primary display (whole desktop).
    Screen,
    /// A specific display, identified by its 0-based index.
    Monitor,
    /// A specific top-level window, identified by its raw HWND.
    Window,
}

/// A mixer channel, as OBS presents them in its audio mixer.

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MixerChannel {
    /// What the desktop is playing (WASAPI loopback).
    DesktopAudio,
    /// The microphone.
    Microphone,
}

impl MixerChannel {
    /// Stable numeric key so the UI can address a channel in flat arrays.
    pub fn index(self) -> u32 {
        match self {
            MixerChannel::DesktopAudio => 0,
            MixerChannel::Microphone => 1,
        }
    }
}

/// One mixer channel as the UI draws it: fader position, mute state and live levels.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MixerChannelState {
    pub channel: MixerChannel,
    pub label: String,
    /// Linear gain applied to the channel, 0.0 ..= 2.0 (0 dB is 1.0).
    pub volume: f32,
    pub muted: bool,
    /// Current peak in dB relative to full scale, or `None` for silence.
    pub peak_db: Option<f32>,
    /// Peak so far for the hold indicator.
    pub hold_db: Option<f32>,
    /// Whether anything is being captured on this channel.
    pub active: bool,
    /// Selected endpoint name, if any.
    pub device: Option<String>,
    /// Peak of the raw input, before the fader (so the meter shows input, not output).
    pub input_peak_db: Option<f32>,
}

/// Video container / quality knobs.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordSettings {
    /// Which display or window to record.
    pub target: CaptureTarget,
    /// 0-based monitor index when `target` is `Monitor`.
    pub monitor_index: u32,
    /// Raw HWND (as `i64`) when `target` is `Window`.
    pub window_handle: i64,
    /// Target frames per second.
    pub fps: u32,
    /// Output width in pixels. 0 (or an unusable value) records the capture's own size, which is
    /// what OBS calls the base canvas: whatever the display or window is, unscaled.
    #[serde(default)]
    pub output_width: u32,
    /// Output height in pixels; 0 records the capture's own size.
    #[serde(default)]
    pub output_height: u32,
    /// Target video bitrate in bits per second.
    pub video_bitrate: u32,
    /// Target audio bitrate in bits per second.
    pub audio_bitrate: u32,
    /// Capture the system ("what you hear") output.
    pub system_audio: bool,
    /// Capture the default microphone.
    pub microphone: bool,
    /// Device id of the playback endpoint to loop back, or empty for the default.
    #[serde(default)]
    pub desktop_device_id: String,
    /// Device id of the microphone endpoint, or empty for the default.
    #[serde(default)]
    pub microphone_device_id: String,
    /// Linear gain applied to the desktop audio channel (0 dB = 1.0).
    #[serde(default = "default_volume")]
    pub desktop_volume: f32,
    /// Linear gain applied to the microphone channel (0 dB = 1.0).
    #[serde(default = "default_volume")]
    pub microphone_volume: f32,
    /// Mute the desktop audio channel.
    #[serde(default)]
    pub desktop_muted: bool,
    /// Mute the microphone channel.
    #[serde(default)]
    pub microphone_muted: bool,
    /// Draw the mouse cursor in the recording.
    pub cursor: bool,
    /// Absolute path of the `.mp4` to write.
    pub output_path: String,
}

/// 0 dB — the fader's unity position.
fn default_volume() -> f32 {
    1.0
}

impl Default for RecordSettings {
    fn default() -> Self {
        Self {
            target: CaptureTarget::Screen,
            monitor_index: 0,
            window_handle: 0,
            fps: 30,
            output_width: 0,
            output_height: 0,
            video_bitrate: 8_000_000,
            audio_bitrate: 192_000,
            system_audio: true,
            microphone: false,
            desktop_device_id: String::new(),
            microphone_device_id: String::new(),
            desktop_volume: 1.0,
            microphone_volume: 1.0,
            desktop_muted: false,
            microphone_muted: false,
            cursor: true,
            output_path: String::new(),
        }
    }
}

/// A display that can be recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_rate: u32,
    pub is_primary: bool,
}

/// A top-level window that can be recorded.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowInfo {
    pub handle: i64,
    pub title: String,
    pub process_name: String,
    pub width: i32,
    pub height: i32,
    /// Whether the window belongs to VidST itself (excluded from lists).
    pub is_self: bool,
}

/// An audio endpoint (microphone or playback device).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// Live statistics emitted while a recording is running.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct RecordStats {
    pub elapsed_ms: u64,
    pub frames: u64,
    pub dropped_frames: u64,
    pub output_bytes: u64,
    /// Combined peak of all audio channels, for the status bar meter.
    pub audio_peak: f32,
    /// Size of the video track — the output size, which is what the file has.
    pub video_width: u32,
    pub video_height: u32,
    /// Size the capture delivers, before scaling (OBS's base canvas).
    pub canvas_width: u32,
    pub canvas_height: u32,
    /// Per-channel mixer state, desktop audio first, then microphone.
    pub channels: Vec<MixerChannelState>,
}

/// The result of a finished recording.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordingResult {
    pub path: String,
    pub duration_ms: u64,
    pub frames: u64,
    pub output_bytes: u64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
}

/// Application version info shown in the UI.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub platform: String,
    pub target: String,
}
