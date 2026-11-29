[README.md](https://github.com/user-attachments/files/35562470/README.md)
# Taskbar Media

A small Windows 10/11 utility, written in Rust, drawn entirely on the CPU (no GPU needed):

* **Taskbar pill** next to the tray: an idle circle that expands into the current track + a live
  audio visualizer while sound plays. Click it for a compact **popup player**; right-click for **Quit**.
* **Dashboard**: hold the cursor on the thin line at the very bottom of the screen for 0.6 s
  (or click it, or press **Ctrl+Alt+D**). Profile, clock, media player with visualizer ring,
  calendar, weather, RAM/CPU, and a **Workspaces** tab with live window previews
  (hold the cursor on a window tile for 0.4 s).

## Download
Grab `taskbar_media.exe` from the latest **Release** (or from the **Actions** run artifacts). No Rust needed to run it.

## Settings
Edit the constants at the top of `src/main.rs` (pill position, bar count, sensitivity, dwell time, ...).
**Set `WEATHER_LAT` / `WEATHER_LON` to your city.**

## Troubleshooting
A log file `taskbar_media.log` is written next to the exe (or in `%TEMP%`). It records whether the
bottom line received the mouse, when the dashboard opened/closed, audio device changes and errors.

## Build
```
cargo build --release
```
The exe is `target/release/taskbar_media.exe`. The GitHub Actions workflow does this for you on every push;
push a tag such as `v0.2.0` to attach the exe to a Release.

## Credits
Weather data: [Open-Meteo](https://open-meteo.com/) (CC BY 4.0). Uses system fonts (Segoe UI, Consolas, Segoe Icons).
