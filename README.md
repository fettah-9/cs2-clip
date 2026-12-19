# CS2 Clip

A small Windows tray app for Counter-Strike 2. Press `Alt+F10` and the last 60 seconds are saved as an MP4. The interface is in Turkish.

## Download

**[Download CS2-Clip.zip](https://github.com/fettah-9/cs2-clip/releases/latest/download/CS2-Clip.zip)**

1. Extract the zip and open `CS2 Clip Setup.exe`.
2. Windows may show a blue warning because the program is not signed. Choose "More info", then "Run anyway".
3. Start CS2 and press `Alt+F10` to save a clip. Double-click the tray icon to open your clips.

The program does not start with Windows. Open it from the desktop shortcut. To remove it, use Windows Settings, Apps.

## What it does

- Records only while CS2 is running. When the game closes, recording stops and the memory is released.
- Saves 1080p 60 FPS H.264 clips to `Videos\CS2 Clips`, using the graphics card's own encoder.
- Keeps game sound and microphone on separate tracks.
- Includes a clip window: browse all clips, trim them, set game and microphone volume separately, export, rename and delete.

## How it treats the game

It captures the screen through Windows (Desktop Duplication). It looks for `cs2.exe` in the process list and does nothing else with the game: no injection, no hooks, no memory reading.

## Privacy

While CS2 is open, the primary monitor, the computer's sound and the default microphone are held in memory. They are written to disk only when you press `Alt+F10`. The app sends nothing over the internet. To stop recording, right-click the tray icon and choose "Duraklat".

## Load

Measured on an i7-13650HX with an RTX 3050 Laptop GPU:

| | CPU | RAM |
|---|---|---|
| Waiting for CS2 | close to 0% | 2 to 8 MB |
| Recording | about 0.5% | 120 to 170 MB |

## Requirements

64-bit Windows 10 or 11, the WebView2 runtime (included in Windows 11) and an NVIDIA, AMD or Intel GPU with hardware H.264 encoding. Tested only on Windows 11 with NVIDIA.

## Build

Install [Rust](https://rustup.rs) with the `stable-x86_64-pc-windows-gnu` toolchain, then:

```powershell
cargo build --release
```

The program is `target\release\cs2-clip.exe`. Python can add the icon:

```powershell
python icon.py target\release\cs2-clip.exe
```

To make an installer, copy the exe under a name that contains "Setup", such as `CS2 Clip Setup.exe`. Under that name it installs itself for the current user, and it can be removed from Windows Settings.

`cargo test` records the desktop for a few seconds, so it needs a real screen and a hardware encoder.

## Known limits

- It records the primary monitor, so anything you alt-tab to is in the clip.
- The mouse pointer is not recorded.
- Clips are always 1920x1080. Other resolutions are stretched to fit.

## License

Free to use, change and share under the [MIT License](LICENSE). Libraries it contains are listed in [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

Not affiliated with Valve.
