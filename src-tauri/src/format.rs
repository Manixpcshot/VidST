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
    /// Target video bitrate in bits per second.
    pub video_bitrate: u32,
    /// Target audio bitrate in bits per second.
    pub audio_bitrate: u32,
    /// Capture the system ("what you hear") output.
    pub system_audio: bool,
    /// Capture the default microphone.
    pub microphone: bool,
    /// Draw the mouse cursor in the recording.
    pub cursor: bool,
    /// Absolute path of the `.mp4` to write.
    pub output_path: String,
}

impl Default for RecordSettings {
    fn default() -> Self {
        Self {
            target: CaptureTarget::Screen,
            monitor_index: 0,
            window_handle: 0,
            fps: 30,
            video_bitrate: 8_000_000,
            audio_bitrate: 192_000,
            system_audio: true,
            microphone: false,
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
    pub audio_peak: f32,
    pub video_width: u32,
    pub video_height: u32,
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
