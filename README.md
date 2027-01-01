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
- Live recording timer, frame count, output size, dropped frames and per-channel dB meters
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

## Performance

Three things in the capture path used to do the same work many times per second, which is what
made the app feel heavy:

- **The capture callback read a full frame on every Windows delivery.** That is up to ~120 Hz on
  a moving screen, each read mapping a whole staging texture and copying megabytes. It now only
  reads when the pacer is about to encode (a single `swap` on an `AtomicBool`), and otherwise
  just notes that the screen changed. The row copy and the bottom-up flip moved along with it,
  and the pixel buffer is recycled instead of allocated per frame.
- **The preview ran at 8 fps and 960 px**, rebuilding a WIC encoder and allocating buffers per
  frame, then pushing a base64 data URL through React so the whole tree reconciled. It now runs
  at 5 fps / 640 px, reuses one encoder and its scratch buffers, and paints into a single
  `<canvas>` outside React's render path. Settings → Performance turns it off entirely.
- **The JPEG encode, the base64 pass and the event emit moved off the WinRT capture callback.**
  `on_frame_arrived` is a WinRT event handler and must return quickly; encoding inside it
  stalled the capture session, which is what made the preview freeze. The callback now only
  copies the rows and hands them to a `preview-encode` worker thread, which keeps only the
  newest frame.
- **The mixer was polled at 15 Hz unconditionally.** It now polls at 12.5 Hz only on the Studio
  tab, only with a channel enabled, and skips the round trip while the window is hidden.

## Themes

`data-theme` on `<html>` swaps every colour token, so the whole shell re-skins without a
component knowing. Three ship with the app, picked in **Settings → Appearance** and remembered
between runs:

| Theme | Look |
| --- | --- |
| **Aurora** | deep teal surfaces, emerald accent, cyan halo |
| **Neon** | dark violet, fuchsia accent |
| **Midnight** | quiet neutral dark, blue accent |

Tokens are RGB triplets (`--c-window`, `--c-surface`, `--obs-blue`, …) so Tailwind's opacity
modifiers keep working through them.

## Studio design (modelled on OBS)

The shell follows the OBS Studio layout: sources down the left, the preview canvas in the
middle, and the audio mixer plus controls on the right, over a status bar. The palette is
OBS's own **Yami** dark theme (`frontend/data/themes/Yami.obt` in obs-studio), read straight
from the OBS sources:

| OBS token | Value | Where VidST uses it |
| --- | --- | --- |
| `--grey7` `--bg_window` | `#1d1f26` | window background |
| `--grey6` `--bg_base` | `#272a33` | docks |
| `--grey5` | `#323540` | dock headers, mixer cards, inputs |
| `--grey3` | `#464b59` | borders, scrollbars |
| `--grey8` `--bg_preview` | `#13141a` | preview canvas |
| `--red2` | `#e33b57` | selection outline, recording indicator |
| `--green2` / `--yellow2` | `#37d247` / `#e5af24` | meter bands |

Other OBS conventions carried over:

- The preview is a **live canvas** — a separate low-rate capture session (8 fps, at most
  960 px wide, JPEG over an event) draws what will be recorded, framed with OBS's red
  selection box. It has its own capture session, so it never shares a device, an encoder or
  a thread with the recording.
- The audio mixer behaves like OBS's: it runs **all the time**, not only while recording, so a
  fader or a mute can be checked before you press record. Each channel has an on/off switch, a
  mute button, a fader with a dB readout, a device picker, and a meter with a peak-hold marker
  and the -18 dB / -6 dB marks OBS draws.
- Meter ballistics match OBS's defaults: 40 dB/s fall, 1.2 s peak hold, dBFS relative to full
  scale over a -96..0 dB range.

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
3. **Audio is captured and mixed on separate threads.** Two capture threads (`audio-capture-*`)
   only ever read packets from their endpoints and append the samples to a buffer; a mixer
   thread (`audio-mixer`) follows the **recording clock** — every 10 ms it works out how many
   frames should have been produced by now (`elapsed * 48 kHz`) and mixes exactly that many,
   padding with silence where an input has not delivered. The number of samples sent *is* the
   audio's clock, so the track always has the length the video has, no matter how irregular the
   endpoints are. A loopback endpoint sends nothing at all while the desktop is quiet, which is
   why letting the packets decide the timing (as this used to) shortened the track and left a
   click at every packet boundary.

The **resolution** follows OBS's two-step model, and getting it right is what makes the file the
size you asked for:

- The **base canvas** is whatever the capture delivers: a display's own size (which on a 150 %
  scaled panel is a good deal larger than its logical size) or a window's.
- The **output size** is what the video track is. Settings → Video offers the canvas's own
  scales, kept in proportion so a 16:10 panel offers 16:10 outputs, plus the stock 4K / 1440p /
  1080p / 720p sizes, and "same as the capture" for the unscaled case.
- `scale_into` does the conversion with an area-average box filter in two separable passes —
  the filter OBS calls "area", the right one for shrinking, at about one pass over the source
  per frame. Equal sizes are a straight copy (merged with the bottom-up row reversal the encoder
  needs), so the unscaled case costs nothing extra.
- The capture callback copies each frame at **its own** size. It used to freeze the canvas at the
  first frame and copy later frames with that stride, which sheared the picture and cut off its
  bottom whenever a window was resized while recording.

Two details of the buffer path are easy to get wrong and both corrupt the file:

- The encoder has to be created with **exactly** the size the buffers will have. Media
  Foundation rejects a sample whose size differs from the configured stream (`E_INVALIDARG`)
  and leaves a container no player can open, so the encoder is built after the first frame has
  fixed the size — never with a guessed one.
- `send_frame_buffer` expects **bottom-up** rows. Media Foundation reads a buffer with no
  explicit stride as bottom-up, so the top-down rows a capture delivers must be written in
  reverse order, otherwise the recording plays upside down.

Four details make the mix listenable, all of them taken from the same design OBS and other
open-source recorders use:

- **A cushion, not a prediction.** Each input keeps about 10 ms
  (`CUSHION`) in front of the mixer, so a packet that arrives a little late still lands inside
  the block it belongs to instead of leaving silence in the middle of it. An input that ran dry
  waits for a block plus a cushion again before it is mixed; a short sound that never fills a
  block is mixed once nothing more comes.
- **A limiter instead of a clip.** Two channels summing over full scale used to be clamped flat
  (`clamp(-1.0, 1.0)`), which is audible as distortion. A shared stereo gain now catches the
  peak, holds it for 50 ms and gives it back over about 200 ms, so the stereo image does not
  shift.
- **Clock drift is resampled, not dropped.** Once a second the unneeded delay is given back,
  keeping a cushion, and if what is in hand keeps running out or growing — a device whose clock
  is not quite the PC's — one frame per block (about 0.2 %) is resampled in, which is not heard.
- **Capture reads everything the endpoint has ready**, polling the loopback (it delivers nothing
  while silent) and waiting on the event handle for the microphone. The peak meters decay at
  OBS's 11.76 dB/s, hold their peak for 1.2 s, and fall to zero after 50 ms with no packet — a
  quiet loopback must not hold the last level forever.

Video and audio share one wall clock: the mixer's sink is attached once the encoder exists and
detached before the flush, and each frame is stamped with the elapsed recording time rather than
a fixed step per frame, so the two tracks start and end together.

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
