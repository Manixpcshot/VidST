# VidST

A modern screen recording studio for Windows, built with **Rust + Tauri (WebView)** and a
React/Tailwind interface. Inspired by the workflow of [OBS Studio](https://github.com/obsproject/obs-studio)
and [ShareX](https://github.com/ShareX/ShareX).

## What it does

- Record the **whole screen**, a **specific display**, or a **single window**
- Hardware-accelerated **H.264** video + **AAC** audio into a standard **MP4**
- **System sound** (WASAPI loopback) and/or **microphone** capture, mixed to one track
- Choose frame rate (24/30/60/120 fps) and quality (3–25 Mbps)
- Optional mouse-cursor capture
- Live recording timer, frame count, output size, dropped frames and audio meter
- **Self-updater**: checks GitHub Releases on start-up, downloads the new installer and
  applies it with a single restart

## Architecture

| Layer | What it does |
| --- | --- |
| `src/` | React + Tailwind UI rendered inside the Tauri WebView |
| `src-tauri/src/recording.rs` | Screen/window capture via **Windows Graphics Capture** (`windows-capture`), fed into a hardware H.264/AAC encoder |
| `src-tauri/src/audio.rs` | WASAPI capture of the system output and the default microphone, resampled and mixed to 48 kHz stereo PCM |
| `src-tauri/src/lib.rs` | Tauri commands, app state and the updater check |
| `.github/workflows/release.yml` | Builds the Windows NSIS installer and publishes it with the update manifest |

## Releases and auto-update

Every push runs the `Release` workflow, which:

1. Builds the Windows installer with `tauri build --bundles nsis`
2. Signs it with the Tauri updater key (`createUpdaterArtifacts: true`)
3. Publishes a GitHub Release containing:
   - `VidST_<version>_x64-setup.exe` — the installer
   - `VidST_<version>_x64-setup.exe.sig` — its signature
   - `latest.json` — the update manifest the app reads

The app is configured with:

```
https://github.com/Manixpcshot/VidST/releases/latest/download/latest.json
```

On start-up VidST compares the manifest version with its own, and if a newer one exists the
Updater panel offers **Download and restart** — the new installer runs quietly and relaunches
the app.

**Signing key.** The updater signing key is currently embedded in the workflow so releases
are signed without repository secrets. Before distributing to other people, move it to an
Actions secret named `TAURI_SIGNING_PRIVATE_KEY` and replace the literal value in
`.github/workflows/release.yml` with `${{ secrets.TAURI_SIGNING_PRIVATE_KEY }}`.

## Development

```bash
npm install
npm run dev        # Vite dev server for the UI
npm run tauri dev  # full desktop app (needs Rust + Windows)
```

Building the Windows installer requires a Windows machine (or the GitHub Actions runner):

```bash
npm run tauri build -- --bundles nsis
```
