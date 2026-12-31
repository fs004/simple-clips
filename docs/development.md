# Development

`build.ps1` builds the program and the setup file. The only Rust dependencies are Microsoft's `windows` crates. RNNoise is C and is compiled from `third_party/rnnoise`. The `obj` folder is build output and can be deleted.

If simple clips is running from this folder it keeps running; reopen it to get the new version.

| File | |
| --- | --- |
| `src/wgc.rs`, `src/video.rs`, `src/gpu.rs`, `src/shaders.hlsl` | Screen capture, GPU scaling |
| `src/encoder.rs`, `src/bitstream.rs` | Hardware encoder |
| `src/audio.rs` | Speakers and mic; noise suppression, mix and AAC for clips and recordings |
| `src/sound.rs` | Sound effects |
| `src/ring.rs`, `src/mp4.rs` | Disk-backed replay buffer, MP4 writer |
| `src/games.rs` | Game detection and folder names |
| `src/settings.rs`, `src/common.rs` | Settings, helpers |
| `src/image.rs` | PNG and JPG writing |
| `src/sidebar.rs`, `src/preview.rs`, `src/toast.rs`, `src/gfx.rs` | Overlay, viewer, notifications |
| `src/menu.rs` | Tray menu |
| `src/setup.rs`, `src/update.rs` | Installer and uninstaller, updates from GitHub |
| `src/app.rs`, `src/main.rs` | Tray, shortcuts, saving, screenshots |

`tools/make-icons.ps1` draws the icons in `assets`.

For testing, `--config <file>` runs a separate copy with its own settings, and `build.ps1 -Out <exe>` builds a separate copy.

## Releasing a version

1. Raise `version` in `Cargo.toml`.
2. Run `build.ps1`. It makes `dist\simple-clips-setup.exe`, which is the program with a mark at the end.
3. On GitHub, create a release with the tag `v` + version, such as `v1.1.0`, and attach that file without renaming it.

The app looks for the latest release of the repository named in `Cargo.toml`. The repository has to be public. For a fork, change `repository` there.
