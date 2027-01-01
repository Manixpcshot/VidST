import { invoke } from "@tauri-apps/api/core";
import type {
  AppInfo,
  AudioDeviceInfo,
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

export function formatBitrate(bps: number): string {
  if (bps >= 1_000_000) return `${(bps / 1_000_000).toFixed(0)} Mbps`;
  return `${Math.round(bps / 1000)} kbps`;
}
