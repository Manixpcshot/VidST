import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { clsx } from "clsx";
import {
  AppWindow,
  Check,
  ChevronDown,
  Circle,
  Download,
  Eye,
  EyeOff,
  FolderOpen,
  Gauge,
  Headphones,
  Image as ImageIcon,
  Maximize2,
  Mic,
  MicOff,
  Minimize2,
  Monitor,
  MoreVertical,
  RefreshCw,
  Settings2,
  SlidersHorizontal,
  Speaker,
  Square,
  Volume2,
  VolumeX,
  X,
} from "lucide-react";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open, save } from "@tauri-apps/plugin-dialog";
import { revealItemInDir } from "@tauri-apps/plugin-opener";

import { api, dbToMeter, formatBitrate, formatBytes, formatDb, formatDuration, isDesktop } from "./lib/api";
import type {
  AppInfo,
  AudioDeviceInfo,
  CaptureTarget,
  MixerChannel,
  MixerChannelState,
  MonitorInfo,
  PreviewFrame,
  RecordSettings,
  RecordStats,
  RecordingResult,
  WindowInfo,
} from "./lib/types";
import { checkForUpdate, installUpdate, type UpdateStatus } from "./lib/updater";

type ThemeId = "aurora" | "neon" | "midnight";

const THEMES: { id: ThemeId; label: string; hint: string; swatch: string[] }[] = [
  { id: "aurora", label: "Aurora", hint: "Deep teal with an emerald glow", swatch: ["#0f1820", "#16222e", "#22d3a7", "#ff5c7a"] },
  { id: "neon", label: "Neon", hint: "Violet with a fuchsia accent", swatch: ["#130c1f", "#1c1330", "#c084fc", "#f0436a"] },
  { id: "midnight", label: "Midnight", hint: "Quiet neutral dark", swatch: ["#161b22", "#21262d", "#58a6ff", "#f85149"] },
];

const FPS_CHOICES = [24, 30, 60, 120];
/**
 * The output resolutions offered for a given capture size, as OBS offers them: the scales of
 * the canvas, bottoming out at 1280 wide, plus "same as the capture" for the unscaled case.
 * Keeping the scale factors means a 16:10 laptop panel offers 16:10 outputs instead of a
 * 1080p that would stretch it.
 */
function resolutionChoices(base: { width: number; height: number }) {
  const choices: { label: string; width: number; height: number }[] = [
    { label: "Same as the capture", width: 0, height: 0 },
  ];
  const baseWidth = base.width > 0 ? base.width : 1920;
  const baseHeight = base.height > 0 ? base.height : 1080;
  const baseLabel = `${baseWidth} × ${baseHeight}`;

  for (const scale of [1, 0.75, 0.5, 0.25]) {
    const width = Math.round((baseWidth * scale) / 2) * 2;
    const height = Math.round((baseHeight * scale) / 2) * 2;
    if (width < 64 || height < 64) continue;
    if (width < 1280) continue;
    choices.push({
      label: `${width} × ${height}${scale === 1 ? ` (native, ${baseLabel})` : ` (${scale * 100}%)`}`,
      width,
      height,
    });
  }

  // A few stock sizes as well, so a 4K panel can still record 1080p.
  for (const [width, height] of [
    [3840, 2160],
    [2560, 1440],
    [1920, 1080],
    [1280, 720],
  ] as const) {
    if (choices.some((c) => c.width === width && c.height === height)) continue;
    choices.push({ label: `${width} × ${height}`, width, height });
  }

  return choices;
}

const QUALITY_CHOICES = [
  { label: "Low", bitrate: 3_000_000 },
  { label: "Medium", bitrate: 6_000_000 },
  { label: "High", bitrate: 12_000_000 },
  { label: "Ultra", bitrate: 25_000_000 },
];
const AUDIO_QUALITY = [
  { label: "96 kbps", value: 96_000 },
  { label: "128 kbps", value: 128_000 },
  { label: "192 kbps", value: 192_000 },
  { label: "256 kbps", value: 256_000 },
];

const initialSettings: RecordSettings = {
  target: "screen",
  monitorIndex: 0,
  windowHandle: 0,
  fps: 30,
  outputWidth: 0,
  outputHeight: 0,
  videoBitrate: 12_000_000,
  audioBitrate: 192_000,
  systemAudio: true,
  microphone: false,
  desktopDeviceId: "",
  microphoneDeviceId: "",
  desktopVolume: 1,
  microphoneVolume: 1,
  desktopMuted: false,
  microphoneMuted: false,
  cursor: true,
  outputPath: "",
};

/** The mixer channels the studio shows, in OBS's order: desktop audio, then microphone. */
const CHANNELS: { id: MixerChannel; label: string; icon: typeof Speaker }[] = [
  { id: "desktopaudio", label: "Desktop Audio", icon: Speaker },
  { id: "microphone", label: "Microphone", icon: Mic },
];

export function App() {
  const [settings, setSettings] = useState<RecordSettings>(initialSettings);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [windows, setWindows] = useState<WindowInfo[]>([]);
  const [playbackDevices, setPlaybackDevices] = useState<AudioDeviceInfo[]>([]);
  const [microphoneDevices, setMicrophoneDevices] = useState<AudioDeviceInfo[]>([]);
  const [channels, setChannels] = useState<MixerChannelState[]>([]);
  const [info, setInfo] = useState<AppInfo | null>(null);
  const [outputDir, setOutputDir] = useState("");
  const [recording, setRecording] = useState(false);
  const [stats, setStats] = useState<RecordStats | null>(null);
  const [result, setResult] = useState<RecordingResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [update, setUpdate] = useState<UpdateStatus>({ state: "idle" });
  const [updaterOpen, setUpdaterOpen] = useState(false);
  const [tab, setTab] = useState<"studio" | "settings">("studio");
  const [previewFrame, setPreviewFrame] = useState<PreviewFrame | null>(null);
  const [previewError, setPreviewError] = useState<string | null>(null);
  // False until the frame listener is actually registered, so the first session cannot start
  // and emit before anything is listening.
  const [listenersReady, setListenersReady] = useState(false);
  const [previewEnabled, setPreviewEnabled] = useState(true);
  const [previewPaused, setPreviewPaused] = useState(false);
  const [theme, setTheme] = useState<ThemeId>(() => {
    const saved = typeof localStorage !== "undefined" ? localStorage.getItem("vidst-theme") : null;
    return saved === "neon" || saved === "midnight" || saved === "aurora" ? saved : "aurora";
  });

  // The theme lives on <html>, so every token in styles.css resolves without a re-render.
  useEffect(() => {
    document.documentElement.setAttribute("data-theme", theme);
    try {
      localStorage.setItem("vidst-theme", theme);
    } catch {
      /* private mode */
    }
  }, [theme]);

  const pollRef = useRef<number | null>(null);
  const meterRef = useRef<number | null>(null);

  const patch = useCallback(
    (next: Partial<RecordSettings>) => setSettings((current) => ({ ...current, ...next })),
    []
  );

  // ---- bootstrap --------------------------------------------------------------------
  useEffect(() => {
    if (!isDesktop) return;
    let cancelled = false;

    (async () => {
      try {
        const [appInfo, monitorList, windowList, dir, playback, mics] = await Promise.all([
          api.appInfo(),
          api.listMonitors(),
          api.listWindows(),
          api.defaultOutputDir(),
          api.listPlaybackDevices(),
          api.listMicrophoneDevices(),
        ]);
        if (cancelled) return;
        setInfo(appInfo);
        setMonitors(monitorList);
        setWindows(windowList.filter((w) => !w.isSelf));
        setOutputDir(dir);
        setPlaybackDevices(playback);
        setMicrophoneDevices(mics);
        patch({ monitorIndex: monitorList.find((m) => m.isPrimary)?.index ?? 0 });
      } catch (e) {
        setError(String(e));
      }
    })();

    api
      .isRecording()
      .then((running) => {
        if (running) setRecording(true);
      })
      .catch(() => {});

    return () => {
      cancelled = true;
    };
  }, [patch]);

  // ---- the mixer runs all the time, exactly like OBS's audio dock -------------------
  useEffect(() => {
    if (!isDesktop) return;

    // Tell the mixer which channels the user wants monitored, so the meters are live before
    // recording starts.
    api.setChannelEnabled("desktopaudio", settings.systemAudio).catch(() => {});
    api.setChannelEnabled("microphone", settings.microphone).catch(() => {});
  }, [settings.systemAudio, settings.microphone]);

  useEffect(() => {
    if (!isDesktop) return;

    // Meter polling is the one thing here that runs constantly, so it only runs when it can
    // actually show something: on the studio tab, with at least one channel enabled, and while
    // recording (so the meters never stand still during a capture).
    const shouldPoll = tab === "studio" && (settings.systemAudio || settings.microphone);
    if (!shouldPoll) {
      if (meterRef.current) window.clearInterval(meterRef.current);
      meterRef.current = null;
      return;
    }

    let cancelled = false;
    const tick = async () => {
      // Skip the round trip when the window is hidden: nothing is on screen to update.
      if (document.hidden) return;
      try {
        const next = await api.mixerState();
        if (!cancelled) setChannels(next);
      } catch {
        /* ignore */
      }
    };
    tick();
    meterRef.current = window.setInterval(tick, 80);

    return () => {
      cancelled = true;
      if (meterRef.current) window.clearInterval(meterRef.current);
      meterRef.current = null;
    };
  }, [tab, settings.systemAudio, settings.microphone]);

  // ---- preview: a live thumbnail of the capture target ------------------------------
  // The listeners are awaited before the first session is started (see `listenersReady`): a
  // frame emitted while `listen` is still registering its handler is lost, which made the
  // first frames — sometimes all of them, for a still screen — never reach the canvas.
  useEffect(() => {
    if (!isDesktop) return;
    let disposed = false;
    let off: (() => void) | null = null;
    listen<PreviewFrame>("preview-frame", (event) => {
      setPreviewFrame(event.payload);
      setPreviewError(null);
    })
      .then((unlisten) => {
        if (disposed) unlisten();
        else off = unlisten;
      })
      .catch(() => {})
      .finally(() => {
        if (!disposed) setListenersReady(true);
      });
    return () => {
      disposed = true;
      if (off) off();
    };
  }, []);

  useEffect(() => {
    if (!isDesktop) return;
    let disposed = false;
    let off: (() => void) | null = null;
    listen<string>("preview-error", (event) => setPreviewError(event.payload))
      .then((unlisten) => {
        if (disposed) unlisten();
        else off = unlisten;
      })
      .catch(() => {});
    return () => {
      disposed = true;
      if (off) off();
    };
  }, []);

  useEffect(() => {
    if (!isDesktop || !listenersReady) return;
    const shouldRun =
      tab === "studio" && previewEnabled && !previewPaused && (!settings.target || settings.target !== "window" || settings.windowHandle !== 0);

    if (!shouldRun) {
      api.stopPreview().catch(() => {});
      return;
    }

    let cancelled = false;
    let timer: number | null = null;

    const start = async () => {
      try {
        await api.startPreview(
          settings.target,
          settings.monitorIndex,
          settings.windowHandle,
          settings.cursor
        );
        if (!cancelled) setPreviewError(null);
      } catch (e) {
        if (!cancelled) setPreviewError(String(e));
      }
    };
    start();

    // A preview session ends by itself when the captured window closes or the display layout
    // changes, and while the studio is open nothing else would start it again: the canvas then
    // stays on its last picture for good. Only "the session is gone" is a reason to start a new
    // one — a session that is alive but quiet is just a still screen, which produces no frames
    // at all, and restarting it for that would flicker every few seconds.
    timer = window.setInterval(async () => {
      if (cancelled) return;
      try {
        const running = await api.previewRunning();
        if (cancelled) return;
        if (!running) await start();
      } catch {
        // A failed probe is not worth reporting: the error path above reports real failures.
      }
    }, 4000);

    return () => {
      cancelled = true;
      if (timer !== null) window.clearInterval(timer);
    };
  }, [tab, previewEnabled, previewPaused, settings.target, settings.monitorIndex, settings.windowHandle, settings.cursor, listenersReady]);

  // Stop the preview when the window goes away.
  useEffect(() => {
    if (!isDesktop) return;
    return () => {
      api.stopPreview().catch(() => {});
    };
  }, []);

  // ---- stats polling ----------------------------------------------------------------
  useEffect(() => {
    if (!recording || !isDesktop) {
      if (pollRef.current) window.clearInterval(pollRef.current);
      pollRef.current = null;
      return;
    }

    pollRef.current = window.setInterval(async () => {
      try {
        const next = await api.recordingStats();
        if (next) {
          setStats(next);
        } else {
          // The backend finished on its own (an error, or the window closed).
          setRecording(false);
        }
      } catch {
        /* the recording stopped underneath us */
        setRecording(false);
      }
    }, 200);

    return () => {
      if (pollRef.current) window.clearInterval(pollRef.current);
      pollRef.current = null;
    };
  }, [recording]);

  // ---- events -----------------------------------------------------------------------
  useEffect(() => {
    if (!isDesktop) return;
    const unlisten = listen<string>("update-available", (event) => {
      setUpdate((current) =>
        current.state === "available"
          ? current
          : { state: "available", version: event.payload }
      );
    });
    return () => {
      unlisten.then((off) => off()).catch(() => {});
    };
  }, []);

  // ---- actions ----------------------------------------------------------------------
  const refreshLists = useCallback(async () => {
    try {
      const [monitorList, windowList] = await Promise.all([
        api.listMonitors(),
        api.listWindows(),
      ]);
      setMonitors(monitorList);
      setWindows(windowList.filter((w) => !w.isSelf));
    } catch (e) {
      setError(String(e));
    }
  }, []);

  const pickOutputFile = useCallback(async () => {
    if (!isDesktop) return;
    const file = await save({
      title: "Save recording as",
      defaultPath: `${outputDir || ""}/VidST-recording.mp4`.replace(/\/+/g, "/"),
      filters: [{ name: "MP4 video", extensions: ["mp4"] }],
    });
    if (file) patch({ outputPath: file });
  }, [outputDir, patch]);

  const pickOutputDir = useCallback(async () => {
    if (!isDesktop) return;
    const dir = await open({ directory: true, multiple: false });
    if (typeof dir === "string") {
      const saved = await api.setOutputDir(dir);
      setOutputDir(saved);
      patch({ outputPath: "" });
    }
  }, [patch]);

  const start = useCallback(async () => {
    if (!isDesktop) return;
    setError(null);
    setResult(null);
    setBusy(true);
    setStats(null);
    try {
      await api.startRecording(settings);
      setRecording(true);
    } catch (e) {
      setError(String(e));
      setRecording(false);
    } finally {
      setBusy(false);
    }
  }, [settings]);

  const stop = useCallback(async () => {
    if (!isDesktop) return;
    setBusy(true);
    try {
      const finished = await api.stopRecording();
      setResult(finished);
    } catch (e) {
      setError(String(e));
    } finally {
      setRecording(false);
      setStats(null);
      setBusy(false);
    }
  }, []);

  const runUpdateCheck = useCallback(async () => {
    setUpdate({ state: "checking" });
    const next = await checkForUpdate();
    setUpdate(next);
  }, []);

  const beginInstall = useCallback(async () => {
    if (update.state !== "available" || !update.update) return;
    setUpdate((current) => ({ ...current, state: "downloading", progress: 0 }));
    try {
      await installUpdate(update.update, (progress, total) =>
        setUpdate((current) => ({
          ...current,
          state: progress < 0 ? "ready" : "downloading",
          progress,
          totalBytes: total ?? current.totalBytes,
        }))
      );
    } catch (e) {
      setUpdate({ state: "error", error: String(e) });
    }
  }, [update]);

  // ---- mixer helpers ----------------------------------------------------------------
  const channelFor = useCallback(
    (id: MixerChannel) => channels.find((c) => c.channel === id) ?? null,
    [channels]
  );

  const setMixerChannel = useCallback(
    (id: MixerChannel, enabled: boolean) => {
      if (id === "desktopaudio") patch({ systemAudio: enabled });
      else patch({ microphone: enabled });
      api.setChannelEnabled(id, enabled).catch((e) => setError(String(e)));
    },
    [patch]
  );

  const setMixerVolume = useCallback(
    (id: MixerChannel, volume: number) => {
      if (id === "desktopaudio") patch({ desktopVolume: volume });
      else patch({ microphoneVolume: volume });
      api.setChannelVolume(id, volume).catch((e) => setError(String(e)));
    },
    [patch]
  );

  const setMixerMute = useCallback(
    (id: MixerChannel, muted: boolean) => {
      if (id === "desktopaudio") patch({ desktopMuted: muted });
      else patch({ microphoneMuted: muted });
      api.setChannelMuted(id, muted).catch((e) => setError(String(e)));
    },
    [patch]
  );

  const setMixerDevice = useCallback(
    (id: MixerChannel, deviceId: string) => {
      if (id === "desktopaudio") patch({ desktopDeviceId: deviceId });
      else patch({ microphoneDeviceId: deviceId });
      api.setChannelDevice(id, deviceId).catch((e) => setError(String(e)));
    },
    [patch]
  );

  const targetLabel = useMemo(() => {
    if (settings.target === "screen") return "Entire screen";
    if (settings.target === "monitor") {
      const monitor = monitors.find((m) => m.index === settings.monitorIndex);
      return monitor ? `${monitor.name} — ${monitor.width}×${monitor.height}` : "Display";
    }
    const window = windows.find((w) => w.handle === settings.windowHandle);
    return window?.title ?? "Window";
  }, [settings, monitors, windows]);

  const canRecord =
    isDesktop && !busy && (settings.target !== "window" || settings.windowHandle !== 0);

  const activeMonitor = monitors.find((m) => m.index === settings.monitorIndex);
  // What the capture itself delivers (OBS's base canvas): the display's or window's own size.
  const baseSize = stats
    ? { width: stats.canvasWidth, height: stats.canvasHeight }
    : {
        width: settings.target === "window"
          ? windows.find((w) => w.handle === settings.windowHandle)?.width ?? 0
          : activeMonitor?.width ?? 0,
        height: settings.target === "window"
          ? windows.find((w) => w.handle === settings.windowHandle)?.height ?? 0
          : activeMonitor?.height ?? 0,
      };
  // What the file is written at: the requested output size, or the base size when it follows
  // the capture. This is the number the UI shows, because it is the one the file has.
  const captureSize =
    settings.outputWidth >= 64 && settings.outputHeight >= 64
      ? { width: settings.outputWidth, height: settings.outputHeight }
      : baseSize;

  return (
    <div className="app-aurora flex h-full flex-col bg-obs-window text-obs-text">
      <TitleBar info={info} update={update} onOpenUpdater={() => setUpdaterOpen(true)} />

      <div className="app-shell flex min-h-0 flex-1">
        <Sidebar tab={tab} setTab={setTab} />

        {tab === "studio" ? (
          <Studio
            settings={settings}
            patch={patch}
            monitors={monitors}
            windows={windows}
            playbackDevices={playbackDevices}
            microphoneDevices={microphoneDevices}
            channels={channels}
            channelFor={channelFor}
            onChannelEnabled={setMixerChannel}
            onChannelVolume={setMixerVolume}
            onChannelMute={setMixerMute}
            onChannelDevice={setMixerDevice}
            onRefresh={refreshLists}
            previewFrame={previewFrame}
            previewError={previewError}
            previewEnabled={previewEnabled}
            previewPaused={previewPaused}
            onTogglePreview={() => setPreviewEnabled((v) => !v)}
            onTogglePause={() => setPreviewPaused((v) => !v)}
            recording={recording}
            stats={stats}
            targetLabel={targetLabel}
            captureSize={captureSize}
            error={error}
            result={result}
            onRevealResult={() => result && revealItemInDir(result.path)}
            busy={busy}
            canRecord={canRecord}
            onStart={start}
            onStop={stop}
            elapsedMs={stats?.elapsedMs ?? 0}
            onPickOutputFile={pickOutputFile}
          />
        ) : (
          <main className="min-w-0 flex-1 overflow-y-auto p-4">
            <SettingsTab
              info={info}
              theme={theme}
              onTheme={setTheme}
              settings={settings}
              patch={patch}
              previewEnabled={previewEnabled}
              onTogglePreview={() => setPreviewEnabled((v) => !v)}
              outputDir={outputDir}
              onPickOutputDir={pickOutputDir}
              onPickOutputFile={pickOutputFile}
              onRefresh={refreshLists}
              update={update}
              onRunUpdateCheck={runUpdateCheck}
              onInstall={beginInstall}
              onOpenUpdater={() => setUpdaterOpen(true)}
              captureSize={captureSize}
              baseSize={baseSize}
            />
          </main>
        )}
      </div>

      <StatusBar
        recording={recording}
        elapsedMs={stats?.elapsedMs ?? 0}
        frames={stats?.frames ?? 0}
        dropped={stats?.droppedFrames ?? 0}
        outputBytes={stats?.outputBytes ?? 0}
        captureSize={captureSize}
        fps={settings.fps}
        targetLabel={targetLabel}
      />

      {updaterOpen ? (
        <UpdaterDialog
          update={update}
          onClose={() => setUpdaterOpen(false)}
          onCheck={runUpdateCheck}
          onInstall={beginInstall}
        />
      ) : null}
    </div>
  );
}

// ---------------------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------------------

function TitleBar({
  info,
  update,
  onOpenUpdater,
}: {
  info: AppInfo | null;
  update: UpdateStatus;
  onOpenUpdater: () => void;
}) {
  return (
    <header
      data-tauri-drag-region
      className="flex h-9 shrink-0 items-center justify-between border-b border-black/50 bg-obs-base px-2"
    >
      <div className="flex items-center gap-2" data-tauri-drag-region>
        <div className="flex h-5 w-5 items-center justify-center rounded bg-accent/20 ring-1 ring-accent/50">
          <Circle className="h-2.5 w-2.5 fill-accent text-accent" />
        </div>
        <span className="text-[13px] font-semibold tracking-tight">VidST Studio</span>
        {info ? <span className="chip">v{info.version}</span> : <span className="chip">web preview</span>}
      </div>

      <div className="flex items-center gap-1">
        <button
          className={clsx("btn-icon relative", update.state === "available" && "text-accent")}
          onClick={onOpenUpdater}
          title="Updates"
        >
          <Download className="h-4 w-4" />
          {update.state === "available" ? (
            <span className="absolute right-1 top-1 h-1.5 w-1.5 rounded-full bg-accent" />
          ) : null}
        </button>
        <WindowButtons />
      </div>
    </header>
  );
}

function WindowButtons() {
  const win = useMemo(() => (isDesktop ? getCurrentWindow() : null), []);
  if (!win) return null;
  return (
    <div className="flex items-center gap-0.5 pl-1">
      <button className="btn-icon" onClick={() => win.minimize()} title="Minimize">
        <span className="block h-[1px] w-3 bg-current" />
      </button>
      <button className="btn-icon" onClick={() => win.toggleMaximize()} title="Maximize">
        <Square className="h-3 w-3" />
      </button>
      <button
        className="btn-icon hover:bg-accent hover:text-white"
        onClick={() => win.close()}
        title="Close"
      >
        <X className="h-3.5 w-3.5" />
      </button>
    </div>
  );
}

function Sidebar({
  tab,
  setTab,
}: {
  tab: "studio" | "settings";
  setTab: (tab: "studio" | "settings") => void;
}) {
  const items = [
    { id: "studio" as const, label: "Studio", icon: SlidersHorizontal },
    { id: "settings" as const, label: "Settings", icon: Settings2 },
  ];
  return (
    <nav className="flex w-14 shrink-0 flex-col items-center gap-1 border-r border-black/50 bg-obs-base py-2">
      {items.map(({ id, label, icon: Icon }) => (
        <button
          key={id}
          onClick={() => setTab(id)}
          className={clsx(
            "flex w-12 flex-col items-center gap-0.5 rounded-md py-1.5 text-[10px] font-medium transition-colors",
            tab === id
              ? "bg-obs-surface text-obs-text"
              : "text-obs-dim hover:bg-obs-surface/60 hover:text-obs-text"
          )}
        >
          <Icon className={clsx("h-4 w-4", tab === id && "text-obs-blue")} />
          {label}
        </button>
      ))}
    </nav>
  );
}

// ---------------------------------------------------------------------------------------
// Studio: preview in the middle, sources on the left, mixer and controls on the right
// ---------------------------------------------------------------------------------------

function Studio(props: {
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
  monitors: MonitorInfo[];
  windows: WindowInfo[];
  playbackDevices: AudioDeviceInfo[];
  microphoneDevices: AudioDeviceInfo[];
  channels: MixerChannelState[];
  channelFor: (id: MixerChannel) => MixerChannelState | null;
  onChannelEnabled: (id: MixerChannel, enabled: boolean) => void;
  onChannelVolume: (id: MixerChannel, volume: number) => void;
  onChannelMute: (id: MixerChannel, muted: boolean) => void;
  onChannelDevice: (id: MixerChannel, deviceId: string) => void;
  onRefresh: () => void;
  previewFrame: PreviewFrame | null;
  previewError: string | null;
  previewEnabled: boolean;
  previewPaused: boolean;
  onTogglePreview: () => void;
  onTogglePause: () => void;
  recording: boolean;
  stats: RecordStats | null;
  targetLabel: string;
  captureSize: { width: number; height: number };
  error: string | null;
  result: RecordingResult | null;
  onRevealResult: () => void;
  busy: boolean;
  canRecord: boolean;
  onStart: () => void;
  onStop: () => void;
  elapsedMs: number;
  onPickOutputFile: () => void;
}) {
  const {
    settings,
    patch,
    monitors,
    windows,
    previewFrame,
    previewError,
    previewEnabled,
    previewPaused,
    onTogglePreview,
    onTogglePause,
    recording,
    stats,
    targetLabel,
    captureSize,
    error,
    result,
    onRevealResult,
    busy,
    canRecord,
    onStart,
    onStop,
    elapsedMs,
  } = props;

  return (
    <main className="grid min-h-0 flex-1 grid-cols-[240px_minmax(0,1fr)_300px] grid-rows-[minmax(0,1fr)] gap-1.5 p-1.5">
      {/* ---- left: sources -------------------------------------------------------- */}
      <div className="flex min-h-0 flex-col gap-1.5">
        <SourceDock
          settings={settings}
          patch={patch}
          monitors={monitors}
          windows={windows}
          onRefresh={props.onRefresh}
          captureSize={captureSize}
          targetLabel={targetLabel}
        />

      </div>

      {/* ---- centre: the canvas --------------------------------------------------- */}
      <div className="flex min-h-0 min-w-0 flex-col gap-1.5">
        <PreviewDock
          frame={previewFrame}
          error={previewError}
          enabled={previewEnabled}
          paused={previewPaused}
          onTogglePreview={onTogglePreview}
          onTogglePause={onTogglePause}
          recording={recording}
          targetLabel={targetLabel}
          captureSize={captureSize}
          fps={settings.fps}
          bitrate={settings.videoBitrate}
          elapsedMs={elapsedMs}
          stats={stats}
          outputAspect={
            settings.outputWidth >= 64 && settings.outputHeight >= 64
              ? settings.outputWidth / settings.outputHeight
              : undefined
          }
        />

        {error ? <ErrorBanner message={error} /> : null}
        {result ? <ResultPanel result={result} onReveal={onRevealResult} /> : null}

        <ControlBar
          recording={recording}
          busy={busy}
          canRecord={canRecord}
          elapsedMs={elapsedMs}
          onStart={onStart}
          onStop={onStop}
          targetLabel={targetLabel}
          stats={stats}
        />
      </div>

      {/* ---- right: mixer --------------------------------------------------------- */}
      <div className="flex min-h-0 flex-col gap-1.5">
        <MixerDock {...props} />
        <ControlsDock
          settings={settings}
          patch={patch}
          recording={recording}
          busy={busy}
          canRecord={canRecord}
          onStart={onStart}
          onStop={onStop}
          elapsedMs={elapsedMs}
          onPickOutputFile={props.onPickOutputFile}
        />
      </div>
    </main>
  );
}

function SourceDock({
  settings,
  patch,
  monitors,
  windows,
  onRefresh,
  captureSize,
  targetLabel,
}: {
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
  monitors: MonitorInfo[];
  windows: WindowInfo[];
  onRefresh: () => void;
  captureSize: { width: number; height: number };
  targetLabel: string;
}) {
  const targets: { id: CaptureTarget; label: string; icon: typeof Monitor }[] = [
    { id: "screen", label: "Screen", icon: Monitor },
    { id: "monitor", label: "Display", icon: Monitor },
    { id: "window", label: "Window", icon: AppWindow },
  ];

  return (
    <section className="dock min-h-0 flex-1">
      <div className="dock-header">
        <span>Sources</span>
        <button className="btn-icon h-6 w-6" onClick={onRefresh} title="Refresh sources">
          <RefreshCw className="h-3 w-3" />
        </button>
      </div>
      <div className="dock-body flex flex-col gap-2">
        <div className="grid grid-cols-3 gap-1">
          {targets.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              onClick={() => patch({ target: id })}
              className={clsx(
                "flex flex-col items-center gap-1 rounded-md border px-1 py-2 text-[10px] font-medium transition-colors",
                settings.target === id
                  ? "border-obs-blue bg-obs-blue/20 text-obs-text"
                  : "border-transparent bg-obs-surface text-obs-dim hover:bg-obs-raised hover:text-obs-text"
              )}
            >
              <Icon className="h-3.5 w-3.5" />
              {label}
            </button>
          ))}
        </div>

        {settings.target === "monitor" ? (
          <label className="flex flex-col gap-1">
            <span className="label">Display</span>
            <select
              className="select"
              value={settings.monitorIndex}
              onChange={(e) => patch({ monitorIndex: Number(e.target.value) })}
            >
              {monitors.map((m) => (
                <option key={m.index} value={m.index}>
                  {m.name} — {m.width}×{m.height}
                  {m.isPrimary ? " (primary)" : ""}
                </option>
              ))}
            </select>
          </label>
        ) : null}

        {settings.target === "window" ? (
          <label className="flex flex-col gap-1">
            <span className="label">Window</span>
            <select
              className="select"
              value={settings.windowHandle}
              onChange={(e) => patch({ windowHandle: Number(e.target.value) })}
            >
              <option value={0}>Choose a window…</option>
              {windows.map((w) => (
                <option key={w.handle} value={w.handle}>
                  {w.title} — {w.processName}
                </option>
              ))}
            </select>
          </label>
        ) : null}

        {/* The source list, as OBS shows it: one row for the capture, with what it is. */}
        <div className="mt-1 flex flex-col gap-1">
          <span className="label">Capture</span>
          <div className="flex items-center gap-2 rounded-md border border-transparent bg-obs-surface px-2 py-1.5">
            <Eye className="h-3.5 w-3.5 shrink-0 text-obs-dim" />
            <span className="min-w-0 flex-1 truncate text-[12px]">{targetLabel}</span>
            <span className="shrink-0 font-mono text-[10px] text-obs-dim">
              {captureSize.width}×{captureSize.height}
            </span>
          </div>
        </div>

        <label className="mt-auto flex cursor-pointer items-center gap-2 rounded-md bg-obs-surface px-2 py-1.5 text-[12px]">
          <input
            type="checkbox"
            className="h-3.5 w-3.5 accent-obs-blue"
            checked={settings.cursor}
            onChange={(e) => patch({ cursor: e.target.checked })}
          />
          Show mouse cursor
        </label>
      </div>
    </section>
  );
}

function PreviewDock({
  frame,
  error,
  enabled,
  paused,
  onTogglePreview,
  onTogglePause,
  recording,
  targetLabel,
  captureSize,
  fps,
  bitrate,
  elapsedMs,
  stats,
  outputAspect,
}: {
  frame: PreviewFrame | null;
  error: string | null;
  enabled: boolean;
  paused: boolean;
  onTogglePreview: () => void;
  onTogglePause: () => void;
  recording: boolean;
  targetLabel: string;
  captureSize: { width: number; height: number };
  fps: number;
  bitrate: number;
  elapsedMs: number;
  stats: RecordStats | null;
  /** Output aspect (width / height) when the file is scaled away from the capture. */
  outputAspect?: number;
}) {
  return (
    <section className="dock min-h-0 flex-1">
      <div className={clsx("dock-header", recording && "sheen")}>
        <span>Preview</span>
        <div className="flex items-center gap-1">
          {recording ? (
            <span className="flex items-center gap-1.5 rounded bg-accent/20 px-1.5 py-0.5 text-[10px] font-semibold text-accent-soft">
              <span className="glow-ring h-1.5 w-1.5 animate-rec-pulse rounded-full bg-accent" />
              REC {formatDuration(elapsedMs)}
            </span>
          ) : null}
          <button
            className="btn-icon h-6 w-6"
            onClick={onTogglePause}
            title={paused ? "Resume preview" : "Pause preview"}
          >
            {paused ? <Maximize2 className="h-3 w-3" /> : <Minimize2 className="h-3 w-3" />}
          </button>
          <button
            className={clsx("btn-icon h-6 w-6", !enabled && "text-obs-dim")}
            onClick={onTogglePreview}
            title={enabled ? "Hide preview" : "Show preview"}
          >
            {enabled ? <Eye className="h-3 w-3" /> : <EyeOff className="h-3 w-3" />}
          </button>
        </div>
      </div>

      <div className="canvas-stage relative flex min-h-0 flex-1 items-center justify-center overflow-hidden">
        <div className="canvas-grid pointer-events-none absolute inset-0" />

        {enabled && frame ? (
          <PreviewCanvas frame={frame} aspect={outputAspect} />
        ) : (
          <div className="relative z-10 flex flex-col items-center gap-2 text-center">
            <ImageIcon className="h-8 w-8 text-obs-muted" />
            <div className="text-[13px] font-medium text-obs-text">{targetLabel}</div>
            <div className="text-[11px] text-obs-dim">
              {captureSize.width}×{captureSize.height} · {fps} fps · {formatBitrate(bitrate)}
            </div>
            {error ? (
              <div className="max-w-sm rounded-md border border-obs-red/40 bg-obs-red/10 px-2 py-1.5 text-[11px] text-obs-red">
                {error}
              </div>
            ) : (
              <div className="text-[11px] text-obs-muted">
                {enabled
                  ? paused
                    ? "Preview paused"
                    : "Waiting for the capture…"
                  : "Preview hidden"}
              </div>
            )}
          </div>
        )}

        {/* The canvas outline, like OBS's red transform box around the capture. */}
        {enabled && frame ? (
          <div className="pointer-events-none absolute bottom-2 left-2 z-10 flex items-center gap-2 rounded bg-black/60 px-2 py-1 font-mono text-[10px] text-obs-text">
            <span>{frame.width}</span>
            <span className="text-obs-dim">×</span>
            <span>{frame.height}</span>
            <span className="text-obs-dim">preview</span>
          </div>
        ) : null}

        {recording && stats ? (
          <div className="pointer-events-none absolute right-2 top-2 z-10 flex items-center gap-3 rounded bg-black/60 px-2 py-1 font-mono text-[10px] text-obs-text">
            <span>{stats.frames} frames</span>
            <span>{formatBytes(stats.outputBytes)}</span>
            {stats.droppedFrames > 0 ? (
              <span className="text-obs-yellow">{stats.droppedFrames} dropped</span>
            ) : null}
          </div>
        ) : null}
      </div>
    </section>
  );
}

/**
 * Draws the preview frame without touching React's render path.
 *
 * A new frame arrives several times a second. Feeding it through a data URL on an `<img>`
 * meant building a multi-megabyte string and reconciling the tree on every frame, which is
 * exactly the stutter it should not cause; painting into a single canvas keeps the DOM still.
 */
function PreviewCanvas({
  frame,
  aspect,
}: {
  frame: PreviewFrame;
  /** Output aspect (width / height), so the canvas shows the frame the file will have. */
  aspect?: number;
}) {
  const canvasRef = useRef<HTMLCanvasElement | null>(null);
  const latest = useRef<PreviewFrame | null>(null);
  const painting = useRef(false);
  const painted = useRef<number>(-1);

  useEffect(() => {
    latest.current = frame;

    // Paint whatever is newest, then loop again in case another frame landed while decoding.
    // The previous version returned early when a paint was in flight, so any frame that arrived
    // during a decode was lost and the canvas could stay stuck on an older image.
    const paint = async () => {
      if (painting.current) return;
      painting.current = true;
      try {
        while (latest.current) {
          const next = latest.current;
          latest.current = null;
          if (next.timestamp === painted.current) continue;

          const image = new Image();
          image.src = `data:image/jpeg;base64,${next.data}`;
          try {
            await image.decode();
          } catch {
            // A truncated or malformed frame: skip it, the next one will paint.
            continue;
          }

          const canvas = canvasRef.current;
          if (!canvas) continue;

          // The canvas is the output frame: the same aspect the encoder writes, with the
          // captured picture scaled to fill it — exactly what `scale_into` does on the Rust
          // side, so the preview matches the file rather than the raw capture.
          const shotWidth = aspect && aspect > 0 ? 1280 : next.width;
          const shotHeight =
            aspect && aspect > 0 ? Math.round(1280 / aspect) : next.height;
          if (canvas.width !== shotWidth || canvas.height !== shotHeight) {
            canvas.width = shotWidth;
            canvas.height = shotHeight;
          }
          const ctx = canvas.getContext("2d", { alpha: false });
          if (!ctx) continue;
          ctx.imageSmoothingEnabled = true;
          ctx.imageSmoothingQuality = "high";
          ctx.fillStyle = "#000";
          ctx.fillRect(0, 0, shotWidth, shotHeight);
          ctx.drawImage(image, 0, 0, shotWidth, shotHeight);
          painted.current = next.timestamp;
        }
      } finally {
        painting.current = false;
      }
    };

    paint();
  }, [frame, aspect]);

  return (
    <canvas
      ref={canvasRef}
      className="canvas-selection relative z-10 max-h-full max-w-full object-contain"
    />
  );
}

function ControlBar({
  recording,
  busy,
  canRecord,
  elapsedMs,
  onStart,
  onStop,
  targetLabel,
  stats,
}: {
  recording: boolean;
  busy: boolean;
  canRecord: boolean;
  elapsedMs: number;
  onStart: () => void;
  onStop: () => void;
  targetLabel: string;
  stats: RecordStats | null;
}) {
  return (
    <section className="flex shrink-0 items-center gap-3 rounded-md border border-black/40 bg-obs-base px-3 py-2">
      <div className="flex min-w-0 flex-1 items-center gap-2 text-[11px] text-obs-dim">
        <span
          className={clsx(
            "h-2 w-2 shrink-0 rounded-full",
            recording ? "animate-rec-pulse bg-accent" : "bg-obs-muted"
          )}
        />
        <span className="truncate">
          {recording ? `Recording • ${formatDuration(elapsedMs)}` : "Ready"}
        </span>
        {!recording ? <span className="truncate text-obs-muted">· {targetLabel}</span> : null}
        {recording && stats ? (
          <span className="shrink-0 font-mono text-obs-muted">
            {stats.canvasWidth}×{stats.canvasHeight}
            {stats.canvasWidth !== stats.videoWidth || stats.canvasHeight !== stats.videoHeight
              ? ` → ${stats.videoWidth}×${stats.videoHeight}`
              : ""}
          </span>
        ) : null}
      </div>

      {recording ? (
        <button className="btn btn-primary glow-primary min-w-[140px]" onClick={onStop} disabled={busy}>
          <Square className="h-3.5 w-3.5" />
          {busy ? "Finishing…" : "Stop recording"}
        </button>
      ) : (
        <button
          className="btn btn-primary glow-primary min-w-[140px]"
          onClick={onStart}
          disabled={!canRecord || busy}
        >
          <Circle className="h-3.5 w-3.5 fill-current" />
          {busy ? "Starting…" : "Start recording"}
        </button>
      )}
    </section>
  );
}

// ---------------------------------------------------------------------------------------
// Mixer: OBS's audio dock, with a live meter per channel
// ---------------------------------------------------------------------------------------

function MixerDock(props: {
  settings: RecordSettings;
  channels: MixerChannelState[];
  channelFor: (id: MixerChannel) => MixerChannelState | null;
  playbackDevices: AudioDeviceInfo[];
  microphoneDevices: AudioDeviceInfo[];
  onChannelEnabled: (id: MixerChannel, enabled: boolean) => void;
  onChannelVolume: (id: MixerChannel, volume: number) => void;
  onChannelMute: (id: MixerChannel, muted: boolean) => void;
  onChannelDevice: (id: MixerChannel, deviceId: string) => void;
}) {
  const { settings, playbackDevices, microphoneDevices } = props;

  return (
    <section className="dock min-h-0 flex-1">
      <div className="dock-header">
        <span>Audio Mixer</span>
        <Gauge className="h-3 w-3" />
      </div>
      <div className="dock-body flex flex-col gap-2">
        {CHANNELS.map(({ id, label, icon: Icon }) => {
          const live = props.channelFor(id);
          const enabled = id === "desktopaudio" ? settings.systemAudio : settings.microphone;
          const volume = id === "desktopaudio" ? settings.desktopVolume : settings.microphoneVolume;
          const muted = id === "desktopaudio" ? settings.desktopMuted : settings.microphoneMuted;
          const deviceId =
            id === "desktopaudio" ? settings.desktopDeviceId : settings.microphoneDeviceId;
          const devices = id === "desktopaudio" ? playbackDevices : microphoneDevices;

          return (
            <MixerChannel
              key={id}
              id={id}
              label={label}
              icon={Icon}
              live={live}
              enabled={enabled}
              volume={volume}
              muted={muted}
              deviceId={deviceId}
              devices={devices}
              onEnabled={(value) => props.onChannelEnabled(id, value)}
              onVolume={(value) => props.onChannelVolume(id, value)}
              onMute={(value) => props.onChannelMute(id, value)}
              onDevice={(value) => props.onChannelDevice(id, value)}
            />
          );
        })}
      </div>
    </section>
  );
}

function MixerChannel({
  label,
  icon: Icon,
  live,
  enabled,
  volume,
  muted,
  deviceId,
  devices,
  onEnabled,
  onVolume,
  onMute,
  onDevice,
}: {
  id: MixerChannel;
  label: string;
  icon: typeof Speaker;
  live: MixerChannelState | null;
  enabled: boolean;
  volume: number;
  muted: boolean;
  deviceId: string;
  devices: AudioDeviceInfo[];
  onEnabled: (value: boolean) => void;
  onVolume: (value: number) => void;
  onMute: (value: boolean) => void;
  onDevice: (value: string) => void;
}) {
  const peak = dbToMeter(live?.peakDb ?? null);
  const hold = dbToMeter(live?.holdDb ?? null);
  const clipping = (live?.peakDb ?? -96) >= -0.5;

  return (
    <div className="flex flex-col gap-1.5 rounded-md border border-black/30 bg-obs-surface p-2">
      {/* channel header: name, on/off switch, mute */}
      <div className="flex items-center gap-1.5">
        <Icon className={clsx("h-3.5 w-3.5 shrink-0", enabled ? "text-obs-text" : "text-obs-muted")} />
        <span
          className={clsx(
            "min-w-0 flex-1 truncate text-[12px] font-medium",
            enabled ? "text-obs-text" : "text-obs-muted"
          )}
        >
          {label}
        </span>
        <button
          onClick={() => onMute(!muted)}
          disabled={!enabled}
          title={muted ? "Unmute" : "Mute"}
          className={clsx(
            "rounded p-1 transition-colors disabled:opacity-30",
            muted ? "bg-obs-red/20 text-obs-red" : "text-obs-dim hover:bg-obs-raised hover:text-obs-text"
          )}
        >
          {muted ? <VolumeX className="h-3.5 w-3.5" /> : <Volume2 className="h-3.5 w-3.5" />}
        </button>
        <button
          role="switch"
          aria-checked={enabled}
          onClick={() => onEnabled(!enabled)}
          title={enabled ? "Turn this channel off" : "Turn this channel on"}
          className={clsx(
            "relative h-4 w-7 shrink-0 rounded-full transition-colors",
            enabled ? "bg-obs-blue" : "bg-obs-raised"
          )}
        >
          <span
            className={clsx(
              "absolute top-0.5 h-3 w-3 rounded-full bg-white transition-all",
              enabled ? "left-[14px]" : "left-0.5"
            )}
          />
        </button>
      </div>

      {/* the meter: a full-width bar under the name, as in OBS's horizontal layout */}
      <div className="relative h-2.5 overflow-hidden rounded-sm bg-obs-window">
        <div
          className={clsx(
            "meter-gradient h-full transition-[width] duration-[66ms] ease-linear",
            peak > 0.05 && enabled && !muted && "meter-live"
          )}
          style={{ width: `${peak * 100}%`, opacity: enabled && !muted ? 1 : 0.25 }}
        />
        {hold > 0 ? (
          <div
            className="absolute top-0 h-full w-[2px] bg-white/80"
            style={{ left: `calc(${hold * 100}% - 2px)` }}
          />
        ) : null}
        {clipping ? <div className="absolute inset-0 bg-obs-red/30" /> : null}
        {/* -18 dB and -6 dB marks, matching the OBS meter */}
        <div className="pointer-events-none absolute inset-0">
          <div className="absolute left-[81%] top-0 h-full w-px bg-black/40" />
          <div className="absolute left-[93.75%] top-0 h-full w-px bg-black/40" />
        </div>
      </div>

      {/* fader and dB readout */}
      <div className="flex items-center gap-2">
        <Headphones className="h-3 w-3 shrink-0 text-obs-muted" />
        <input
          type="range"
          min={0}
          max={2}
          step={0.01}
          value={volume}
          disabled={!enabled}
          onChange={(e) => onVolume(Number(e.target.value))}
          className="h-1.5 flex-1 cursor-pointer appearance-none rounded-full bg-obs-raised accent-obs-blue disabled:cursor-not-allowed disabled:opacity-30"
          title="Volume"
        />
        <span className="w-[62px] shrink-0 text-right font-mono text-[10px] text-obs-dim">
          {muted ? "-inf dB" : formatDb(volume)}
        </span>
      </div>

      {/* device picker */}
      <select
        className="select py-1 text-[11px]"
        value={deviceId}
        disabled={!enabled}
        onChange={(e) => onDevice(e.target.value)}
      >
        <option value="">Default device</option>
        {devices.map((d) => (
          <option key={d.id} value={d.id}>
            {d.name}
            {d.isDefault ? " (default)" : ""}
          </option>
        ))}
      </select>

      {/* what is actually open right now */}
      <div className="flex items-center gap-1 text-[10px] text-obs-muted">
        <span
          className={clsx(
            "h-1.5 w-1.5 rounded-full",
            live?.active ? "bg-obs-green" : enabled ? "bg-obs-yellow" : "bg-obs-muted"
          )}
        />
        <span className="truncate">
          {!enabled
            ? "Off"
            : live?.active
              ? live.device ?? "Capturing"
              : "Waiting for the device…"}
        </span>
      </div>
    </div>
  );
}

function ControlsDock({
  settings,
  patch,
  recording,
  busy,
  canRecord,
  onStart,
  onStop,
  elapsedMs,
  onPickOutputFile,
}: {
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
  recording: boolean;
  busy: boolean;
  canRecord: boolean;
  onStart: () => void;
  onStop: () => void;
  elapsedMs: number;
  onPickOutputFile: () => void;
}) {
  return (
    <section className="dock shrink-0">
      <div className="dock-header">
        <span>Controls</span>
      </div>
      <div className="dock-body flex flex-col gap-2">
        <label className="flex flex-col gap-1">
          <span className="label">Output file</span>
          <div className="flex gap-1">
            <input
              className="input flex-1 py-1 text-[11px]"
              value={settings.outputPath}
              placeholder="Automatic"
              onChange={(e) => patch({ outputPath: e.target.value })}
            />
            <button className="btn px-2 py-1" onClick={onPickOutputFile} title="Choose file">
              <FolderOpen className="h-3.5 w-3.5" />
            </button>
          </div>
        </label>

        {recording ? (
          <button className="btn btn-primary glow-primary w-full" onClick={onStop} disabled={busy}>
            <Square className="h-3.5 w-3.5" />
            {busy ? "Finishing…" : `Stop • ${formatDuration(elapsedMs)}`}
          </button>
        ) : (
          <button
            className="btn btn-primary glow-primary w-full"
            onClick={onStart}
            disabled={!canRecord || busy}
          >
            <Circle className="h-3.5 w-3.5 fill-current" />
            {busy ? "Starting…" : "Start recording"}
          </button>
        )}
      </div>
    </section>
  );
}

// ---------------------------------------------------------------------------------------
// Status bar
// ---------------------------------------------------------------------------------------

function StatusBar({
  recording,
  elapsedMs,
  frames,
  dropped,
  outputBytes,
  captureSize,
  fps,
  targetLabel,
}: {
  recording: boolean;
  elapsedMs: number;
  frames: number;
  dropped: number;
  outputBytes: number;
  captureSize: { width: number; height: number };
  fps: number;
  targetLabel: string;
}) {
  return (
    <footer className="flex h-7 shrink-0 items-center gap-3 border-t border-black/50 bg-obs-base px-2.5 font-mono text-[11px] text-obs-dim">
      <span
        className={clsx(
          "flex items-center gap-1.5",
          recording ? "text-accent-soft" : "text-obs-dim"
        )}
      >
        <span
          className={clsx(
            "h-1.5 w-1.5 rounded-full",
            recording ? "animate-rec-pulse bg-accent" : "bg-obs-muted"
          )}
        />
        {recording ? "REC" : "LIVE"}
      </span>
      <span className="text-obs-muted">|</span>
      <span>{recording ? formatDuration(elapsedMs) : "--:--"}</span>
      <span className="text-obs-muted">|</span>
      <span>
        {captureSize.width}×{captureSize.height} @ {fps}
      </span>
      <span className="text-obs-muted">|</span>
      <span className="truncate">{targetLabel}</span>

      <span className="ml-auto flex items-center gap-3">
        {recording ? (
          <>
            <span>{frames} frames</span>
            <span>{formatBytes(outputBytes)}</span>
            {dropped > 0 ? <span className="text-obs-yellow">{dropped} dropped</span> : null}
          </>
        ) : null}
        <span className="flex items-center gap-1">
          <Gauge className="h-3 w-3" />
          H.264 · AAC
        </span>
      </span>
    </footer>
  );
}

// ---------------------------------------------------------------------------------------
// Settings tab
// ---------------------------------------------------------------------------------------

function SettingsTab({
  info,
  theme,
  onTheme,
  settings,
  patch,
  previewEnabled,
  onTogglePreview,
  outputDir,
  onPickOutputDir,
  onPickOutputFile,
  onRefresh,
  update,
  onRunUpdateCheck,
  onInstall,
  onOpenUpdater,
  captureSize,
  baseSize,
}: {
  info: AppInfo | null;
  theme: ThemeId;
  onTheme: (theme: ThemeId) => void;
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
  previewEnabled: boolean;
  onTogglePreview: () => void;
  outputDir: string;
  onPickOutputDir: () => void;
  onPickOutputFile: () => void;
  onRefresh: () => void;
  update: UpdateStatus;
  onRunUpdateCheck: () => void;
  onInstall: () => void;
  onOpenUpdater: () => void;
  /** Size the capture delivers, shown next to the output resolution. */
  captureSize: { width: number; height: number };
  /** The capture's own size, which the output resolution scales from. */
  baseSize: { width: number; height: number };
}) {
  return (
    <div className="mx-auto flex max-w-2xl flex-col gap-2">
      <section className="dock enter">
        <div className="dock-header">
          <span>Appearance</span>
        </div>
        <div className="dock-body grid grid-cols-3 gap-2">
          {THEMES.map((t) => (
            <button
              key={t.id}
              onClick={() => onTheme(t.id)}
              className={clsx(
                "group flex flex-col gap-2 rounded-md border p-2 text-left transition-all duration-200",
                theme === t.id
                  ? "border-obs-blue bg-obs-blue/10 shadow-[0_0_0_1px_rgba(var(--obs-glow),0.35),0_10px_28px_-16px_rgba(var(--obs-glow),0.7)]"
                  : "border-transparent bg-obs-surface hover:-translate-y-0.5 hover:bg-obs-raised"
              )}
            >
              <span className="flex h-8 overflow-hidden rounded">
                {t.swatch.map((c) => (
                  <span key={c} className="flex-1" style={{ background: c }} />
                ))}
              </span>
              <span>
                <span className="block text-[12px] font-medium text-obs-text">{t.label}</span>
                <span className="block text-[10px] leading-tight text-obs-dim">{t.hint}</span>
              </span>
            </button>
          ))}
        </div>
      </section>

      <section className="dock enter">
        <div className="dock-header">
          <span>Video</span>
        </div>
        <div className="dock-body flex flex-col gap-2">
          <label className="flex flex-col gap-1">
            <span className="label">Output resolution</span>
            <select
              className="select"
              value={`${settings.outputWidth}x${settings.outputHeight}`}
              onChange={(e) => {
                const [width, height] = e.target.value.split("x").map(Number);
                patch({ outputWidth: width, outputHeight: height });
              }}
            >
              {resolutionChoices(baseSize).map((r) => (
                <option key={`${r.width}x${r.height}`} value={`${r.width}x${r.height}`}>
                  {r.label}
                </option>
              ))}
            </select>
            <span className="text-[11px] leading-tight text-obs-dim">
              {settings.outputWidth >= 64 && settings.outputHeight >= 64
                ? `The file is written at ${settings.outputWidth} × ${settings.outputHeight}, scaled from the capture's ${baseSize.width} × ${baseSize.height}.`
                : "The file is written at the capture's own size, unscaled."}
            </span>
          </label>
          <div className="grid grid-cols-2 gap-2">
            <label className="flex flex-col gap-1">
              <span className="label">Frame rate</span>
              <select
                className="select"
                value={settings.fps}
                onChange={(e) => patch({ fps: Number(e.target.value) })}
              >
                {FPS_CHOICES.map((fps) => (
                  <option key={fps} value={fps}>
                    {fps} fps
                  </option>
                ))}
              </select>
            </label>
            <label className="flex flex-col gap-1">
              <span className="label">Quality</span>
              <select
                className="select"
                value={settings.videoBitrate}
                onChange={(e) => patch({ videoBitrate: Number(e.target.value) })}
              >
                {QUALITY_CHOICES.map((q) => (
                  <option key={q.bitrate} value={q.bitrate}>
                    {q.label} — {formatBitrate(q.bitrate)}
                  </option>
                ))}
              </select>
            </label>
          </div>
          <label className="flex flex-col gap-1">
            <span className="label">Audio bitrate</span>
            <select
              className="select"
              value={settings.audioBitrate}
              onChange={(e) => patch({ audioBitrate: Number(e.target.value) })}
              disabled={!settings.systemAudio && !settings.microphone}
            >
              {AUDIO_QUALITY.map((a) => (
                <option key={a.value} value={a.value}>
                  {a.label}
                </option>
              ))}
            </select>
          </label>
          <label className="flex cursor-pointer items-center gap-2 text-[12px] text-obs-text">
            <input
              type="checkbox"
              className="h-3.5 w-3.5 accent-obs-blue"
              checked={settings.cursor}
              onChange={(e) => patch({ cursor: e.target.checked })}
            />
            Show the mouse cursor in the recording
          </label>
        </div>
      </section>

      <section className="dock">
        <div className="dock-header">
          <span>Performance</span>
        </div>
        <div className="dock-body flex flex-col gap-2">
          <button
            onClick={onTogglePreview}
            className="flex items-center justify-between rounded-md border border-black/30 bg-obs-surface px-2.5 py-2 text-left transition-colors hover:bg-obs-raised"
          >
            <span className="flex flex-col">
              <span className="text-[12px] text-obs-text">Live preview</span>
              <span className="text-[11px] text-obs-dim">
                A second capture session at 5 fps. Turn it off if recording feels heavy.
              </span>
            </span>
            <span
              className={clsx(
                "relative h-4 w-8 shrink-0 rounded-full transition-colors",
                previewEnabled ? "bg-obs-blue" : "bg-obs-raised"
              )}
            >
              <span
                className={clsx(
                  "absolute top-0.5 h-3 w-3 rounded-full bg-white transition-all",
                  previewEnabled ? "left-[18px]" : "left-0.5"
                )}
              />
            </span>
          </button>
          <p className="text-[11px] text-obs-dim">
            Frame reading and pixel copies in the capture path are limited to what the encoder
            actually needs, so a moving screen costs a fraction of what it used to.
          </p>
        </div>
      </section>

      <section className="dock">
        <div className="dock-header">
          <span>Output</span>
        </div>
        <div className="dock-body flex flex-col gap-2">
          <label className="flex flex-col gap-1">
            <span className="label">Output folder</span>
            <div className="flex gap-1">
              <input className="input flex-1" value={outputDir} readOnly />
              <button className="btn" onClick={onPickOutputDir}>
                <FolderOpen className="h-3.5 w-3.5" />
                Browse…
              </button>
            </div>
          </label>
          <div className="flex items-center gap-2">
            <span className="flex-1 text-[11px] text-obs-dim">
              Recordings go here unless a file is set: {settings.outputPath || "automatic name"}
            </span>
            <button className="btn" onClick={onPickOutputFile}>
              Choose filename…
            </button>
          </div>
        </div>
      </section>

      <section className="dock">
        <div className="dock-header">
          <span>Sources</span>
        </div>
        <div className="dock-body flex items-center gap-2">
          <span className="flex-1 text-[11px] text-obs-dim">
            Displays and windows are listed when the app starts; rescan if a window opened later.
          </span>
          <button className="btn" onClick={onRefresh}>
            <RefreshCw className="h-3.5 w-3.5" />
            Rescan
          </button>
        </div>
      </section>

      <section className="dock">
        <div className="dock-header">
          <span>Updates</span>
        </div>
        <div className="dock-body flex flex-col gap-2">
          <p className="text-[11px] text-obs-dim">
            VidST checks GitHub Releases when it starts and can update itself with one restart.
          </p>
          <div className="flex items-center gap-2">
            <button
              className="btn"
              onClick={onRunUpdateCheck}
              disabled={update.state === "checking"}
            >
              {update.state === "checking" ? "Checking…" : "Check now"}
            </button>
            {update.state === "available" ? (
              <button className="btn btn-primary" onClick={onInstall}>
                Update to v{update.version}
              </button>
            ) : null}
            <button className="btn btn-ghost ml-auto" onClick={onOpenUpdater}>
              <Download className="h-3.5 w-3.5" />
              Updater
            </button>
          </div>
        </div>
      </section>

      <section className="dock">
        <div className="dock-header">
          <span>About</span>
        </div>
        <div className="dock-body flex flex-col gap-1 text-[11px] text-obs-dim">
          <div className="flex justify-between">
            <span>Version</span>
            <span className="font-mono text-obs-text">{info?.version ?? "dev"}</span>
          </div>
          <div className="flex justify-between">
            <span>Target</span>
            <span className="font-mono text-obs-text">{info?.target ?? "web"}</span>
          </div>
        </div>
      </section>
    </div>
  );
}

// ---------------------------------------------------------------------------------------
// Bits and pieces
// ---------------------------------------------------------------------------------------

function ResultPanel({ result, onReveal }: { result: RecordingResult; onReveal: () => void }) {
  return (
    <section className="enter flex shrink-0 items-center gap-3 rounded-md border border-obs-green/30 bg-obs-base px-3 py-2 shadow-[0_10px_30px_-18px_rgba(var(--obs-glow),0.8)]">
      <div className="flex h-8 w-8 items-center justify-center rounded bg-obs-green/15 text-obs-green">
        <Check className="h-4 w-4" />
      </div>
      <div className="min-w-0 flex-1">
        <div className="truncate text-[12px] font-medium">{result.path}</div>
        <div className="text-[11px] text-obs-dim">
          {formatDuration(result.durationMs)} · {result.frames} frames ·{" "}
          {formatBytes(result.outputBytes)} · {result.width}×{result.height}
          {result.hasAudio ? " · AAC" : " · silent"}
        </div>
      </div>
      <button className="btn" onClick={onReveal}>
        <FolderOpen className="h-3.5 w-3.5" />
        Show in folder
      </button>
    </section>
  );
}

function ErrorBanner({ message }: { message: string }) {
  return (
    <div className="shrink-0 rounded-md border border-obs-red/40 bg-obs-red/10 px-3 py-2 text-[11px] text-obs-red">
      {message}
    </div>
  );
}

function UpdaterDialog({
  update,
  onClose,
  onCheck,
  onInstall,
}: {
  update: UpdateStatus;
  onClose: () => void;
  onCheck: () => void;
  onInstall: () => void;
}) {
  const percent =
    update.totalBytes && update.progress && update.progress > 0
      ? Math.min(100, Math.round((update.progress / update.totalBytes) * 100))
      : null;

  return (
    <div className="fixed inset-0 z-50 flex items-center justify-center bg-black/60 p-4 backdrop-blur-sm">
      <div className="animate-slide-in w-full max-w-md rounded-md border border-black/50 bg-obs-base p-4">
        <div className="mb-3 flex items-center justify-between">
          <h2 className="text-[13px] font-semibold">Updates</h2>
          <button className="btn-icon" onClick={onClose}>
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex flex-col gap-3 text-[12px]">
          <p className="text-[11px] text-obs-dim">
            VidST looks for new releases on GitHub and installs them for you.
          </p>

          {update.state === "idle" ? (
            <button className="btn" onClick={onCheck}>
              Check for updates
            </button>
          ) : null}

          {update.state === "checking" ? (
            <div className="text-[11px] text-obs-dim">Checking GitHub Releases…</div>
          ) : null}

          {update.state === "available" ? (
            <div className="flex flex-col gap-2">
              <div>
                Version <span className="font-mono text-accent">{update.version}</span> is
                available.
              </div>
              {update.notes ? (
                <p className="max-h-32 overflow-y-auto whitespace-pre-wrap rounded bg-obs-window p-2 text-[11px] text-obs-dim">
                  {update.notes}
                </p>
              ) : null}
              <button className="btn btn-primary" onClick={onInstall}>
                <Download className="h-4 w-4" />
                Download and restart
              </button>
            </div>
          ) : null}

          {update.state === "downloading" ? (
            <div className="flex flex-col gap-2">
              <div className="h-1.5 overflow-hidden rounded-full bg-obs-surface">
                <div
                  className="h-full rounded-full bg-accent transition-[width]"
                  style={{ width: `${percent ?? 30}%` }}
                />
              </div>
              <div className="text-[11px] text-obs-dim">
                {percent !== null ? `${percent}%` : "Downloading…"}
              </div>
            </div>
          ) : null}

          {update.state === "ready" ? (
            <div className="text-[11px] text-obs-green">
              Installing — VidST will restart automatically.
            </div>
          ) : null}

          {update.state === "error" ? (
            <div className="text-[11px] text-obs-red">{update.error}</div>
          ) : null}
        </div>
      </div>
    </div>
  );
}
