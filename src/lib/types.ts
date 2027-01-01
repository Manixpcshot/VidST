export type CaptureTarget = "screen" | "monitor" | "window";

export interface RecordSettings {
  target: CaptureTarget;
  monitorIndex: number;
  windowHandle: number;
  fps: number;
  /** Output width in pixels; 0 records the capture's own size. */
  outputWidth: number;
  /** Output height in pixels; 0 records the capture's own size. */
  outputHeight: number;
  videoBitrate: number;
  audioBitrate: number;
  systemAudio: boolean;
  microphone: boolean;
  desktopDeviceId: string;
  microphoneDeviceId: string;
  /** Linear gain, 0.0 ..= 2.0 (1.0 is 0 dB). */
  desktopVolume: number;
  microphoneVolume: number;
  desktopMuted: boolean;
  microphoneMuted: boolean;
  cursor: boolean;
  outputPath: string;
}

/** The mixer channels, matching the Rust `MixerChannel` enum. */
export type MixerChannel = "desktopaudio" | "microphone";

export interface MixerChannelState {
  channel: MixerChannel;
  label: string;
  volume: number;
  muted: boolean;
  /** Current peak in dBFS, or null for silence. */
  peakDb: number | null;
  holdDb: number | null;
  active: boolean;
  device: string | null;
  inputPeakDb: number | null;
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
  /** Size of the video track (the output size). */
  videoWidth: number;
  videoHeight: number;
  /** Size the capture delivers, before scaling. */
  canvasWidth: number;
  canvasHeight: number;
  channels: MixerChannelState[];
}

/** One frame of the studio preview, pushed by the `preview-frame` event. */
export interface PreviewFrame {
  width: number;
  height: number;
  /** Base64-encoded JPEG. */
  data: string;
  timestamp: number;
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
