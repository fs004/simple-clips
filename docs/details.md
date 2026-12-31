# Details

How simple clips behaves in less common situations.

- **Files** go to `<gallery>\<game>\<game> YYYY.MM.DD - HH.MM.SS.NN.DVR.mp4`. Game names come from the NVIDIA driver's own profiles, so they land in the folders NVIDIA uses. Games without a profile use an existing folder that matches, then the Steam or program name.
  Recordings drop the `.DVR` and use the time they started. Screenshots are `<game> Screenshot YYYY.MM.DD - HH.MM.SS.cc.png`.
- **Recording** works with Instant Replay on or off and uses the Video settings. Changes to picture or codec wait until the recording stops. Otherwise they start a new replay buffer shortly after your last click.
- **Skipped games** (Video) aren't clipped while Desktop capture is off: nothing is captured, encoded or listened to while one of them is the current game. Recording and screenshots still work in them.
- **Stretch to fill** (Video and Screenshots) makes a game on a stretched resolution such as 1440x1080 fill a 16:9 picture. Off keeps the original shape.
- **Recent**: hover an item to delete, rename or show it in its folder. Deleting asks first: cancel, Recycle Bin, or permanently. If the Recycle Bin can't hold a file (network folders, very large files), it is kept and you are told.
- **Viewer**: click any item to play or view it beside the overlay. Space plays and pauses, the left and right arrows skip 5 seconds, Esc closes. The arrows on the picture go to the previous or next item in the order the overlay lists it, filters included; so do Ctrl+Left and Ctrl+Right, or just Left and Right for screenshots. Deleting what it shows moves on to the item made before it, or else the one made after it. The volume there only affects the viewer. Drag it by its top edge to move it, and use the pencil next to the file name to rename.
- **Gallery**: "Show all" next to Recent lists every file by day. Filter by type, or by game from a searchable list, and drag the scrollbar to move fast. Clips stay under Clips when you rename them.
- **It never switches itself off.** Lock screens, UAC prompts, protected windows and driver resets are ridden out. Protected windows (DRM video) appear black in the clip.
- **Light on games.** On Windows 11 the screen is captured with Windows Graphics Capture, one copy per recorded frame however fast the game runs. While the mouse pointer is showing, Desktop Duplication is used instead: Windows Graphics Capture makes Windows draw the pointer itself, 60 times a second, which looks choppy. It also takes over where Graphics Capture isn't available.
- **Games in Fullscreen** don't let other windows show over them, so notifications stay hidden, and opening the overlay minimises the game until you close it. In borderless / "windowed fullscreen" both show over the game.
- **Not mistaken for a game.** The overlay and viewer are drawn by the desktop compositor instead of a swap chain, which is what frame counters such as RTSS look for.
- **Sound is finished when you save.** While you play it is only collected, ten times a second and at normal priority, and kept uncompressed next to the video in the temp folder (about 0.3 MB per second). Noise suppression, mixing and compression run when you save a clip, which adds roughly 0.8 seconds per minute of clip. Recordings are still processed as they run. Changes to the mic settings apply from the moment you make them, not to what is already in the buffer.
- **Tray menu**: right-click the tray icon. It is never part of clips, screenshots or screen shares.
- **Mic volume and boost** are applied to the recording only. Windows' mic level is never read or changed.
- **Noise suppression**: Standard removes background noise (RNNoise, runs locally). Strong also mutes the mic between sentences.
- **Notifications and the overlay** show up in clips and recordings but not in screenshots. "Show overlay in video and screen shares" and "Show overlay in screenshots" change that. Windows can only hide a window from every capture or none, so the first one also decides whether others see them when you share your screen, on Discord for example. General > Show animations makes them slide in and out. They can't draw over a game in true exclusive fullscreen; recording and shortcuts still work there. Use borderless or normal fullscreen to see them.
- **Accent color** (General) changes the color of the overlay, the viewer and notifications. Pick a ready one, drag in the square, or click the color code and type or paste one. Colors too dark to read are shown lighter. The app and tray icons keep their color.
- **Disk space limit** stops new files from saving. It never deletes anything.
- The replay buffer is written to the temp folder and vanishes when the app closes. Unless you change it under Disk, that is `simple clips` in Windows' own temp folder, and the gallery is `Videos\simple clips`.
- **Shortcuts** work everywhere. If another program already owns one, both react.
- **Command line**, for a Stream Deck or similar: `--save`, `--overlay`, `--toggle`, `--mic`, `--record`, `--screenshot`, `--quit`.
