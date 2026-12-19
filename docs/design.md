# cs2-clip design

Date: 2026-12-19. Status: built.

## Goal

A Windows app that saves the last 60 seconds of Counter-Strike 2 on a hotkey without slowing the game down. Clips are viewed and edited in a separate window.

## Recorder

- Lives in the tray. Records only while `cs2.exe` is running; when it closes, recording stops and the memory is released.
- Menu (shown in Turkish): open clips, open folder, pause, exit.
- `Alt+F10` saves the last 60 seconds and plays a short sound. If less has been recorded, it saves what there is.
- Video: DXGI Desktop Duplication, 1080p 60 FPS, hardware H.264, 20 Mbps, a keyframe at least every 0.5 seconds.
- Audio track 1: system sound (WASAPI loopback). Audio track 2: microphone.
- Some outputs report their sound over 100 ms late. The delay is measured with a very quiet, high sweep when recording starts, and subtracted.
- Compressed video and PCM audio stay in RAM. The disk is written only on the hotkey.
- Output: `Videos\CS2 Clips\YYYY-MM-DD_HH-MM-SS.mp4`.

## Clip window

- A separate process with its own WebView2 window, so it uses resources only while open.
- Gallery of every clip in the folder with thumbnails, newest first. Exported clips carry an "edited" label.
- Right-click: rename, or delete to the Recycle Bin.
- Clip screen: preview, trim at both ends, separate game and microphone volume (0 to 200%) and mute.
- Export writes a new file. Video is not re-encoded; the two sounds are mixed into one track. The start moves back to the nearest keyframe.

## Out of scope

- Kill detection.
- Injection, hooks or memory reading in the game.

## Known limits

- The screen is recorded, so the desktop is in the clip after an alt-tab.
- Other people's voices in Discord stay on the system sound track.

## Approaches considered

- **Rust (chosen):** one small exe, low RAM, nothing else to install.
- **C#:** faster to write, uses more RAM.
- **ffmpeg in the background:** easiest, but cannot capture system sound directly.
