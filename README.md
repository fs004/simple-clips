# simple clips

simple clips is an instant replay, recording and screenshot app for Windows, written in Rust. It runs in the tray and keeps the last part of your screen in a buffer, which you can save as a clip with a shortcut.

<img src="docs/overlay.png" width="360" alt="The simple clips overlay">

## Features

- **Instant Replay**: saves the last 15 seconds to 20 minutes when you press the shortcut.
- **Recording and screenshots**, each with their own settings.
- **Stays on**: Instant Replay is not turned off by other apps or websites. Protected content, such as DRM video, appears black in the clip and the rest is recorded as usual.
- **Noise suppression**: removes background noise from the microphone with [RNNoise](https://github.com/xiph/rnnoise). It runs on your PC. The Strong setting also silences the microphone when you aren't talking.
- **Separate microphone volume**: volume and boost only apply to clips and recordings. The microphone level in Windows is not changed.
- **Game sound only**: leaves out Discord, music and other apps while a game is running. Off by default, under Audio.
- **Stretch to fill**: if you play on a stretched resolution such as 1440x1080, clips and screenshots can be resized to an aspect ratio such as 16:9, so they have no black bars.
- **Games only, or everything**: Instant Replay runs while a game is open. Turn on Desktop capture under Video to include the desktop and other apps.
- **Skipped games**: chosen games are not clipped while Desktop capture is off.
- **Overlay**: change settings and view, rename or delete clips without leaving the game. It can only be displayed over games in borderless fullscreen or a window, see [Fullscreen games](#fullscreen-games).
- **Copy screenshots**: the copy icon on a screenshot in the overlay or viewer puts it on the clipboard.
- **Notifications**: show when something is saved, starts or stops. If a game is in Fullscreen, they appear on your second monitor.
- **Sound effects**: a short sound plays with the notification when a clip, recording or screenshot is saved, a recording starts, or Instant Replay is turned on or off. The sounds are left out of clips and recordings, and can be turned off under General.
- **Hardware encoding**: AV1, HEVC or H.264, depending on what the graphics card supports.
- **Updates**: checks GitHub for new versions and installs them when you click Update, then opens the overlay again. Automatic checks can be turned off.

There is no account and nothing is uploaded. The only online connection is to GitHub, for updates.

## Requirements

- Windows 10 or 11, 64-bit
- A graphics card with a hardware video encoder
- A processor with AVX2, for noise suppression

It has been tested on Windows 11 with NVIDIA and AMD (RX 9070 XT) cards. Intel cards and Windows 10 have not been tested yet.

## Installation

1. Download `simple-clips-setup.exe` from the [latest release](https://github.com/fs004/simple-clips/releases/latest).
2. Run it and choose Install. Admin rights are not needed.
3. Press Ctrl+Shift+Z to open the overlay.

The setup file is not signed, so Windows may show "Windows protected your PC". Choose More info, then Run anyway.

To uninstall, open Settings > Apps > Installed apps in Windows. Your clips are kept.

## Shortcuts

| Shortcut | Action |
| --- | --- |
| Ctrl+Shift+Z | Open or close the overlay |
| Ctrl+Shift+S | Save clip |
| Ctrl+Shift+R | Start or stop recording |
| Alt+F1 | Screenshot |
| Ctrl+Shift+T | Instant Replay on or off |

They can be changed or cleared in the overlay under Shortcuts. While simple clips is running, other apps don't receive these keys.

## Fullscreen games

Clips, recordings, screenshots and shortcuts work in every display mode. The overlay can only be displayed over games in borderless fullscreen (also called windowed fullscreen) or a window.

If a game is in Fullscreen:

- Opening the overlay minimizes the game. Esc closes the overlay and goes back to the game. Closing it any other way leaves the game minimized.
- Notifications appear on your second monitor. With one monitor they are not visible, but the sounds still play.

## Files and settings

Clips are saved to `Videos\simple clips`, in a folder for each game. The replay buffer is kept in Windows' temp folder. Both locations can be changed under Disk.

Settings are stored in `settings.ini` and problems are logged to `simple clips.log`, both next to the program.

[Details](docs/details.md) covers file names, screen sharing and the command line.

## Building from source

You need [Rust](https://rustup.rs) (MSVC) and Visual Studio with the C++ tools. Then run:

```powershell
powershell -ExecutionPolicy Bypass -File build.ps1
```

This makes `simple clips.exe` and `dist\simple-clips-setup.exe`. [Development](docs/development.md) describes the source files and how to release a version.

## License

[MIT](LICENSE). RNNoise is included in `third_party/rnnoise` under its own [BSD license](third_party/rnnoise/COPYING).

simple clips is not affiliated with NVIDIA.
