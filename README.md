[README.md](https://github.com/user-attachments/files/37049711/README.md)
<div align="center">

# Taskbar Media

**A tiny media pill and full dashboard for your Windows taskbar.**
Now playing, a live audio visualizer, calendar, weather, system stats, Bluetooth and synced lyrics, all in one lightweight widget.

![Windows](https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4?logo=windows&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-2021-orange?logo=rust&logoColor=white)
![No GPU needed](https://img.shields.io/badge/rendering-CPU%20only-6fa8dc)

<img src="docs/dashboard.png" alt="Taskbar Media dashboard" width="560">

</div>

---

## What it is

Taskbar Media sits next to your system tray as a small pill. It shows what's playing and dances to your audio. Click it for a compact player, or hold your cursor on the thin line at the bottom of the screen to open the dashboard.

Everything is drawn on the CPU, so no GPU is needed. It's one small exe with no installer.

## Features

**The pill**
- Idle circle that grows into the current song title with live visualizer bars
- Click for a compact popup player (play, pause, skip, seek)
- Right-click for a quick quit menu
- Can be switched off entirely and brought back from the dashboard

**The visualizer**
- 60 fps (or 30 fps to save power) on both the pill and the dashboard
- Reacts to bass, vocals and instruments across 35 Hz to 14 kHz
- Bars scale with the real volume, so quiet music stays quiet
- 7 colour themes plus an RGB mode

**The dashboard**
- **Profile:** greeting, your account picture, uptime and clock
- **Media:** album art ring that pulses with the music, with an adaptive background that takes its colours from the cover
- **Lyrics:** time-synced lyrics that scroll with the song
- **Bluetooth:** switch the radio on and off, connect, disconnect, rename or remove paired devices
- **Calendar, weather, RAM and CPU** at a glance
- **Workspaces:** your open windows with live previews, click to switch
- **Settings:** themes, visualizer tuning, frame rate, start with Windows and more

## Using it

| Do this | To get this |
| --- | --- |
| Click the pill | Compact player |
| Right-click the pill | Quit menu |
| Hold the cursor on the thin line at the bottom edge for about 0.6 s | Dashboard |
| `Ctrl` + `Alt` + `D` | Dashboard (toggle) |

Your settings are saved in `taskbar_media.ini` next to the exe. A log is written to `taskbar_media.log`.

## Build it yourself

You need [Rust](https://rustup.rs) with the Windows (MSVC) toolchain.

```bash
cargo build --release
```

The exe is at `target/release/taskbar_media.exe`. Always use a release build, because the CPU renderer is many times slower in debug.

### Set your weather location

Open `src/main.rs` and change these near the top:

```rust
const WEATHER_LAT: f64 = 23.8103;   // your latitude
const WEATHER_LON: f64 = 90.4125;   // your longitude
const WEATHER_FAHRENHEIT: bool = false;
```

## Privacy

- The visualizer listens to what your PC is *playing* (system audio loopback), never your microphone, and nothing is recorded or sent anywhere.
- The only network requests are weather from [Open-Meteo](https://open-meteo.com) and lyrics from [LRCLIB](https://lrclib.net), and lyrics are only requested when you turn them on.

## Good to know

- Bluetooth connect and disconnect work by switching a device's audio services, which suits headphones and speakers but can be unreliable on some devices.
- Lyrics depend on LRCLIB having the song. Some titles, especially from browsers, may not match.

## Built with

[tiny-skia](https://github.com/RazrFalcon/tiny-skia) and [fontdue](https://github.com/mooman219/fontdue) for drawing, [cpal](https://github.com/RustAudio/cpal) and [rustfft](https://github.com/ejmahler/RustFFT) for audio, and the Windows media, Bluetooth and DWM APIs.

---

<div align="center">
Made with care for a cleaner taskbar.
</div>
