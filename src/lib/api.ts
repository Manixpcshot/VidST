import { invoke } from "@tauri-apps/api/core";
import type {
  AppInfo,
  AudioDeviceInfo,
  CaptureTarget,
  MixerChannel,
  MixerChannelState,
  MonitorInfo,
  RecordSettings,
  RecordStats,
  RecordingResult,
  WindowInfo,
} from "./types";

/** True when running inside the Tauri WebView (not a plain browser tab). */
export const isDesktop = "__TAURI_INTERNALS__" in window;

export const api = {
  appInfo: () => invoke<AppInfo>("app_info"),
  listMonitors: () => invoke<MonitorInfo[]>("list_monitors"),
  listWindows: () => invoke<WindowInfo[]>("list_windows"),
  listAudioDevices: () => invoke<AudioDeviceInfo[]>("list_audio_devices"),
  listPlaybackDevices: () => invoke<AudioDeviceInfo[]>("list_playback_devices"),
  listMicrophoneDevices: () => invoke<AudioDeviceInfo[]>("list_microphone_devices"),

  // The always-on mixer, like OBS's audio dock.
  mixerState: () => invoke<MixerChannelState[]>("mixer_state"),
  setChannelEnabled: (channel: MixerChannel, enabled: boolean) =>
    invoke<void>("set_channel_enabled", { channel, enabled }),
  setChannelVolume: (channel: MixerChannel, volume: number) =>
    invoke<void>("set_channel_volume", { channel, volume }),
  setChannelMuted: (channel: MixerChannel, muted: boolean) =>
    invoke<void>("set_channel_muted", { channel, muted }),
  setChannelDevice: (channel: MixerChannel, deviceId: string) =>
    invoke<void>("set_channel_device", { channel, deviceId }),

  // The studio preview.
  startPreview: (
    target: CaptureTarget,
    monitorIndex: number,
    windowHandle: number,
    cursor: boolean
  ) =>
    invoke<void>("start_preview", { target, monitorIndex, windowHandle, cursor }),
  stopPreview: () => invoke<void>("stop_preview"),
  previewRunning: () => invoke<boolean>("preview_running"),
  defaultOutputDir: () => invoke<string>("default_output_dir"),
  setOutputDir: (dir: string) => invoke<string>("set_output_dir", { dir }),
  isRecording: () => invoke<boolean>("is_recording"),
  startRecording: (settings: RecordSettings) =>
    invoke<void>("start_recording", { settings }),
  recordingStats: () => invoke<RecordStats | null>("recording_stats"),
  stopRecording: () => invoke<RecordingResult>("stop_recording"),
};

export function formatDuration(ms: number): string {
  const total = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return h > 0 ? `${h}:${pad(m)}:${pad(s)}` : `${pad(m)}:${pad(s)}`;
}

export function formatBytes(bytes: number): string {
  if (bytes <= 0) return "0 B";
  const units = ["B", "KB", "MB", "GB", "TB"];
  const i = Math.min(units.length - 1, Math.floor(Math.log(bytes) / Math.log(1024)));
  const value = bytes / 1024 ** i;
  return `${value >= 100 || i === 0 ? value.toFixed(0) : value.toFixed(1)} ${units[i]}`;
}

/** Linear gain to a short dB label, the way OBS labels its faders. */
export function formatDb(gain: number): string {
  if (gain <= 0.0001) return "-inf dB";
  const db = 20 * Math.log10(gain);
  return `${db >= 0 ? "+" : ""}${db.toFixed(1)} dB`;
}

/** A dBFS meter value as a 0..1 bar width over the meter's -96..0 dB range. */
export function dbToMeter(db: number | null): number {
  if (db === null || db <= -96) return 0;
  return Math.max(0, Math.min(1, (db + 96) / 96));
}

export function formatBitrate(bps: number): string {
  if (bps >= 1_000_000) return `${(bps / 1_000_000).toFixed(0)} Mbps`;
  return `${Math.round(bps / 1000)} kbps`;
}
