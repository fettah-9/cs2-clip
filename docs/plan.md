# cs2-clip Implementation Plan

**Goal:** Save the last 60 seconds of screen, system sound and microphone on `Alt+F10`, then view and edit clips in a separate window.

**Architecture:** One Rust exe with two modes. With no arguments it is the tray recorder. With `--editor` it serves a local page on 127.0.0.1 and shows it in its own WebView2 window, so the recorder carries no UI cost. Media Foundation does H.264, AAC and MP4.

**Tech Stack:** Rust (x86_64-pc-windows-gnu), `windows` 0.58, Media Foundation, D3D11, WASAPI, HTML/JS.

**Spec:** [design.md](design.md)

## Global Constraints

- No crate that needs a C compiler. `windows` stays at 0.58: newer versions need `as.exe`, which the GNU toolchain does not ship.
- Video 1920x1080, 60 FPS, H.264, 20 Mbps, keyframe every 30 frames.
- Audio 48 kHz stereo 16-bit: track 1 system, track 2 microphone.
- Buffer 60 seconds, in RAM only. Output `Videos\CS2 Clips\YYYY-MM-DD_HH-MM-SS.mp4`.
- Never inject into, hook or read the game process.
- Not a git repository: no commit steps.

## Files

- `src/main.rs`: mode selection, single instance, tray, hotkey
- `src/ring.rs`: video packet ring and PCM ring, pure logic
- `src/capture.rs`: Desktop Duplication, scaling, NV12 conversion, 60 FPS pacing
- `src/encoder.rs`: asynchronous hardware H.264 transform
- `src/audio.rs`: WASAPI loopback and microphone threads
- `src/mp4.rs`: save a snapshot, decode a track to PCM, export an edit
- `src/editor.rs`: local server and clip file operations
- `src/editor.html`: gallery and clip screen

## Review Focus

1. `Alt+F10` already taken (NVIDIA uses it): show a tray notification, do not fail silently.
2. Nothing playing: loopback sends no packets, so gaps become silence and the tracks stay aligned.
3. Resolution change, UAC prompt or fullscreen switch: recreate the duplication and keep recording.
4. Hotkey before 60 seconds have passed: save what exists, starting on a keyframe.
5. No microphone, or access denied: keep recording with a silent microphone track.

## Tasks

- [x] **1. Rings.** Tests: the video ring drops only whole keyframe groups and always starts on a keyframe; the PCM ring fills time gaps with silence and returns an exact time range.
- [x] **2. Capture and encoder.** Check: a 10 second run yields about 600 packets, with a keyframe every 30.
- [x] **3. Audio.** Check: both tracks return the requested duration, including while nothing plays.
- [x] **4. Save.** Check: the clip has 1 video and 2 audio streams of equal length, and it plays.
- [x] **5. Tray and hotkey.** Check: the hotkey writes a clip; a taken hotkey shows a notification.
- [x] **6. Editor server.** Random token on every request, `Host` check, file names restricted to the clips folder. Tests: path traversal and missing token are refused.
- [x] **7. Editor page.** Gallery, preview with two live volumes, trim, export, rename, recycle.
- [x] **8. Measure.** CPU, RAM and GPU encoder load over 60 seconds or more of recording.
