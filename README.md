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
| `src-tauri/src/recording.rs` | Screen/window capture via **Windows Graphics Capture** (`windows-capture`) and the recording pipeline |
| `src-tauri/src/audio.rs` | WASAPI capture of the system output and the default microphone, mixed to 48 kHz stereo 16-bit PCM |
| `src-tauri/src/lib.rs` | Tauri commands, app state and the updater check |
| `.github/workflows/release.yml` | Builds the Windows NSIS installer and publishes it with the update manifest |

## How the recording pipeline works

Windows Graphics Capture only hands over a frame when the screen *changes*, and at whatever
rate the compositor picks — roughly 120 Hz while something moves and nothing at all while the
desktop is still. Feeding those frames straight into the encoder, as the obvious integration
does, is why a naive build produces either no video or a video whose length does not match the
recording. Three threads keep that separate:

1. **Capture callback** (the WGC thread) copies each delivered frame into a plain BGRA buffer
   and stores it as "the newest frame". It never touches the encoder, so an encoder hiccup
   cannot stall the capture session.
2. **Pipeline thread** owns the encoder and the frame clock. It emits exactly one frame every
   `1/fps`, re-sending the newest buffer when the screen has not changed, and stamps each
   frame with a monotonically increasing 100 ns timestamp (Media Foundation drops frames whose
   timestamps repeat or go backwards). When the machine falls behind it skips the frames that
   are already late and counts them in `droppedFrames` instead of bursting to catch up.
3. **Audio thread** opens the endpoints, mixes them in exact 10 ms blocks and pushes them to
   the pipeline through a bounded channel. A quiet desktop produces no loopback data at all,
   so silence is manufactured after 40 ms — otherwise the AAC encoder, which stamps audio by
   the number of samples it has received, would let the sound drift ahead of the video.

Two details of the buffer path are easy to get wrong and both corrupt the file:

- The encoder has to be created with **exactly** the size the buffers will have. Media
  Foundation rejects a sample whose size differs from the configured stream (`E_INVALIDARG`)
  and leaves a container no player can open, so the encoder is built after the first frame has
  fixed the size — never with a guessed one.
- `send_frame_buffer` expects **bottom-up** rows. Media Foundation reads a buffer with no
  explicit stride as bottom-up, so the top-down rows a capture delivers must be written in
  reverse order, otherwise the recording plays upside down.

Audio is handed over one 10 ms block at a time rather than in whatever bursts the endpoint
produces, because the encoder stamps audio by sample count: a backlog submitted in one go lands
far earlier than it belongs and slides the mix out of step with the picture.

Other decisions worth knowing:

- `UnsupportedOptionPolicy::Skip` is set on the capture session. Removing the capture border
  needs the `graphicsCapture` capability: the packaged installer has it, a build launched from
  a terminal or on Windows 10 does not, and the capture API reports the difference as a hard
  error.
- Every command that touches COM, Direct3D or the encoder runs on a blocking thread
  (`async` commands + `spawn_blocking`), so enumerating displays or starting a recording can
  never freeze the window.
- The icon is generated from `app-icon.png`, which must stay transparent around the glyph.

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
