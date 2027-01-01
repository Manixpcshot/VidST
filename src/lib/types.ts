export type CaptureTarget = "screen" | "monitor" | "window";

export interface RecordSettings {
  target: CaptureTarget;
  monitorIndex: number;
  windowHandle: number;
  fps: number;
  videoBitrate: number;
  audioBitrate: number;
  systemAudio: boolean;
  microphone: boolean;
  cursor: boolean;
  outputPath: string;
}

export interface MonitorInfo {
  index: number;
  name: string;
  width: number;
  height: number;
  refreshRate: number;
  isPrimary: boolean;
}

export interface WindowInfo {
  handle: number;
  title: string;
  processName: string;
  width: number;
  height: number;
  isSelf: boolean;
}

export interface AudioDeviceInfo {
  id: string;
  name: string;
  isDefault: boolean;
}

export interface RecordStats {
  elapsedMs: number;
  frames: number;
  droppedFrames: number;
  outputBytes: number;
  audioPeak: number;
  videoWidth: number;
  videoHeight: number;
}

export interface RecordingResult {
  path: string;
  durationMs: number;
  frames: number;
  outputBytes: number;
  width: number;
  height: number;
  hasAudio: boolean;
}

export interface AppInfo {
  name: string;
  version: string;
  platform: string;
  target: string;
}

export interface UpdateInfo {
  version: string;
  currentVersion: string;
  body?: string;
  date?: string;
}
