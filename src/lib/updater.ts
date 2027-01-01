import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";

export interface UpdateStatus {
  state: "idle" | "checking" | "available" | "downloading" | "ready" | "error";
  version?: string;
  notes?: string;
  progress?: number;
  totalBytes?: number;
  error?: string;
  update?: Update;
}

/** Asks GitHub Releases (through the configured endpoint) whether a newer build exists. */
export async function checkForUpdate(): Promise<UpdateStatus> {
  try {
    const update = await check();
    if (!update) return { state: "idle" };
    return {
      state: "available",
      version: update.version,
      notes: update.body ?? undefined,
      update,
    };
  } catch (error) {
    return { state: "error", error: String(error) };
  }
}

/** Downloads the new installer and runs it; the app restarts itself once it finishes. */
export async function installUpdate(
  update: Update,
  onProgress: (progress: number, total?: number) => void
): Promise<void> {
  let downloaded = 0;
  await update.downloadAndInstall((event) => {
    if (event.event === "Started") {
      onProgress(0, event.data.contentLength ?? undefined);
    } else if (event.event === "Progress") {
      downloaded += event.data.chunkLength;
      onProgress(downloaded, undefined);
    } else if (event.event === "Finished") {
      onProgress(-1);
    }
  });
  // On Windows the NSIS installer restarts the app itself; this covers other platforms.
  await relaunch();
}
