import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { clsx } from "clsx";
import {
  AppWindow,
  Check,
  ChevronDown,
  Circle,
  Download,
  FolderOpen,
  Gauge,
  Mic,
  Monitor,
  RefreshCw,
  Settings2,
  Square,
  Volume2,
  X,
} from "lucide-react";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { open, save } from "@tauri-apps/plugin-dialog";
import { revealItemInDir } from "@tauri-apps/plugin-opener";

import {
  api,
  formatBitrate,
  formatBytes,
  formatDuration,
  isDesktop,
} from "./lib/api";
import type {
  AppInfo,
  CaptureTarget,
  MonitorInfo,
  RecordSettings,
  RecordStats,
  RecordingResult,
  WindowInfo,
} from "./lib/types";
import { checkForUpdate, installUpdate, type UpdateStatus } from "./lib/updater";

const FPS_CHOICES = [24, 30, 60, 120];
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
  videoBitrate: 12_000_000,
  audioBitrate: 192_000,
  systemAudio: true,
  microphone: false,
  cursor: true,
  outputPath: "",
};

export function App() {
  const [settings, setSettings] = useState<RecordSettings>(initialSettings);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [windows, setWindows] = useState<WindowInfo[]>([]);
  const [info, setInfo] = useState<AppInfo | null>(null);
  const [outputDir, setOutputDir] = useState("");
  const [recording, setRecording] = useState(false);
  const [stats, setStats] = useState<RecordStats | null>(null);
  const [result, setResult] = useState<RecordingResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [update, setUpdate] = useState<UpdateStatus>({ state: "idle" });
  const [updaterOpen, setUpdaterOpen] = useState(false);
  const [advOpen, setAdvOpen] = useState(false);
  const [tab, setTab] = useState<"capture" | "settings">("capture");

  const pollRef = useRef<number | null>(null);

  const patch = useCallback(
    (next: Partial<RecordSettings>) =>
      setSettings((current) => ({ ...current, ...next })),
    []
  );

  // ---- bootstrap --------------------------------------------------------------------
  useEffect(() => {
    if (!isDesktop) return;
    let cancelled = false;

    (async () => {
      try {
        const [appInfo, monitorList, windowList, dir] = await Promise.all([
          api.appInfo(),
          api.listMonitors(),
          api.listWindows(),
          api.defaultOutputDir(),
        ]);
        if (cancelled) return;
        setInfo(appInfo);
        setMonitors(monitorList);
        setWindows(windowList.filter((w) => !w.isSelf));
        setOutputDir(dir);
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

  const targetLabel = useMemo(() => {
    if (settings.target === "screen") return "Entire screen";
    if (settings.target === "monitor") {
      const monitor = monitors.find((m) => m.index === settings.monitorIndex);
      return monitor ? monitor.name : "Display";
    }
    const window = windows.find((w) => w.handle === settings.windowHandle);
    return window?.title ?? "Window";
  }, [settings, monitors, windows]);

  const canRecord =
    isDesktop &&
    !busy &&
    (settings.target !== "window" || settings.windowHandle !== 0);

  return (
    <div className="flex h-full flex-col bg-ink-950 text-ink-100">
      <TitleBar
        info={info}
        update={update}
        onOpenUpdater={() => setUpdaterOpen(true)}
      />

      <div className="flex min-h-0 flex-1">
        <Sidebar tab={tab} setTab={setTab} />

        <main className="flex min-w-0 flex-1 flex-col gap-4 overflow-y-auto p-6">
          {tab === "capture" ? (
            <>
              <PreviewPanel
                recording={recording}
                stats={stats}
                settings={settings}
                monitors={monitors}
                targetLabel={targetLabel}
              />

              <div className="grid grid-cols-1 gap-4 xl:grid-cols-[1.15fr_1fr]">
                <SourcePanel
                  settings={settings}
                  monitors={monitors}
                  windows={windows}
                  patch={patch}
                  onRefresh={refreshLists}
                />
                <AudioPanel settings={settings} patch={patch} />
              </div>

              {advOpen ? (
                <AdvancedPanel
                  settings={settings}
                  patch={patch}
                  outputDir={outputDir}
                  onPickFile={pickOutputFile}
                />
              ) : null}

              {error ? <ErrorBanner message={error} /> : null}

              {result ? (
                <ResultPanel result={result} onReveal={() => revealItemInDir(result.path)} />
              ) : null}
            </>
          ) : (
            <SettingsTab
              info={info}
              settings={settings}
              patch={patch}
              outputDir={outputDir}
              onPickOutputDir={pickOutputDir}
              onPickOutputFile={pickOutputFile}
              onRefresh={refreshLists}
              update={update}
              onRunUpdateCheck={runUpdateCheck}
              onInstall={beginInstall}
              onOpenUpdater={() => setUpdaterOpen(true)}
            />
          )}
        </main>
      </div>

      <BottomBar
        recording={recording}
        busy={busy}
        canRecord={canRecord}
        elapsedMs={stats?.elapsedMs ?? 0}
        onStart={start}
        onStop={stop}
        onToggleAdvanced={() => setAdvOpen((v) => !v)}
        advancedOpen={advOpen}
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
      className="flex h-11 shrink-0 items-center justify-between border-b border-white/5 bg-ink-900 px-3"
    >
      <div className="flex items-center gap-2" data-tauri-drag-region>
        <div className="flex h-6 w-6 items-center justify-center rounded-md bg-accent/15 ring-1 ring-accent/40">
          <Circle className="h-3 w-3 fill-accent text-accent" />
        </div>
        <span className="text-sm font-semibold tracking-tight">VidST</span>
        {info ? (
          <span className="chip">v{info.version}</span>
        ) : (
          <span className="chip">web preview</span>
        )}
      </div>

      <div className="flex items-center gap-1">
        <button
          className={clsx("btn-icon relative", update.state === "available" && "text-accent")}
          onClick={onOpenUpdater}
          title="Updates"
        >
          <Download className="h-4 w-4" />
          {update.state === "available" ? (
            <span className="absolute right-1.5 top-1.5 h-1.5 w-1.5 rounded-full bg-accent" />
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
  tab: "capture" | "settings";
  setTab: (tab: "capture" | "settings") => void;
}) {
  const items = [
    { id: "capture" as const, label: "Record", icon: Circle },
    { id: "settings" as const, label: "Settings", icon: Settings2 },
  ];
  return (
    <nav className="flex w-16 shrink-0 flex-col items-center gap-1 border-r border-white/5 bg-ink-900 py-3">
      {items.map(({ id, label, icon: Icon }) => (
        <button
          key={id}
          onClick={() => setTab(id)}
          className={clsx(
            "flex w-14 flex-col items-center gap-1 rounded-lg py-2 text-[10px] font-medium transition-colors",
            tab === id
              ? "bg-ink-700 text-ink-100"
              : "text-ink-400 hover:bg-ink-800 hover:text-ink-200"
          )}
        >
          <Icon className={clsx("h-4 w-4", id === "capture" && "text-accent")} />
          {label}
        </button>
      ))}
    </nav>
  );
}

function PreviewPanel({
  recording,
  stats,
  settings,
  monitors,
  targetLabel,
}: {
  recording: boolean;
  stats: RecordStats | null;
  settings: RecordSettings;
  monitors: MonitorInfo[];
  targetLabel: string;
}) {
  const monitor = monitors.find((m) => m.index === settings.monitorIndex);
  const width = stats?.videoWidth || monitor?.width || 1920;
  const height = stats?.videoHeight || monitor?.height || 1080;
  const peak = stats?.audioPeak ?? 0;

  return (
    <section className="card overflow-hidden">
      <div className="preview-surface relative flex aspect-video max-h-[340px] w-full items-center justify-center">
        <div className="checker absolute inset-0 opacity-40" />
        <div className="relative z-10 flex flex-col items-center gap-2 text-center">
          <div className="text-2xl font-semibold tracking-tight">{targetLabel}</div>
          <div className="text-sm text-ink-400">
            {width} × {height} · {settings.fps} fps · {formatBitrate(settings.videoBitrate)}
          </div>
          {recording ? (
            <div className="mt-2 inline-flex items-center gap-2 rounded-full bg-black/50 px-3 py-1">
              <span className="h-2.5 w-2.5 animate-rec-pulse rounded-full bg-accent" />
              <span className="font-mono text-lg tabular-nums">
                {stats ? formatDuration(stats.elapsedMs) : "0:00"}
              </span>
              {!stats ? <span className="text-xs text-ink-400">starting…</span> : null}
            </div>
          ) : (
            <span className="chip mt-2">Ready to record</span>
          )}
        </div>

        {recording ? (
          <div className="absolute bottom-3 left-3 right-3 z-10 flex items-center gap-4 rounded-lg bg-black/55 px-3 py-2 text-xs text-ink-200 backdrop-blur">
            <Stat label="Frames" value={String(stats?.frames ?? 0)} />
            <Stat label="Size" value={formatBytes(stats?.outputBytes ?? 0)} />
            <Stat label="Dropped" value={String(stats?.droppedFrames ?? 0)} />
            <div className="ml-auto flex items-center gap-2">
              <Volume2 className="h-3.5 w-3.5 text-ink-400" />
              <div className="h-1.5 w-24 overflow-hidden rounded-full bg-ink-700">
                <div
                  className="h-full rounded-full bg-accent transition-[width] duration-100"
                  style={{ width: `${Math.min(100, peak * 100)}%` }}
                />
              </div>
            </div>
          </div>
        ) : null}
      </div>
    </section>
  );
}

function Stat({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex flex-col">
      <span className="text-[10px] uppercase tracking-wider text-ink-400">{label}</span>
      <span className="font-mono tabular-nums text-ink-100">{value}</span>
    </div>
  );
}

function SourcePanel({
  settings,
  monitors,
  windows,
  patch,
  onRefresh,
}: {
  settings: RecordSettings;
  monitors: MonitorInfo[];
  windows: WindowInfo[];
  patch: (next: Partial<RecordSettings>) => void;
  onRefresh: () => void;
}) {
  const targets: { id: CaptureTarget; label: string; icon: typeof Monitor }[] = [
    { id: "screen", label: "Screen", icon: Monitor },
    { id: "monitor", label: "Display", icon: Monitor },
    { id: "window", label: "Window", icon: AppWindow },
  ];

  return (
    <section className="card flex flex-col gap-4 p-4">
      <div className="flex items-center justify-between">
        <h2 className="text-sm font-semibold">Capture source</h2>
        <button className="btn-icon" onClick={onRefresh} title="Refresh sources">
          <RefreshCw className="h-3.5 w-3.5" />
        </button>
      </div>

      <div className="grid grid-cols-3 gap-2">
        {targets.map(({ id, label, icon: Icon }) => (
          <button
            key={id}
            onClick={() => patch({ target: id })}
            className={clsx(
              "flex flex-col items-center gap-1.5 rounded-lg border px-2 py-3 text-xs font-medium transition-colors",
              settings.target === id
                ? "border-accent/60 bg-accent/10 text-ink-100"
                : "border-white/5 bg-ink-800 text-ink-300 hover:bg-ink-700"
            )}
          >
            <Icon className="h-4 w-4" />
            {label}
          </button>
        ))}
      </div>

      {settings.target === "monitor" ? (
        <label className="flex flex-col gap-1.5">
          <span className="label">Display</span>
          <select
            className="select"
            value={settings.monitorIndex}
            onChange={(e) => patch({ monitorIndex: Number(e.target.value) })}
          >
            {monitors.map((m) => (
              <option key={m.index} value={m.index}>
                {m.name} — {m.width}×{m.height}
                {m.refreshRate ? ` @ ${m.refreshRate}Hz` : ""}
                {m.isPrimary ? " (primary)" : ""}
              </option>
            ))}
          </select>
        </label>
      ) : null}

      {settings.target === "window" ? (
        <label className="flex flex-col gap-1.5">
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

      <div className="grid grid-cols-2 gap-3">
        <label className="flex flex-col gap-1.5">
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

        <label className="flex flex-col gap-1.5">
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

      <Toggle
        checked={settings.cursor}
        onChange={(cursor) => patch({ cursor })}
        label="Show mouse cursor"
      />
    </section>
  );
}

function AudioPanel({
  settings,
  patch,
}: {
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
}) {
  return (
    <section className="card flex flex-col gap-4 p-4">
      <div className="flex items-center gap-2">
        <Gauge className="h-4 w-4 text-accent" />
        <h2 className="text-sm font-semibold">Audio</h2>
      </div>

      <Toggle
        checked={settings.systemAudio}
        onChange={(systemAudio) => patch({ systemAudio })}
        label="System sound"
        hint="What your speakers are playing"
        icon={<Volume2 className="h-3.5 w-3.5" />}
      />
      <Toggle
        checked={settings.microphone}
        onChange={(microphone) => patch({ microphone })}
        label="Microphone"
        hint="Default recording device"
        icon={<Mic className="h-3.5 w-3.5" />}
      />

      <label className="flex flex-col gap-1.5">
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

      <p className="text-xs leading-relaxed text-ink-400">
        Sound is captured with WASAPI and encoded to AAC, then muxed into the MP4 next to the
        H.264 video.
      </p>
    </section>
  );
}

function AdvancedPanel({
  settings,
  patch,
  outputDir,
  onPickFile,
}: {
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
  outputDir: string;
  onPickFile: () => void;
}) {
  return (
    <section className="card animate-slide-in flex flex-col gap-3 p-4">
      <h2 className="text-sm font-semibold">Output</h2>
      <div className="flex items-center gap-2">
        <input
          className="input flex-1"
          value={settings.outputPath}
          placeholder={`${outputDir || "Videos/VidST"}/VidST-<timestamp>.mp4`}
          onChange={(e) => patch({ outputPath: e.target.value })}
        />
        <button className="btn" onClick={onPickFile}>
          <FolderOpen className="h-4 w-4" />
          Choose…
        </button>
      </div>
      <p className="text-xs text-ink-400">
        Leave the field empty to save with an automatic timestamp inside the output folder.
      </p>
    </section>
  );
}

function SettingsTab({
  info,
  settings,
  patch,
  outputDir,
  onPickOutputDir,
  onPickOutputFile,
  onRefresh,
  update,
  onRunUpdateCheck,
  onInstall,
  onOpenUpdater,
}: {
  info: AppInfo | null;
  settings: RecordSettings;
  patch: (next: Partial<RecordSettings>) => void;
  outputDir: string;
  onPickOutputDir: () => void;
  onPickOutputFile: () => void;
  onRefresh: () => void;
  update: UpdateStatus;
  onRunUpdateCheck: () => void;
  onInstall: () => void;
  onOpenUpdater: () => void;
}) {
  return (
    <div className="flex flex-col gap-4">
      <section className="card flex flex-col gap-3 p-4">
        <h2 className="text-sm font-semibold">Output folder</h2>
        <div className="flex items-center gap-2">
          <input className="input flex-1" value={outputDir} readOnly />
          <button className="btn" onClick={onPickOutputDir}>
            <FolderOpen className="h-4 w-4" />
            Browse…
          </button>
        </div>
        <div className="flex items-center gap-2">
          <span className="label flex-1">Default file</span>
          <button className="btn" onClick={onPickOutputFile}>
            Choose filename…
          </button>
        </div>
        <p className="text-xs text-ink-400">
          Recordings go here unless you set an explicit path: {settings.outputPath || "automatic"}
        </p>
      </section>

      <section className="card flex flex-col gap-3 p-4">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">Sources</h2>
          <button className="btn" onClick={onRefresh}>
            <RefreshCw className="h-4 w-4" />
            Rescan
          </button>
        </div>
        <p className="text-xs text-ink-400">
          Display and window lists refresh automatically when you open the Record tab; use
          Rescan if a window was opened after VidST started.
        </p>
      </section>

      <section className="card flex flex-col gap-3 p-4">
        <div className="flex items-center justify-between">
          <h2 className="text-sm font-semibold">Updates</h2>
          <button className="btn" onClick={onOpenUpdater}>
            <Download className="h-4 w-4" />
            Updater
          </button>
        </div>
        <p className="text-xs text-ink-400">
          VidST checks GitHub Releases for a newer build when it starts and can update itself
          with a single restart.
        </p>
        <div className="flex items-center gap-2">
          <button className="btn" onClick={onRunUpdateCheck} disabled={update.state === "checking"}>
            {update.state === "checking" ? "Checking…" : "Check now"}
          </button>
          {update.state === "available" ? (
            <button className="btn btn-primary" onClick={onInstall}>
              Update to v{update.version}
            </button>
          ) : null}
        </div>
      </section>

      <section className="card flex flex-col gap-1 p-4 text-xs text-ink-400">
        <div className="flex justify-between">
          <span>Version</span>
          <span className="text-ink-200">{info?.version ?? "dev"}</span>
        </div>
        <div className="flex justify-between">
          <span>Target</span>
          <span className="text-ink-200">{info?.target ?? "web"}</span>
        </div>
      </section>
    </div>
  );
}

function BottomBar({
  recording,
  busy,
  canRecord,
  elapsedMs,
  onStart,
  onStop,
  onToggleAdvanced,
  advancedOpen,
  targetLabel,
}: {
  recording: boolean;
  busy: boolean;
  canRecord: boolean;
  elapsedMs: number;
  onStart: () => void;
  onStop: () => void;
  onToggleAdvanced: () => void;
  advancedOpen: boolean;
  targetLabel: string;
}) {
  return (
    <footer className="flex h-16 shrink-0 items-center gap-3 border-t border-white/5 bg-ink-900 px-4">
      <div className="flex items-center gap-2 text-xs text-ink-400">
        <span className={clsx("h-2 w-2 rounded-full", recording ? "animate-rec-pulse bg-accent" : "bg-ink-600")} />
        {recording ? `Recording • ${formatDuration(elapsedMs)}` : "Idle"}
      </div>

      <div className="mx-auto flex items-center gap-2">
        {recording ? (
          <button className="btn btn-primary" onClick={onStop} disabled={busy}>
            <Square className="h-4 w-4" />
            {busy ? "Finishing…" : "Stop recording"}
          </button>
        ) : (
          <button className="btn btn-primary" onClick={onStart} disabled={!canRecord || busy}>
            <Circle className="h-4 w-4 fill-current" />
            {busy ? "Starting…" : "Start recording"}
          </button>
        )}
        <span className="hidden text-xs text-ink-500 sm:inline">{targetLabel}</span>
      </div>

      <button
        className={clsx("btn", advancedOpen && "border-accent/40 text-ink-100")}
        onClick={onToggleAdvanced}
      >
        <ChevronDown className={clsx("h-4 w-4 transition-transform", advancedOpen && "rotate-180")} />
        Output
      </button>
    </footer>
  );
}

function ResultPanel({ result, onReveal }: { result: RecordingResult; onReveal: () => void }) {
  return (
    <section className="card animate-slide-in flex items-center gap-4 p-4">
      <div className="flex h-10 w-10 items-center justify-center rounded-lg bg-emerald-500/10 text-emerald-400">
        <Check className="h-5 w-5" />
      </div>
      <div className="min-w-0 flex-1">
        <div className="truncate text-sm font-medium">{result.path}</div>
        <div className="text-xs text-ink-400">
          {formatDuration(result.durationMs)} · {result.frames} frames ·{" "}
          {formatBytes(result.outputBytes)} · {result.width}×{result.height}
          {result.hasAudio ? " · AAC" : " · silent"}
        </div>
      </div>
      <button className="btn" onClick={onReveal}>
        <FolderOpen className="h-4 w-4" />
        Show in folder
      </button>
    </section>
  );
}

function ErrorBanner({ message }: { message: string }) {
  return (
    <div className="rounded-lg border border-accent/40 bg-accent/10 px-3 py-2 text-xs text-accent-soft">
      {message}
    </div>
  );
}

function Toggle({
  checked,
  onChange,
  label,
  hint,
  icon,
}: {
  checked: boolean;
  onChange: (value: boolean) => void;
  label: string;
  hint?: string;
  icon?: React.ReactNode;
}) {
  return (
    <label className="flex cursor-pointer items-center gap-3 rounded-lg border border-white/5 bg-ink-800 px-3 py-2 transition-colors hover:bg-ink-700">
      {icon ? <span className="text-ink-400">{icon}</span> : null}
      <span className="flex flex-1 flex-col">
        <span className="text-xs font-medium text-ink-100">{label}</span>
        {hint ? <span className="text-[11px] text-ink-400">{hint}</span> : null}
      </span>
      <button
        type="button"
        role="switch"
        aria-checked={checked}
        onClick={(e) => {
          e.preventDefault();
          onChange(!checked);
        }}
        className={clsx(
          "relative h-5 w-9 shrink-0 rounded-full transition-colors",
          checked ? "bg-accent" : "bg-ink-600"
        )}
      >
        <span
          className={clsx(
            "absolute top-0.5 h-4 w-4 rounded-full bg-white transition-all",
            checked ? "left-[18px]" : "left-0.5"
          )}
        />
      </button>
    </label>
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
      <div className="card animate-slide-in w-full max-w-md p-5">
        <div className="mb-4 flex items-center justify-between">
          <h2 className="text-sm font-semibold">Updates</h2>
          <button className="btn-icon" onClick={onClose}>
            <X className="h-4 w-4" />
          </button>
        </div>

        <div className="flex flex-col gap-3 text-sm">
          <p className="text-xs text-ink-400">
            VidST looks for new releases on GitHub and installs them for you.
          </p>

          {update.state === "idle" ? (
            <button className="btn" onClick={onCheck}>
              Check for updates
            </button>
          ) : null}

          {update.state === "checking" ? (
            <div className="text-xs text-ink-300">Checking GitHub Releases…</div>
          ) : null}

          {update.state === "available" ? (
            <div className="flex flex-col gap-2">
              <div className="text-ink-100">
                Version <span className="font-mono text-accent">{update.version}</span> is
                available.
              </div>
              {update.notes ? (
                <p className="max-h-32 overflow-y-auto whitespace-pre-wrap rounded-lg bg-ink-800 p-2 text-xs text-ink-300">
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
              <div className="h-1.5 overflow-hidden rounded-full bg-ink-700">
                <div
                  className="h-full rounded-full bg-accent transition-[width]"
                  style={{ width: `${percent ?? 30}%` }}
                />
              </div>
              <div className="text-xs text-ink-400">
                {percent !== null ? `${percent}%` : "Downloading…"}
              </div>
            </div>
          ) : null}

          {update.state === "ready" ? (
            <div className="text-xs text-emerald-400">
              Installing — VidST will restart automatically.
            </div>
          ) : null}

          {update.state === "error" ? (
            <div className="text-xs text-accent-soft">{update.error}</div>
          ) : null}
        </div>
      </div>
    </div>
  );
}
