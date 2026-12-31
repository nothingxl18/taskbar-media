// ============================================================================
// Taskbar Media + Audio Visualizer  --  Rust port of taskbar_media.py
//   * taskbar pill (idle circle <-> media text + visualizer bars), anchored next to the tray
//   * click the pill -> compact popup player; right-click -> quit popup
//   * hold the cursor on the thin line at the bottom edge for 0.6 s (or click it)
//     -> dashboard (profile, media, calendar, weather, RAM/CPU, workspaces + live previews)
//   * Ctrl+Alt+D toggles the dashboard too (handy if the line is ever hidden)
//   * everything is drawn on the CPU (tiny-skia + fontdue): no GPU required
//
// Build with `cargo build --release`; debug builds of the CPU renderer are many times slower.
//
// A log file (taskbar_media.log) is written next to the exe (or in %TEMP%).
// ============================================================================
#![windows_subsystem = "windows"]
#![allow(dead_code)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Write;
use std::mem;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use fontdue::{Font, FontSettings};
use tiny_skia::{Color, FillRule, FilterQuality, LineCap, LineJoin, Mask, Paint, Path, PathBuilder, Pixmap, PixmapPaint, Stroke, Transform};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::{
    DwmFlush, DwmGetWindowAttribute, DwmQueryThumbnailSourceSize, DwmRegisterThumbnail, DwmUnregisterThumbnail, DwmUpdateThumbnailProperties,
    DWMWA_CLOAKED, DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
use windows_sys::Win32::System::SystemInformation::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{SHGetFileInfoW, SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

// ----------------------------------------------------------------------------
// CONFIGURATION (same names/values as the Python script)
// ----------------------------------------------------------------------------
const POSITION_RIGHT: bool = true; // true = right side of taskbar near tray, false = left side
const OFFSET_X: f32 = 10.0;
const OFFSET_Y: f32 = 5.0;
const V_MARGIN: f32 = 8.0;
const EXTRA_HEIGHT: i32 = 3;

const NUM_BARS: usize = 12;
const BAR_WIDTH: f32 = 3.0;
const BAR_GAP: f32 = 2.0;
const BAR_HEIGHT: f32 = 15.0;

const SMOOTHNESS: f32 = 75.0;
const SENSITIVITY: f32 = 55.0;
const AUTO_GAIN: bool = true;
const AUTO_GAIN_HALF_LIFE: f32 = 3.0;
const MIN_PEAK: f32 = 2e-3;
const NOISE_GATE: f32 = 1e-3;

const HIDE_IDLE_AFTER: f64 = 5.0;
const PEEK_SECONDS: f64 = 5.0;
const PEEK_SHOW_PAUSED_TITLE: bool = true;
const MAX_TEXT_WIDTH: f32 = 215.0;
const FREQ_MIN: f32 = 1000.0;
const FREQ_MAX: f32 = 10000.0;
const OWNER_TRICK: bool = true;
const PAD: f32 = 8.0;

const IDLE_TICK_MS: u32 = 200;
const POPUP_TICK_MS: u32 = 100;
const MEDIA_POLL_ACTIVE: f64 = 1.0;
const MEDIA_POLL_IDLE: f64 = 2.0;
const DEVICE_CHECK_SECONDS: f64 = 4.0;
const BLOCK: usize = 4096; // FFT size: long enough to resolve bass
const HOP: usize = 512; // a new spectrum every HOP samples (~94 per second, so 60 fps stays smooth)
const SILENCE: f32 = 1e-6; // blocks quieter than this skip the FFT entirely

/// Logo shown whenever the current track has no artwork (the file sits next to main.rs).
const LOGO_PNG: &[u8] = include_bytes!("logo.png");

// dashboard
const DASH_ENABLED: bool = true;
const DASH_DWELL: Duration = Duration::from_millis(600); // hold on the bottom line to open
const DASH_LINE_W: f32 = 120.0;
const DASH_HOT_W: f32 = 240.0;
const DOCK_H: f32 = 10.0;
const PREVIEW_DELAY: Duration = Duration::from_millis(400);
const SHOW_HOSTNAME: bool = false; // show the PC name (e.g. DESKTOP-XXXX) on the profile card
const INTRO_TOTAL: f32 = 0.10 + 5.0 * 0.075 + 0.45; // seconds until every widget has slid in
const CLOSE_T: f32 = 0.34; // seconds the closing animation takes
const BRAND: Rgba = [111, 168, 220, 255]; // logo colour
const WEATHER_LAT: f64 = 23.8103; // <-- set to your city's latitude
const WEATHER_LON: f64 = 90.4125; // <-- set to your city's longitude
const WEATHER_FAHRENHEIT: bool = false;
const WEATHER_REFRESH: Duration = Duration::from_secs(1200);

// ----------------------------------------------------------------------------
// PALETTE
// ----------------------------------------------------------------------------
type Rgba = [u8; 4];
const P_BG: Rgba = [24, 24, 27, 255]; // BACKGROUND #18181b
const P_BORDER: Rgba = [63, 63, 66, 255]; // BORDER #3f3f42
const P_FG: Rgba = [229, 231, 235, 255]; // TEXT_COLOR #e5e7eb
const P_SUB: Rgba = [156, 163, 175, 255]; // #9ca3af
const P_TRACK: Rgba = [39, 39, 42, 255]; // #27272a
const P_WHITE: Rgba = [255, 255, 255, 255];
const HIT: Rgba = [0, 0, 0, 4]; // near-invisible fill that still receives the mouse

const D_BG: Rgba = [10, 17, 28, 255];
const D_CARD: Rgba = [18, 28, 45, 255];
const D_BORDER: Rgba = [30, 42, 63, 255];
const D_DIM: Rgba = [163, 174, 194, 255];
const D_MUTED: Rgba = [125, 138, 160, 255];

// timers / messages
const ID_TICK: usize = 1;
const ID_TOP: usize = 2;
const ID_TOP2: usize = 3;
const ID_DWELL: usize = 4;
const ID_ANIM: usize = 5;
const ID_FRAME: usize = 6;
const ID_PREVIEW: usize = 7;
const ID_PHIDE: usize = 8;
const WM_APP_OUTSIDE: u32 = WM_APP + 1; // wParam = popup index (0 media popup, 1 quit popup, 2 dashboard)
const WM_APP_TOP: u32 = WM_APP + 2; // foreground window changed
const WM_APP_AUDIO: u32 = WM_APP + 5; // audio started after silence: wake the pill's timer
const HOTKEY_ID: i32 = 1;

// <<PORTABLE-BEGIN settings>>
// ----------------------------------------------------------------------------
// SETTINGS (edited live in the dashboard's Settings tab, saved to taskbar_media.ini)
// ----------------------------------------------------------------------------
static THEMES: [(&str, Rgba, Rgba); 7] = [
    ("Windows", [147, 153, 178, 255], [190, 195, 214, 255]), // real colours come from the system accent
    ("Aurora", [56, 189, 248, 255], [167, 139, 250, 255]),
    ("Violet", [168, 85, 247, 255], [236, 72, 153, 255]),
    ("Sunset", [251, 146, 60, 255], [244, 63, 94, 255]),
    ("Mint", [52, 211, 153, 255], [56, 189, 248, 255]),
    ("Gold", [250, 204, 21, 255], [251, 113, 133, 255]),
    ("Mono", [226, 232, 240, 255], [148, 163, 184, 255]),
];

const NSET: usize = 21;
const S_THEME: usize = 0;
const S_RGB: usize = 1;
const S_RGB_SPEED: usize = 2;
const S_GAIN: usize = 3;
const S_SENS: usize = 4;
const S_SMOOTH: usize = 5;
const S_PUNCH: usize = 6;
const S_PILL_STYLE: usize = 7;
const S_PILL_PEAKS: usize = 8;
const S_PILL_H: usize = 9;
const S_PILL_HIDE: usize = 10;
const S_RING_STYLE: usize = 11;
const S_RING_BARS: usize = 12;
const S_RING_GLOW: usize = 13;
const S_RING_PEAKS: usize = 14;
const S_RING_LEN: usize = 15;
const S_TILT: usize = 16;
const S_PILL_ON: usize = 17;
const S_FPS: usize = 18;
const S_STARTUP: usize = 19;
const S_ADAPT: usize = 20;
const S_KEYS: [&str; NSET] =
    ["theme", "rgb", "rgb_speed", "level_mode", "sensitivity", "smoothness", "punch", "pill_style", "pill_peaks", "pill_height", "pill_hide", "ring_style", "ring_bars", "ring_glow", "ring_peaks", "ring_length", "tilt", "pill_on", "fps", "startup", "adaptive_bg"];
const S_DEFAULT: [i32; NSET] = [0, 0, 4, 2, 55, 75, 55, 0, 1, 15, 5, 0, 1, 1, 1, 100, 50, 1, 0, 0, 1];

#[derive(Clone, Copy)]
enum Kind {
    Slider { min: i32, max: i32, step: i32 },
    Toggle,
    Choice(&'static [&'static str]),
}

struct Ctl {
    id: usize,
    label: &'static str,
    kind: Kind,
    unit: &'static str,
}

static CTLS: [Ctl; 20] = [
    Ctl { id: S_GAIN, label: "Level mode", kind: Kind::Choice(&["Auto", "Absolute", "Balanced"]), unit: "" },
    Ctl { id: S_SENS, label: "Sensitivity", kind: Kind::Slider { min: 20, max: 100, step: 5 }, unit: "%" },
    Ctl { id: S_SMOOTH, label: "Smoothness", kind: Kind::Slider { min: 0, max: 95, step: 5 }, unit: "%" },
    Ctl { id: S_TILT, label: "Bass / treble", kind: Kind::Slider { min: 0, max: 100, step: 5 }, unit: "" },
    Ctl { id: S_PUNCH, label: "Punch", kind: Kind::Slider { min: 30, max: 100, step: 5 }, unit: "%" },
    Ctl { id: S_FPS, label: "Frame rate", kind: Kind::Choice(&["60 fps", "30 fps"]), unit: "" },
    Ctl { id: S_STARTUP, label: "Start with Windows", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_RGB, label: "RGB visualizers", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_ADAPT, label: "Adaptive background", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_RGB_SPEED, label: "RGB speed", kind: Kind::Slider { min: 1, max: 10, step: 1 }, unit: "" },
    Ctl { id: S_PILL_ON, label: "Show pill", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_PILL_STYLE, label: "Bar style", kind: Kind::Choice(&["Bars", "Mirror"]), unit: "" },
    Ctl { id: S_PILL_PEAKS, label: "Peak caps", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_PILL_H, label: "Bar height", kind: Kind::Slider { min: 8, max: 22, step: 1 }, unit: " px" },
    Ctl { id: S_PILL_HIDE, label: "Hide when silent", kind: Kind::Slider { min: 2, max: 30, step: 1 }, unit: " s" },
    Ctl { id: S_RING_STYLE, label: "Style", kind: Kind::Choice(&["Capsules", "Dots"]), unit: "" },
    Ctl { id: S_RING_BARS, label: "Bars", kind: Kind::Choice(&["32", "48", "72", "96"]), unit: "" },
    Ctl { id: S_RING_GLOW, label: "Glow", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_RING_PEAKS, label: "Peak dots", kind: Kind::Toggle, unit: "" },
    Ctl { id: S_RING_LEN, label: "Length", kind: Kind::Slider { min: 50, max: 100, step: 5 }, unit: "%" },
];

#[derive(Clone, PartialEq)]
struct Settings {
    v: [i32; NSET],
}

fn settings_path() -> PathBuf {
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            return d.join("taskbar_media.ini");
        }
    }
    std::env::temp_dir().join("taskbar_media.ini")
}

impl Settings {
    fn new() -> Settings {
        Settings { v: S_DEFAULT }
    }

    fn clamp(&mut self) {
        for c in CTLS.iter() {
            let v = self.v[c.id];
            self.v[c.id] = match c.kind {
                Kind::Slider { min, max, .. } => v.clamp(min, max),
                Kind::Toggle => v.clamp(0, 1),
                Kind::Choice(o) => v.clamp(0, o.len() as i32 - 1),
            };
        }
        self.v[S_THEME] = self.v[S_THEME].clamp(0, THEMES.len() as i32 - 1);
    }

    fn parse(text: &str) -> Settings {
        let mut s = Settings::new();
        for line in text.lines() {
            if let Some((k, val)) = line.split_once('=') {
                if let (Some(i), Ok(n)) = (S_KEYS.iter().position(|x| *x == k.trim()), val.trim().parse::<i32>()) {
                    s.v[i] = n;
                }
            }
        }
        s.clamp();
        s
    }

    fn load() -> Settings {
        match std::fs::read_to_string(settings_path()) {
            Ok(t) => Settings::parse(&t),
            Err(_) => Settings::new(),
        }
    }

    fn to_text(&self) -> String {
        let mut t = String::new();
        for i in 0..NSET {
            t.push_str(&format!("{}={}\n", S_KEYS[i], self.v[i]));
        }
        t
    }

    fn save(&self) {
        if let Err(e) = std::fs::write(settings_path(), self.to_text()) {
            log(&format!("could not save settings: {}", e));
        }
    }
}

/// (pill accent, pill accent 2, dashboard accent, dashboard accent 2) for the chosen theme.
fn theme_colors(s: &Settings, win: Rgba) -> (Rgba, Rgba, Rgba, Rgba) {
    let th = s.v[S_THEME].clamp(0, THEMES.len() as i32 - 1) as usize;
    if th == 0 {
        let d = readable_accent(win);
        (win, mix(win, P_WHITE, 0.45), d, mix(d, P_WHITE, 0.30))
    } else {
        let (_, c1, c2) = THEMES[th];
        (c1, c2, c1, c2)
    }
}

/// Per-tick smoothing factors (rise, fall) for a smoothness percentage at `fps` ticks per second.
fn smooth_rates(smooth: i32, fps: u32) -> (f32, f32) {
    let k = smooth as f32 / 100.0;
    let r = 60.0 / fps.max(1) as f32;
    (1.0 - (0.7 * k).powf(r), (0.70 + 0.30 * k).powf(r))
}

// the audio thread reads these (lock-free); the UI thread writes them when a setting changes
static A_MODE: AtomicU32 = AtomicU32::new(2);
static A_SENS: AtomicU32 = AtomicU32::new(0x3F8C_CCCD); // 1.1
static A_GAMMA: AtomicU32 = AtomicU32::new(0x3F0C_CCCD); // 0.55
static A_TILT: AtomicU32 = AtomicU32::new(50);
static VIS_FPS: AtomicU32 = AtomicU32::new(60);

/// Frame rate of both visualizers (the Frame rate setting).
fn vis_fps() -> u32 {
    VIS_FPS.load(Ordering::Relaxed).clamp(15, 144)
}

fn set_audio_params(s: &Settings) {
    A_MODE.store(s.v[S_GAIN] as u32, Ordering::Relaxed);
    A_SENS.store((s.v[S_SENS] as f32 / 50.0).to_bits(), Ordering::Relaxed);
    A_GAMMA.store((s.v[S_PUNCH] as f32 / 100.0).to_bits(), Ordering::Relaxed);
    A_TILT.store(s.v[S_TILT] as u32, Ordering::Relaxed);
    VIS_FPS.store(if s.v[S_FPS] == 1 { 30 } else { 60 }, Ordering::Relaxed);
}

const BAND_LO: f32 = 40.0; // lowest frequency shown (bass)
const BAND_HI: f32 = 14000.0; // highest frequency shown
const ABS_REF: f32 = 0.1; // band level that fills a bar in Absolute mode
const BASE_EQ: [f32; NUM_BARS] = [1.0, 1.0, 1.05, 1.1, 1.2, 1.3, 1.5, 1.7, 2.0, 2.4, 2.9, 3.5];

/// FFT bin ranges for each bar, log-spaced from bass (40 Hz) up to treble (14 kHz).
fn band_ranges(rate: f32) -> Vec<(usize, usize)> {
    let top = BAND_HI.min(rate / 2.0 - 1.0);
    let bin_hz = rate / BLOCK as f32;
    let nb = BLOCK / 2 + 1;
    let edge = |i: usize| BAND_LO * (top / BAND_LO).powf(i as f32 / NUM_BARS as f32);
    let mut ranges = Vec::with_capacity(NUM_BARS);
    let mut last_hi = 1usize;
    for i in 0..NUM_BARS {
        let lo = ((edge(i) / bin_hz).round() as usize).max(last_hi).min(nb - 1);
        let hi = ((edge(i + 1) / bin_hz).round() as usize).max(lo + 1).min(nb);
        ranges.push((lo, hi));
        last_hi = hi;
    }
    ranges
}

/// Per-bar gain: a gentle built-in tilt plus the user's bass/treble slider (0..100, 50 = neutral).
fn band_eq(tilt: i32) -> [f32; NUM_BARS] {
    let t = (tilt as f32 - 50.0) / 50.0;
    let mut eq = BASE_EQ;
    for (i, e) in eq.iter_mut().enumerate() {
        let pos = i as f32 / (NUM_BARS - 1) as f32 - 0.5;
        *e *= 2.0f32.powf(t * pos * 3.0);
    }
    eq
}

/// Band amplitude per bar from an FFT spectrum (energy of all bins in the bar's range).
fn band_levels(spec: &[rustfft::num_complex::Complex<f32>], norm: f32, ranges: &[(usize, usize)], eq: &[f32; NUM_BARS]) -> [f32; NUM_BARS] {
    let mut levels = [0f32; NUM_BARS];
    for (i, &(lo, hi)) in ranges.iter().enumerate().take(NUM_BARS) {
        let hi = hi.min(spec.len());
        let lo = lo.min(hi.saturating_sub(1));
        let mut e = 0.0f32;
        for k in lo..hi {
            e += spec[k].norm_sqr();
        }
        levels[i] = e.sqrt() / norm * eq[i];
    }
    levels
}

/// Turn per-bar levels into 0..1 bar heights.
/// mode 0 = auto gain, 1 = absolute (follows the real level), 2 = balanced (auto-gain shape scaled by the
/// real volume `rms`, so quiet music gives small bars). In modes 0 and 2 every bar also tracks its own
/// recent peak, so bass, vocals and high instruments each get a full-range reaction.
#[allow(clippy::too_many_arguments)]
fn shape_levels(levels: &[f32; NUM_BARS], frame_max: f32, rms: f32, peak: &mut f32, band: &mut [f32; NUM_BARS], decay: f32, mode: u32, sens: f32, gamma: f32) -> [f32; NUM_BARS] {
    let mut target = [0f32; NUM_BARS];
    if mode == 1 {
        for i in 0..NUM_BARS {
            target[i] = ((levels[i] / ABS_REF).powf(gamma) * sens).clamp(0.0, 1.0);
        }
        return target;
    }
    // instant attack, time-based release, floored at MIN_PEAK
    *peak = frame_max.max(*peak * decay).max(MIN_PEAK);
    for i in 0..NUM_BARS {
        band[i] = levels[i].max(band[i] * decay).max(MIN_PEAK * 0.5);
    }
    let vol = if mode == 2 {
        let v = ((20.0 * rms.max(1e-6).log10() + 52.0) / 38.0).clamp(0.0, 1.0);
        v * v * (3.0 - 2.0 * v)
    } else {
        1.0
    };
    for i in 0..NUM_BARS {
        let reference = (0.35 * *peak + 0.65 * band[i]).max(0.25 * *peak);
        target[i] = ((levels[i] / reference).powf(gamma) * vol * sens).clamp(0.0, 1.0);
    }
    target
}

fn hsv(h: f32, s: f32, v: f32) -> Rgba {
    let h6 = h.rem_euclid(1.0) * 6.0;
    let i = h6.floor() as i32;
    let f = h6 - i as f32;
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - s * f), v * (1.0 - s * (1.0 - f)));
    let (r, g, b) = match i % 6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    [(r * 255.0).round() as u8, (g * 255.0).round() as u8, (b * 255.0).round() as u8, 255]
}

/// Colours for a visualizer: a two-colour gradient, or a moving rainbow when `rgb` is on.
#[derive(Clone, Copy)]
struct VisPaint {
    c1: Rgba,
    c2: Rgba,
    rgb: bool,
    hue: f32,
}

impl VisPaint {
    /// Colour at position `t` (0..1) along the visualizer.
    fn at(&self, t: f32) -> Rgba {
        let t = t.clamp(0.0, 1.0);
        if self.rgb {
            hsv(self.hue + t * 0.55, 0.78, 1.0)
        } else {
            mix(self.c1, self.c2, t)
        }
    }
}

#[derive(Clone, Copy)]
struct RingCfg {
    n: usize,
    style: i32,
    glow: bool,
    peaks: bool,
    len: f32,
}

impl RingCfg {
    fn from(s: &Settings) -> RingCfg {
        RingCfg {
            n: [32, 48, 72, 96][s.v[S_RING_BARS].clamp(0, 3) as usize],
            style: s.v[S_RING_STYLE],
            glow: s.v[S_RING_GLOW] == 1,
            peaks: s.v[S_RING_PEAKS] == 1,
            len: s.v[S_RING_LEN] as f32 / 100.0,
        }
    }
}

// ---- settings tab layout (shared by drawing and mouse hit-testing) ----
const SET_TOP: f32 = 124.0;
const SET_ROW: f32 = 24.0;
const SET_COL_W: f32 = 330.0;
const SLIDER_LEN: f32 = 140.0;
const SET_PREVIEW: (f32, f32, f32) = (152.0, 368.0, 88.0); // live ring preview: x, y, size

struct SRow {
    ctl: Option<usize>, // index into CTLS; None = section title
    title: &'static str,
    x: f32,
    y: f32,
    w: f32,
}

fn ctl_index(id: usize) -> usize {
    CTLS.iter().position(|c| c.id == id).unwrap_or(0)
}

fn settings_rows() -> Vec<SRow> {
    let sections: [(usize, &'static str, &'static [usize]); 5] = [
        (0, "SOUND RESPONSE", &[S_GAIN, S_SENS, S_TILT, S_SMOOTH, S_PUNCH]),
        (0, "COLORS", &[S_RGB, S_RGB_SPEED, S_ADAPT]),
        (0, "GENERAL", &[S_FPS, S_STARTUP]),
        (1, "TASKBAR PILL", &[S_PILL_ON, S_PILL_STYLE, S_PILL_PEAKS, S_PILL_H, S_PILL_HIDE]),
        (1, "DASHBOARD RING", &[S_RING_STYLE, S_RING_BARS, S_RING_GLOW, S_RING_PEAKS, S_RING_LEN]),
    ];
    let mut ys = [SET_TOP; 2];
    let mut rows = Vec::new();
    for &(col, title, ids) in sections.iter() {
        let x = 33.0 + col as f32 * 362.0;
        rows.push(SRow { ctl: None, title, x, y: ys[col], w: SET_COL_W });
        ys[col] += 22.0;
        for &id in ids.iter() {
            rows.push(SRow { ctl: Some(ctl_index(id)), title: "", x, y: ys[col], w: SET_COL_W });
            ys[col] += SET_ROW;
        }
        ys[col] += 8.0;
    }
    rows
}

/// Clickable area of a control's widget (logical px, dashboard coordinates).
fn ctl_widget_rect(row: &SRow, kind: Kind) -> (f32, f32, f32, f32) {
    let x0 = row.x + row.w - 190.0;
    match kind {
        Kind::Slider { .. } => (x0 - 8.0, row.y + 1.0, SLIDER_LEN + 16.0, 24.0),
        Kind::Toggle => (row.x + row.w - 44.0, row.y + 1.0, 44.0, 24.0),
        Kind::Choice(_) => (x0 + 60.0, row.y + 1.0, 130.0, 24.0),
    }
}

/// "Quit" button in the settings tab (the pill's right-click quit popup is not available while the pill is off).
fn set_quit_rect() -> (f32, f32, f32, f32) {
    (655.0, 82.0, 72.0, 24.0)
}

/// "Reset" button: puts every setting back to its default.
fn set_reset_rect() -> (f32, f32, f32, f32) {
    (569.0, 82.0, 76.0, 24.0)
}

/// (x, y, radius) of colour-theme swatch `i`.
fn swatch_pos(i: usize) -> (f32, f32, f32) {
    (200.0 + i as f32 * 38.0, 94.0, 12.0)
}

fn draw_settings(cv: &mut Canvas, f: &mut Fonts, st: &Settings, acc: Rgba, win: Rgba) {
    cv.rrect(17.0, 67.0, 726.0, 396.0, 18.0, D_CARD);
    f.draw(cv, FontId::MonoB, 13.0, 33.0, 94.0, "Color theme", P_FG, Al::L);
    let sel = st.v[S_THEME].clamp(0, THEMES.len() as i32 - 1) as usize;
    for i in 0..THEMES.len() {
        let (cx, cy, r) = swatch_pos(i);
        let (c1, c2) = if i == 0 { (win, mix(win, P_WHITE, 0.45)) } else { (THEMES[i].1, THEMES[i].2) };
        if i == sel {
            cv.circle_stroke(cx, cy, r + 3.5, 1.8, P_WHITE);
        }
        cv.circle(cx, cy, r, c1);
        cv.circle(cx + r * 0.3, cy + r * 0.3, r * 0.5, c2);
    }
    f.draw(cv, FontId::Mono, 12.0, 460.0, 94.0, THEMES[sel].0, acc, Al::L);
    let q = set_quit_rect();
    cv.rrect(q.0, q.1, q.2, q.3, 8.0, [239, 68, 68, 40]);
    f.draw(cv, FontId::Mono, 12.0, q.0 + q.2 / 2.0, q.1 + q.3 / 2.0, "Quit", [252, 165, 165, 255], Al::C);
    let r = set_reset_rect();
    cv.rrect(r.0, r.1, r.2, r.3, 8.0, [255, 255, 255, 20]);
    f.draw(cv, FontId::Mono, 12.0, r.0 + r.2 / 2.0, r.1 + r.3 / 2.0, "Reset", P_FG, Al::C);
    cv.line(33.0, 116.0, 727.0, 116.0, 1.0, [255, 255, 255, 18]);
    for row in settings_rows() {
        let ci = match row.ctl {
            Some(ci) => ci,
            None => {
                f.draw(cv, FontId::MonoB, 11.0, row.x, row.y + 12.0, row.title, acc, Al::L);
                continue;
            }
        };
        let c = &CTLS[ci];
        let v = st.v[c.id];
        let yc = row.y + 13.0;
        f.draw(cv, FontId::Mono, 12.0, row.x, yc, c.label, P_FG, Al::L);
        let x0 = row.x + row.w - 190.0;
        match c.kind {
            Kind::Slider { min, max, .. } => {
                let frac = (v - min) as f32 / (max - min) as f32;
                cv.rrect(x0, yc - 2.0, SLIDER_LEN, 4.0, 2.0, P_TRACK);
                cv.rrect(x0, yc - 2.0, (SLIDER_LEN * frac).max(4.0), 4.0, 2.0, acc);
                cv.circle(x0 + SLIDER_LEN * frac, yc, 6.0, P_WHITE);
                f.draw(cv, FontId::Mono, 11.0, row.x + row.w, yc, &format!("{}{}", v, c.unit), D_DIM, Al::R);
            }
            Kind::Toggle => {
                let on = v == 1;
                let (tx, ty) = (row.x + row.w - 38.0, yc - 9.0);
                cv.rrect(tx, ty, 38.0, 18.0, 9.0, if on { acc } else { [255, 255, 255, 34] });
                cv.circle(tx + if on { 28.0 } else { 10.0 }, yc, 7.0, P_WHITE);
            }
            Kind::Choice(opts) => {
                let bx = x0 + 60.0;
                cv.rrect(bx, row.y + 2.0, 130.0, 22.0, 8.0, [255, 255, 255, 15]);
                let name = opts.get(v as usize).copied().unwrap_or("");
                f.draw(cv, FontId::Mono, 12.0, bx + 65.0, yc, name, P_FG, Al::C);
            }
        }
    }
}
// <<PORTABLE-END>>

// <<PORTABLE-BEGIN adapt>>
// ---- adaptive media background: colours from the album art ----
fn rgb_to_hsv(r: f32, g: f32, b: f32) -> (f32, f32, f32) {
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let d = mx - mn;
    let h = if d <= 1e-6 {
        0.0
    } else if mx == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if mx == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } / 6.0;
    (h, if mx <= 1e-6 { 0.0 } else { d / mx }, mx)
}

/// Two accent colours for a cover image (straight RGBA): the most dominant vivid hue, and a second,
/// clearly different one when the cover has it. Colours are lifted so they glow on a dark card.
fn art_palette(rgba: &[u8], w: u32, h: u32) -> Option<[Rgba; 2]> {
    if w == 0 || h == 0 || rgba.len() < (w * h * 4) as usize {
        return None;
    }
    let step = ((w.max(h) / 40).max(1)) as usize;
    let mut bins = [[0.0f32; 4]; 12]; // weight, r, g, b
    let mut avg = [0.0f32; 3];
    let mut n = 0.0f32;
    for y in (0..h as usize).step_by(step) {
        for x in (0..w as usize).step_by(step) {
            let i = (y * w as usize + x) * 4;
            if rgba[i + 3] < 128 {
                continue;
            }
            let (r, g, b) = (rgba[i] as f32 / 255.0, rgba[i + 1] as f32 / 255.0, rgba[i + 2] as f32 / 255.0);
            let (hh, s, v) = rgb_to_hsv(r, g, b);
            avg[0] += r;
            avg[1] += g;
            avg[2] += b;
            n += 1.0;
            let wt = s * s * v;
            let bi = ((hh * 12.0) as usize).min(11);
            bins[bi][0] += wt;
            bins[bi][1] += r * wt;
            bins[bi][2] += g * wt;
            bins[bi][3] += b * wt;
        }
    }
    if n < 1.0 {
        return None;
    }
    let total: f32 = bins.iter().map(|b| b[0]).sum();
    let lift = |r: f32, g: f32, b: f32| -> Rgba {
        let (h, s, v) = rgb_to_hsv(r, g, b);
        hsv(h, s.clamp(0.45, 0.95), v.clamp(0.6, 0.95))
    };
    if total < 0.5 {
        // (almost) grey cover: a soft, cool tint from its brightness
        let l = (avg[0] + avg[1] + avg[2]) / (3.0 * n);
        let c = hsv(0.6, 0.22, 0.5 + 0.25 * l);
        return Some([c, c]);
    }
    let mut order: Vec<usize> = (0..12).filter(|&i| bins[i][0] > 0.0).collect();
    order.sort_by(|&a, &b| bins[b][0].partial_cmp(&bins[a][0]).unwrap_or(std::cmp::Ordering::Equal));
    let first = order[0];
    let col = |i: usize| lift(bins[i][1] / bins[i][0], bins[i][2] / bins[i][0], bins[i][3] / bins[i][0]);
    let c1 = col(first);
    let second = order.iter().skip(1).copied().find(|&i| {
        let d = (i as i32 - first as i32).rem_euclid(12);
        d.min(12 - d) >= 2 && bins[i][0] >= bins[first][0] * 0.2
    });
    let c2 = match second {
        Some(i) => col(i),
        None => {
            let (h, s, v) = rgb_to_hsv(c1[0] as f32 / 255.0, c1[1] as f32 / 255.0, c1[2] as f32 / 255.0);
            hsv(h + 0.05, s, v)
        }
    };
    Some([c1, c2])
}

/// Soft colour glows behind a media card, clipped to its rounded shape.
fn draw_adaptive_bg(cv: &mut Canvas, card: (f32, f32, f32, f32), r: f32, art_c: (f32, f32), cols: &[Rgba; 2]) {
    let (x, y, w, h) = card;
    cv.glow(card, r, art_c.0, art_c.1, h * 0.95, cols[0], 0.50);
    cv.glow(card, r, x + w * 0.92, y + h * 0.95, w * 0.55, cols[1], 0.30);
    cv.glow(card, r, x + w * 0.72, y + h * 0.02, w * 0.38, cols[0], 0.16);
}
// <<PORTABLE-END>>

// <<PORTABLE-BEGIN lyrics>>
// ---- lyrics: LRC parsing, title clean-up, drawing ----
#[derive(Clone)]
struct LyLine {
    t: f64, // seconds; -1 for plain (unsynced) lyrics
    text: String,
}

#[derive(Clone, Copy, PartialEq)]
enum LyStatus {
    Idle,
    Loading,
    Synced,
    Plain,
    NotFound,
    Failed,
}

fn ly_parse_ts(tag: &str) -> Option<f64> {
    let (m, s) = tag.split_once(':')?;
    let m: f64 = m.trim().parse().ok()?;
    let s: f64 = s.trim().parse().ok()?;
    Some(m * 60.0 + s)
}

/// "[01:23.45] some words" lines (a line may carry several time stamps); tags like [ar:..] are skipped.
fn parse_lrc(src: &str) -> Vec<LyLine> {
    let mut out: Vec<LyLine> = Vec::new();
    for raw in src.lines() {
        let mut rest = raw.trim();
        let mut times: Vec<f64> = Vec::new();
        while rest.starts_with('[') {
            match rest.find(']') {
                Some(end) => match ly_parse_ts(&rest[1..end]) {
                    Some(t) => {
                        times.push(t);
                        rest = rest[end + 1..].trim_start();
                    }
                    None => break,
                },
                None => break,
            }
        }
        let text = rest.trim().to_string();
        for t in times {
            out.push(LyLine { t, text: text.clone() });
        }
    }
    out.sort_by(|a, b| a.t.partial_cmp(&b.t).unwrap_or(std::cmp::Ordering::Equal));
    out
}

const LY_NOISE: [&str; 18] = ["feat", "ft", "remaster", "official", "video", "audio", "lyric", "live", "version", "explicit", "mono", "stereo", "visuali", "hd", "hq", "mv", "edit", "soundtrack"];

fn ly_noisy(s: &str) -> bool {
    s.to_lowercase().split(|c: char| !c.is_alphanumeric()).any(|w| !w.is_empty() && LY_NOISE.iter().any(|k| w.starts_with(k)))
}

/// Drops "(feat. X)", "[Official Video]", " - Remastered 2011" and similar from a title.
fn ly_clean_title(t: &str) -> String {
    let chars: Vec<char> = t.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '(' || c == '[' {
            let close = if c == '(' { ')' } else { ']' };
            if let Some(j) = chars[i + 1..].iter().position(|&x| x == close) {
                let inner: String = chars[i + 1..i + 1 + j].iter().collect();
                if ly_noisy(&inner) {
                    i += j + 2;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    let mut s = out.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(p) = s.find(" - ") {
        if ly_noisy(&s[p + 3..]) {
            s.truncate(p);
        }
    }
    s.trim().to_string()
}

/// The artist as given, then just the first one of "A, B & C".
fn ly_artists(a: &str) -> Vec<String> {
    let base = a.trim().trim_end_matches(" - Topic").trim().to_string();
    let mut v: Vec<String> = Vec::new();
    if !base.is_empty() {
        v.push(base.clone());
        let first = base.split(|c| c == ',' || c == '&' || c == ';').next().unwrap_or("").trim().to_string();
        let first = first.split(" feat").next().unwrap_or("").trim().to_string();
        if !first.is_empty() && first != base {
            v.push(first);
        }
    }
    v
}

fn url_enc(s: &str) -> String {
    let mut o = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            o.push(b as char);
        } else {
            o.push_str(&format!("%{:02X}", b));
        }
    }
    o
}

/// Greedy word wrap to at most two lines (the second one is shortened if needed).
fn ly_wrap(f: &Fonts, s: f32, id: FontId, size: f32, text: &str, max_w: f32) -> Vec<String> {
    if f.width(s, id, size, text) <= max_w {
        return vec![text.to_string()];
    }
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    for word in text.split_whitespace() {
        let cand = if cur.is_empty() { word.to_string() } else { format!("{} {}", cur, word) };
        if cur.is_empty() || f.width(s, id, size, &cand) <= max_w {
            cur = cand;
        } else {
            out.push(std::mem::take(&mut cur));
            cur = word.to_string();
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.len() > 2 {
        let rest = out[1..].join(" ");
        out.truncate(1);
        out.push(rest);
    }
    out.into_iter().map(|l| f.elide(s, id, size, &l, max_w)).collect()
}

const LY_PITCH: f32 = 46.0;

/// The lyric lines around `scroll` (a fractional line index); the line nearest the middle is the bright one.
fn draw_lyrics(cv: &mut Canvas, f: &mut Fonts, region: (f32, f32, f32, f32), status: LyStatus, lines: &[LyLine], scroll: f32, acc: Rgba) {
    let (x, y, w, h) = region;
    cv.set_clip(x, y, w, h);
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let msg = match status {
        LyStatus::Idle => Some("Play a song to see its lyrics"),
        LyStatus::Loading => Some("Looking for lyrics\u{2026}"),
        LyStatus::NotFound => Some("No lyrics found for this song"),
        LyStatus::Failed => Some("Couldn't reach the lyrics service"),
        _ => None,
    };
    if let Some(m) = msg {
        f.draw(cv, FontId::Mono, 13.0, cx, cy, m, D_DIM, Al::C);
        cv.clear_clip();
        return;
    }
    let n = lines.len() as i32;
    let synced = status == LyStatus::Synced;
    let first = (scroll.floor() as i32 - 4).max(0);
    let last = (scroll.ceil() as i32 + 4).min(n - 1);
    for i in first..=last {
        let d = i as f32 - scroll;
        let yc = cy + d * LY_PITCH;
        if yc < y - 30.0 || yc > y + h + 30.0 {
            continue;
        }
        let k = if synced { (1.0 - d.abs()).clamp(0.0, 1.0) } else { 0.0 };
        let size = 15.0 + 3.0 * k;
        let id = if k > 0.5 { FontId::MonoB } else { FontId::Mono };
        let fade = (1.0 - d.abs() * 0.2).clamp(0.1, 1.0);
        let alpha = if synced { 255.0 * (0.42 * fade + 0.58 * k) } else { 215.0 * fade };
        let col = with_alpha(mix(P_FG, P_WHITE, k), alpha as u8);
        let text = lines[i as usize].text.trim();
        let text = if text.is_empty() { "\u{b7}  \u{b7}  \u{b7}" } else { text };
        let subs = ly_wrap(f, cv.s, id, size, text, w - 10.0);
        let nsub = subs.len() as f32;
        for (j, sub) in subs.iter().enumerate() {
            f.draw(cv, id, size, cx, yc + (j as f32 - (nsub - 1.0) / 2.0) * (size + 5.0), sub, col, Al::C);
        }
    }
    let _ = acc;
    cv.clear_clip();
}
// <<PORTABLE-END>>

// ----------------------------------------------------------------------------
// LYRICS (Windows side): LRCLIB lookups, cache and state shared with the dashboard
// ----------------------------------------------------------------------------
struct LyState {
    key: String,
    status: LyStatus,
    lines: Arc<Vec<LyLine>>,
}

static LY_ON: AtomicBool = AtomicBool::new(false);
static LY_VER: AtomicU32 = AtomicU32::new(0);

fn ly_on() -> bool {
    LY_ON.load(Ordering::Relaxed)
}

fn ly_state() -> &'static Mutex<LyState> {
    static S: OnceLock<Mutex<LyState>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(LyState { key: String::new(), status: LyStatus::Idle, lines: Arc::new(Vec::new()) }))
}

fn ly_cache() -> &'static Mutex<HashMap<String, (LyStatus, Arc<Vec<LyLine>>)>> {
    static C: OnceLock<Mutex<HashMap<String, (LyStatus, Arc<Vec<LyLine>>)>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

fn ly_snapshot() -> (LyStatus, Arc<Vec<LyLine>>) {
    match ly_state().lock() {
        Ok(g) => (g.status, g.lines.clone()),
        Err(e) => {
            let g = e.into_inner();
            (g.status, g.lines.clone())
        }
    }
}

/// Forgets what is shown so the next look-up starts fresh (used when the Lyrics button is switched on).
fn ly_reset() {
    if let Ok(mut g) = ly_state().lock() {
        g.key.clear();
        g.status = LyStatus::Idle;
        g.lines = Arc::new(Vec::new());
    }
    LY_VER.fetch_add(1, Ordering::Relaxed);
}

fn ly_get_json(agent: &ureq::Agent, url: &str) -> Result<Option<serde_json::Value>, String> {
    match agent.get(url).set("User-Agent", "taskbar_media (personal desktop widget)").timeout(Duration::from_secs(8)).call() {
        Ok(r) => r.into_json::<serde_json::Value>().map(Some).map_err(|e| e.to_string()),
        Err(ureq::Error::Status(_, _)) => Ok(None), // 404: not in the database
        Err(e) => Err(e.to_string()),
    }
}

fn ly_from_json(v: &serde_json::Value) -> Option<(LyStatus, Vec<LyLine>)> {
    if let Some(s) = v["syncedLyrics"].as_str() {
        let l = parse_lrc(s);
        if !l.is_empty() {
            return Some((LyStatus::Synced, l));
        }
    }
    if let Some(s) = v["plainLyrics"].as_str() {
        let l: Vec<LyLine> = s.lines().map(|t| LyLine { t: -1.0, text: t.trim().to_string() }).collect();
        if l.iter().any(|x| !x.text.is_empty()) {
            return Some((LyStatus::Plain, l));
        }
    }
    None
}

/// Best entry of a search result: synced beats plain, and the length must be close to the song's.
fn ly_pick(arr: &serde_json::Value, dur: f64) -> Option<(LyStatus, Vec<LyLine>)> {
    let list = arr.as_array()?;
    let mut best: Option<(f64, (LyStatus, Vec<LyLine>))> = None;
    for e in list {
        if let Some(r) = ly_from_json(e) {
            let d = e["duration"].as_f64().unwrap_or(0.0);
            let diff = if dur > 0.0 && d > 0.0 { (d - dur).abs() } else { 0.0 };
            if dur > 0.0 && diff > 8.0 {
                continue;
            }
            let score = diff + if r.0 == LyStatus::Plain { 100.0 } else { 0.0 };
            if best.as_ref().map_or(true, |b| score < b.0) {
                best = Some((score, r));
            }
        }
    }
    best.map(|b| b.1)
}

fn ly_fetch(title: &str, artist: &str, dur: f64) -> Result<(LyStatus, Vec<LyLine>), String> {
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    let agent = ureq::AgentBuilder::new().tls_connector(Arc::new(tls)).build();
    let t = ly_clean_title(title);
    let artists = ly_artists(artist);
    let mut pairs: Vec<(String, String)> = artists.iter().map(|a| (t.clone(), a.clone())).collect();
    if let Some((lhs, rhs)) = t.split_once(" - ") {
        // YouTube style "Artist - Title"
        pairs.push((rhs.trim().to_string(), lhs.trim().to_string()));
    }
    let d = dur.round() as i64;
    for (tt, aa) in pairs.iter() {
        let mut url = format!("https://lrclib.net/api/get?track_name={}&artist_name={}", url_enc(tt), url_enc(aa));
        if d > 0 {
            url.push_str(&format!("&duration={}", d));
        }
        if let Some(v) = ly_get_json(&agent, &url)? {
            if let Some(r) = ly_from_json(&v) {
                return Ok(r);
            }
        }
        let url = format!("https://lrclib.net/api/search?track_name={}&artist_name={}", url_enc(tt), url_enc(aa));
        if let Some(v) = ly_get_json(&agent, &url)? {
            if let Some(r) = ly_pick(&v, dur) {
                return Ok(r);
            }
        }
    }
    let q = format!("{} {}", t, artists.first().cloned().unwrap_or_default());
    let url = format!("https://lrclib.net/api/search?q={}", url_enc(q.trim()));
    if let Some(v) = ly_get_json(&agent, &url)? {
        if let Some(r) = ly_pick(&v, dur) {
            return Ok(r);
        }
    }
    Ok((LyStatus::NotFound, Vec::new()))
}

/// Makes sure lyrics for the current song are loaded or being fetched.
fn ly_ensure(st: &MediaState) {
    let key = if st.title.is_empty() { String::new() } else { format!("{}\u{1}{}\u{1}{}", st.title, st.artist, st.duration.round() as i64) };
    if let Ok(g) = ly_state().lock() {
        if g.key == key && !key.is_empty() {
            return;
        }
        if key.is_empty() && g.status == LyStatus::Idle {
            return;
        }
    }
    let cached = ly_cache().lock().ok().and_then(|c| c.get(&key).cloned());
    if key.is_empty() || cached.is_some() {
        if let Ok(mut g) = ly_state().lock() {
            g.key = key;
            match cached {
                Some((s, l)) => {
                    g.status = s;
                    g.lines = l;
                }
                None => {
                    g.status = LyStatus::Idle;
                    g.lines = Arc::new(Vec::new());
                }
            }
        }
        LY_VER.fetch_add(1, Ordering::Relaxed);
        return;
    }
    if let Ok(mut g) = ly_state().lock() {
        g.key = key.clone();
        g.status = LyStatus::Loading;
        g.lines = Arc::new(Vec::new());
    }
    LY_VER.fetch_add(1, Ordering::Relaxed);
    let (title, artist, dur) = (st.title.clone(), st.artist.clone(), st.duration);
    std::thread::spawn(move || {
        let (status, lines) = match ly_fetch(&title, &artist, dur) {
            Ok(r) => r,
            Err(e) => {
                log(&format!("lyrics lookup failed: {}", e));
                (LyStatus::Failed, Vec::new())
            }
        };
        let lines = Arc::new(lines);
        if status != LyStatus::Failed {
            if let Ok(mut c) = ly_cache().lock() {
                if c.len() > 40 {
                    c.clear();
                }
                c.insert(key.clone(), (status, lines.clone()));
            }
        }
        if let Ok(mut g) = ly_state().lock() {
            if g.key == key {
                g.status = status;
                g.lines = lines;
            }
        }
        LY_VER.fetch_add(1, Ordering::Relaxed);
    });
}

/// "Lyrics" button (dashboard coordinates): top-right of the media card.
fn ly_btn_rect(big: bool) -> (f32, f32, f32, f32) {
    let l = media_layout(big);
    if big {
        (l.card.0 + l.card.2 - 24.0 - 76.0, l.card.1 + 16.0, 76.0, 26.0)
    } else {
        (l.card.0 + l.card.2 - 14.0 - 70.0, l.card.1 + 12.0, 70.0, 24.0)
    }
}

/// Where the lyric lines are drawn on the Media tab while lyrics are on.
fn ly_region() -> (f32, f32, f32, f32) {
    let l = media_layout(true);
    let top = l.card.1 + 84.0;
    (l.tx - 6.0, top, l.tw + 12.0, l.btn_y - 14.0 - top)
}

// <<PORTABLE-BEGIN bt>>
// ---- Bluetooth: data model and drawing (the Windows calls are further down) ----
#[derive(Clone, PartialEq)]
struct BtDev {
    addr: u64,
    name: String,
    connected: bool,
    audio: bool,
}

#[derive(Clone, PartialEq)]
struct BtState {
    radio: Option<bool>, // None = no Bluetooth adapter / unknown
    devs: Vec<BtDev>,
    busy: u64, // address being worked on; BT_BUSY_RADIO while the radio switches; 0 = idle
    loaded: bool, // false until the first scan has finished
}

const BT_BUSY_RADIO: u64 = u64::MAX;
const BT_ROWS: usize = 5;

impl BtState {
    fn new() -> BtState {
        BtState { radio: None, devs: Vec::new(), busy: 0, loaded: false }
    }
    fn connected(&self) -> Vec<&BtDev> {
        self.devs.iter().filter(|d| d.connected).collect()
    }
}

fn bt_trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('\u{2026}');
        t
    }
}

// profile-card chip (dashboard coordinates)
fn bt_chip_rect() -> (f32, f32, f32, f32) {
    (29.0, 322.0, 208.0, 38.0)
}
fn bt_chip_toggle_rect() -> (f32, f32, f32, f32) {
    (29.0 + 208.0 - 56.0, 322.0, 56.0, 38.0)
}

// full Bluetooth view (replaces the right-hand side of the dashboard tab)
fn bt_panel_rect() -> (f32, f32, f32, f32) {
    (261.0, 67.0, 482.0, 396.0)
}
fn bt_back_rect() -> (f32, f32, f32, f32) {
    (273.0, 79.0, 32.0, 32.0)
}
fn bt_refresh_rect() -> (f32, f32, f32, f32) {
    (609.0, 79.0, 32.0, 32.0)
}
fn bt_gear_rect() -> (f32, f32, f32, f32) {
    (649.0, 79.0, 32.0, 32.0)
}
fn bt_toggle_rect() -> (f32, f32, f32, f32) {
    (689.0, 79.0, 44.0, 32.0)
}
fn bt_row_rect(v: usize) -> (f32, f32, f32, f32) {
    (273.0, 152.0 + v as f32 * 58.0, 458.0, 52.0)
}
fn bt_act_rect(v: usize) -> (f32, f32, f32, f32) {
    let r = bt_row_rect(v);
    (r.0 + r.2 - 40.0 - 100.0, r.1 + 12.0, 92.0, 28.0)
}
fn bt_more_rect(v: usize) -> (f32, f32, f32, f32) {
    let r = bt_row_rect(v);
    (r.0 + r.2 - 40.0, r.1 + 12.0, 28.0, 28.0)
}
const BT_MENU_W: f32 = 176.0;
const BT_MENU_ITEM: f32 = 30.0;
/// Dropdown for the row at visible position `v`: opens below the row, or above for the lower rows.
fn bt_menu_rect(v: usize) -> (f32, f32, f32, f32) {
    let r = bt_row_rect(v);
    let h = BT_MENU_ITEM * 3.0 + 8.0;
    let y = if v >= 3 { r.1 + 8.0 - h } else { r.1 + r.3 - 6.0 };
    (r.0 + r.2 - 40.0 - BT_MENU_W + 28.0, y, BT_MENU_W, h)
}
fn bt_menu_item_rect(v: usize, k: usize) -> (f32, f32, f32, f32) {
    let m = bt_menu_rect(v);
    (m.0 + 4.0, m.1 + 4.0 + k as f32 * BT_MENU_ITEM, m.2 - 8.0, BT_MENU_ITEM)
}

fn bt_toggle(cv: &mut Canvas, x: f32, cy: f32, on: bool, acc: Rgba, dim: bool) {
    let a = if dim { 90 } else { 255 };
    cv.rrect(x, cy - 9.0, 34.0, 18.0, 9.0, if on { with_alpha(acc, a) } else { [255, 255, 255, 34] });
    cv.circle(x + if on { 25.0 } else { 9.0 }, cy, 7.0, with_alpha(P_WHITE, a));
}

fn bt_sub_text(st: &BtState) -> String {
    match st.radio {
        None => (if st.loaded { "Not available" } else { "Checking\u{2026}" }).to_string(),
        Some(false) => "Off".to_string(),
        Some(true) => {
            let c = st.connected();
            match c.len() {
                0 => "On \u{b7} not connected".to_string(),
                1 => bt_trunc(&c[0].name, 20),
                n => format!("{} +{}", bt_trunc(&c[0].name, 14), n - 1),
            }
        }
    }
}

/// Small Bluetooth chip with an on/off switch, drawn in the profile card.
fn draw_bt_chip(cv: &mut Canvas, f: &mut Fonts, st: &BtState, acc: Rgba) {
    let (x, y, w, h) = bt_chip_rect();
    let on = st.radio == Some(true);
    cv.rrect(x, y, w, h, 12.0, [255, 255, 255, 14]);
    let (cx, cy) = (x + 21.0, y + h / 2.0);
    cv.circle(cx, cy, 13.0, if on { with_alpha(acc, 55) } else { [255, 255, 255, 18] });
    f.draw(cv, FontId::Icons, 13.0, cx, cy, "\u{E702}", if on { acc } else { D_DIM }, Al::C);
    f.draw(cv, FontId::Mono, 12.0, x + 42.0, y + 14.0, "Bluetooth", P_FG, Al::L);
    let sub = if st.busy == BT_BUSY_RADIO { "Switching\u{2026}".to_string() } else { bt_sub_text(st) };
    f.draw(cv, FontId::Mono, 10.5, x + 42.0, y + 28.0, &sub, if on { acc } else { D_DIM }, Al::L);
    bt_toggle(cv, x + w - 46.0, y + h / 2.0, on, acc, st.radio.is_none());
}

fn draw_bt_button(cv: &mut Canvas, f: &mut Fonts, r: (f32, f32, f32, f32), glyph: &str, col: Rgba) {
    cv.rrect(r.0, r.1, r.2, r.3, r.3 / 2.0, [255, 255, 255, 15]);
    f.draw(cv, FontId::Icons, 13.0, r.0 + r.2 / 2.0, r.1 + r.3 / 2.0, glyph, col, Al::C);
}

/// The full Bluetooth view: header with switch, then the saved devices.
fn draw_bt_panel(cv: &mut Canvas, f: &mut Fonts, st: &BtState, menu: Option<usize>, scroll: usize, confirm: bool, acc: Rgba) {
    let (x, y, w, h) = bt_panel_rect();
    cv.rrect(x, y, w, h, 16.0, D_CARD);
    let on = st.radio == Some(true);
    draw_bt_button(cv, f, bt_back_rect(), "\u{E76B}", P_FG);
    f.draw(cv, FontId::MonoB, 15.0, x + 56.0, y + 21.0, "Bluetooth", P_FG, Al::L);
    let tw = f.width(cv.s, FontId::MonoB, 15.0, "Bluetooth");
    let (bx, by) = (x + 56.0 + tw + 10.0, y + 11.0);
    cv.rrect(bx, by, 34.0, 18.0, 9.0, if on { with_alpha(acc, 60) } else { [255, 255, 255, 22] });
    f.draw(cv, FontId::Mono, 10.5, bx + 17.0, by + 9.0, if on { "On" } else { "Off" }, if on { acc } else { D_DIM }, Al::C);
    let sub = match st.radio {
        None => "No Bluetooth adapter found".to_string(),
        Some(false) => "Turned off".to_string(),
        Some(true) if st.busy == BT_BUSY_RADIO => "Switching\u{2026}".to_string(),
        Some(true) => {
            let n = st.connected().len();
            if n == 0 { "Not connected to any device".to_string() } else { format!("{} connected", n) }
        }
    };
    f.draw(cv, FontId::Mono, 11.0, x + 56.0, y + 41.0, &sub, D_DIM, Al::L);
    draw_bt_button(cv, f, bt_refresh_rect(), "\u{E72C}", P_FG);
    draw_bt_button(cv, f, bt_gear_rect(), "\u{E713}", P_FG);
    let t = bt_toggle_rect();
    bt_toggle(cv, t.0 + 5.0, t.1 + t.3 / 2.0, on, acc, st.radio.is_none());
    cv.line(x + 12.0, y + 56.0, x + w - 12.0, y + 56.0, 1.0, [255, 255, 255, 18]);

    if st.radio.is_none() || !on {
        let msg = if st.radio.is_none() { "No Bluetooth adapter was found." } else { "Turn Bluetooth on to see and connect devices." };
        f.draw(cv, FontId::Mono, 13.0, x + w / 2.0, y + 200.0, msg, D_DIM, Al::C);
        return;
    }
    f.draw(cv, FontId::MonoB, 11.0, x + 12.0, y + 76.0, "SAVED DEVICES", acc, Al::L);
    f.draw(cv, FontId::Mono, 11.0, x + w - 12.0, y + 76.0, &format!("{} paired", st.devs.len()), D_DIM, Al::R);
    if st.devs.is_empty() {
        f.draw(cv, FontId::Mono, 13.0, x + w / 2.0, y + 200.0, "No paired devices yet.", D_DIM, Al::C);
        f.draw(cv, FontId::Mono, 11.0, x + w / 2.0, y + 222.0, "Use the gear button to pair one in Windows settings.", D_DIM, Al::C);
        return;
    }
    let shown = st.devs.len().saturating_sub(scroll).min(BT_ROWS);
    for v in 0..shown {
        let d = &st.devs[scroll + v];
        let r = bt_row_rect(v);
        let busy = st.busy == d.addr;
        cv.rrect(r.0, r.1, r.2, r.3, 12.0, [255, 255, 255, if menu == Some(v) { 24 } else { 12 }]);
        let (cx, cy) = (r.0 + 26.0, r.1 + r.3 / 2.0);
        cv.circle(cx, cy, 16.0, if d.connected { with_alpha(acc, 55) } else { [255, 255, 255, 18] });
        f.draw(cv, FontId::Icons, 14.0, cx, cy, if d.audio { "\u{E7F6}" } else { "\u{E772}" }, if d.connected { acc } else { D_DIM }, Al::C);
        f.draw(cv, FontId::MonoB, 13.0, r.0 + 52.0, r.1 + 20.0, &bt_trunc(&d.name, 22), P_FG, Al::L);
        let (txt, col) = if busy { ("Working\u{2026}", acc) } else if d.connected { ("Connected", acc) } else { ("Not connected", D_DIM) };
        f.draw(cv, FontId::Mono, 11.0, r.0 + 52.0, r.1 + 37.0, txt, col, Al::L);
        let a = bt_act_rect(v);
        let (label, fill, fg) = if d.connected { ("Disconnect", [255, 255, 255, 22], P_FG) } else { ("Connect", with_alpha(acc, 50), acc) };
        cv.rrect(a.0, a.1, a.2, a.3, 8.0, if busy { [255, 255, 255, 10] } else { fill });
        f.draw(cv, FontId::Mono, 11.0, a.0 + a.2 / 2.0, a.1 + a.3 / 2.0, if busy { "\u{2026}" } else { label }, fg, Al::C);
        draw_bt_button(cv, f, bt_more_rect(v), "\u{E712}", P_FG);
    }
    if st.devs.len() > BT_ROWS {
        let more = st.devs.len() - BT_ROWS;
        f.draw(cv, FontId::Mono, 10.5, x + w - 12.0, y + h - 8.0, &format!("scroll for {} more", more), D_DIM, Al::R);
    }
    if let Some(v) = menu.filter(|&v| v < shown) {
        let d = &st.devs[scroll + v];
        let m = bt_menu_rect(v);
        cv.rrect(m.0, m.1, m.2, m.3, 12.0, [32, 45, 70, 255]);
        cv.rrect_stroke(m.0, m.1, m.2, m.3, 12.0, 1.0, [255, 255, 255, 40]);
        let items = [(if d.connected { "Disconnect" } else { "Connect" }, P_FG), ("Rename\u{2026}", P_FG), (if confirm { "Click again to remove" } else { "Remove device" }, [252, 165, 165, 255])];
        for (k, (label, col)) in items.iter().enumerate() {
            let r = bt_menu_item_rect(v, k);
            if k == 2 && confirm {
                cv.rrect(r.0, r.1, r.2, r.3, 8.0, [239, 68, 68, 40]);
            }
            f.draw(cv, FontId::Mono, 12.0, r.0 + 10.0, r.1 + r.3 / 2.0, label, *col, Al::L);
        }
    }
}
// <<PORTABLE-END>>

// ----------------------------------------------------------------------------
// BLUETOOTH (Windows side): device list, connect / disconnect / rename / remove, radio switch
// ----------------------------------------------------------------------------
static BT: Mutex<BtState> = Mutex::new(BtState { radio: None, devs: Vec::new(), busy: 0, loaded: false });
static BT_VER: AtomicU32 = AtomicU32::new(0);
static BT_POLLING: AtomicBool = AtomicBool::new(false);
static BT_OPEN: AtomicBool = AtomicBool::new(false);
static BT_PARTIAL: AtomicBool = AtomicBool::new(false); // intro animation skips the profile card

fn bt_open() -> bool {
    BT_OPEN.load(Ordering::Relaxed)
}

fn bt_snapshot() -> BtState {
    match BT.lock() {
        Ok(g) => g.clone(),
        Err(e) => e.into_inner().clone(),
    }
}

fn bt_bump() {
    BT_VER.fetch_add(1, Ordering::Relaxed);
}

#[repr(C)]
#[derive(Clone, Copy)]
struct BtDevInfo {
    size: u32,
    address: u64,
    class: u32,
    connected: i32,
    remembered: i32,
    authenticated: i32,
    last_seen: [u16; 8],
    last_used: [u16; 8],
    name: [u16; 248],
}

#[repr(C)]
struct BtSearch {
    size: u32,
    authenticated: i32,
    remembered: i32,
    unknown: i32,
    connected: i32,
    inquiry: i32,
    timeout: u8,
    radio: isize,
}

#[repr(C)]
struct BtGuid {
    d1: u32,
    d2: u16,
    d3: u16,
    d4: [u8; 8],
}

type FnBtFindFirst = unsafe extern "system" fn(*const BtSearch, *mut BtDevInfo) -> isize;
type FnBtFindNext = unsafe extern "system" fn(isize, *mut BtDevInfo) -> i32;
type FnBtFindClose = unsafe extern "system" fn(isize) -> i32;
type FnBtSetService = unsafe extern "system" fn(isize, *const BtDevInfo, *const BtGuid, u32) -> u32;
type FnBtRemove = unsafe extern "system" fn(*const u64) -> u32;
type FnBtUpdate = unsafe extern "system" fn(*const BtDevInfo) -> u32;

struct BtApi {
    find_first: FnBtFindFirst,
    find_next: FnBtFindNext,
    find_close: FnBtFindClose,
    set_service: FnBtSetService,
    remove: FnBtRemove,
    update: FnBtUpdate,
}

/// bluetoothapis.dll is loaded at run time, so nothing extra is needed at link time.
fn bt_api() -> Option<&'static BtApi> {
    static API: OnceLock<Option<BtApi>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let h = LoadLibraryW(wide("bluetoothapis.dll").as_ptr());
        if h.is_null() {
            return None;
        }
        macro_rules! sym {
            ($n:literal) => {
                match GetProcAddress(h, concat!($n, "\0").as_ptr()) {
                    Some(p) => mem::transmute(p),
                    None => return None,
                }
            };
        }
        Some(BtApi {
            find_first: sym!("BluetoothFindFirstDevice"),
            find_next: sym!("BluetoothFindNextDevice"),
            find_close: sym!("BluetoothFindDeviceClose"),
            set_service: sym!("BluetoothSetServiceState"),
            remove: sym!("BluetoothRemoveDevice"),
            update: sym!("BluetoothUpdateDeviceRecord"),
        })
    })
    .as_ref()
}

fn bt_enum_raw() -> Vec<BtDevInfo> {
    let mut out: Vec<BtDevInfo> = Vec::new();
    let api = match bt_api() {
        Some(a) => a,
        None => return out,
    };
    unsafe {
        let sp = BtSearch { size: mem::size_of::<BtSearch>() as u32, authenticated: 1, remembered: 1, unknown: 0, connected: 1, inquiry: 0, timeout: 0, radio: 0 };
        let mut info: BtDevInfo = mem::zeroed();
        info.size = mem::size_of::<BtDevInfo>() as u32;
        let h = (api.find_first)(&sp, &mut info);
        if h == 0 {
            return out;
        }
        loop {
            if !out.iter().any(|d| d.address == info.address) {
                out.push(info);
            }
            info.size = mem::size_of::<BtDevInfo>() as u32;
            if (api.find_next)(h, &mut info) == 0 {
                break;
            }
        }
        (api.find_close)(h);
    }
    out
}

fn bt_name_of(i: &BtDevInfo) -> String {
    let n = i.name.iter().position(|&c| c == 0).unwrap_or(i.name.len());
    let s = String::from_utf16_lossy(&i.name[..n]);
    if s.trim().is_empty() {
        format!("Device {:012X}", i.address)
    } else {
        s
    }
}

fn bt_dev_from(i: &BtDevInfo) -> BtDev {
    BtDev { addr: i.address, name: bt_name_of(i), connected: i.connected != 0, audio: (i.class >> 8) & 0x1F == 4 }
}

fn bt_radio_get() -> Option<bool> {
    use windows::Devices::Radios::{Radio, RadioKind, RadioState};
    let radios = Radio::GetRadiosAsync().ok()?.get().ok()?;
    for r in radios {
        if r.Kind().ok()? == RadioKind::Bluetooth {
            return Some(r.State().ok()? == RadioState::On);
        }
    }
    None
}

fn bt_radio_set(on: bool) -> bool {
    use windows::Devices::Radios::{Radio, RadioKind, RadioState};
    let _ = Radio::RequestAccessAsync().ok().and_then(|a| a.get().ok());
    let radios = match Radio::GetRadiosAsync().ok().and_then(|a| a.get().ok()) {
        Some(r) => r,
        None => return false,
    };
    for r in radios {
        if r.Kind().ok() == Some(RadioKind::Bluetooth) {
            let want = if on { RadioState::On } else { RadioState::Off };
            return r.SetStateAsync(want).ok().and_then(|a| a.get().ok()).is_some();
        }
    }
    false
}

/// Re-reads the radio state and the paired devices on a worker thread.
fn bt_refresh() {
    if BT_POLLING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        unsafe {
            let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
        }
        let radio = bt_radio_get();
        let mut devs: Vec<BtDev> = bt_enum_raw().iter().map(bt_dev_from).collect();
        devs.sort_by(|a, b| b.connected.cmp(&a.connected).then(a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        let mut changed = false;
        if let Ok(mut g) = BT.lock() {
            if g.radio != radio || g.devs != devs || !g.loaded {
                g.loaded = true;
                g.radio = radio;
                g.devs = devs;
                changed = true;
            }
        }
        if changed {
            bt_bump();
        }
        BT_POLLING.store(false, Ordering::Release);
    });
}

fn bt_set_services(info: &BtDevInfo, on: bool) -> bool {
    let api = match bt_api() {
        Some(a) => a,
        None => return false,
    };
    let a2dp = BtGuid { d1: 0x110B, d2: 0, d3: 0x1000, d4: [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB] };
    let hfp = BtGuid { d1: 0x111E, d2: 0, d3: 0x1000, d4: [0x80, 0x00, 0x00, 0x80, 0x5F, 0x9B, 0x34, 0xFB] };
    let mut ok = false;
    for g in [&a2dp, &hfp] {
        if unsafe { (api.set_service)(0, info, g, if on { 1 } else { 0 }) } == 0 {
            ok = true;
        }
    }
    ok
}

enum BtJob {
    Radio(bool),
    Connect(u64),
    Disconnect(u64),
    Remove(u64),
    Rename(u64, String),
}

fn bt_job(job: BtJob) {
    let busy = match &job {
        BtJob::Radio(_) => BT_BUSY_RADIO,
        BtJob::Connect(a) | BtJob::Disconnect(a) | BtJob::Remove(a) | BtJob::Rename(a, _) => *a,
    };
    if let Ok(mut g) = BT.lock() {
        g.busy = busy;
    }
    bt_bump();
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
        }
        let find = |addr: u64| bt_enum_raw().into_iter().find(|d| d.address == addr);
        let ok = match job {
            BtJob::Radio(on) => bt_radio_set(on),
            BtJob::Connect(a) => match find(a) {
                Some(info) => {
                    // switching the audio services off and on again makes Windows reconnect the device
                    let _ = bt_set_services(&info, false);
                    std::thread::sleep(Duration::from_millis(300));
                    bt_set_services(&info, true)
                }
                None => false,
            },
            BtJob::Disconnect(a) => match find(a) {
                Some(info) => bt_set_services(&info, false),
                None => false,
            },
            BtJob::Remove(a) => match bt_api() {
                Some(api) => unsafe { (api.remove)(&a) == 0 },
                None => false,
            },
            BtJob::Rename(a, name) => match (find(a), bt_api()) {
                (Some(mut info), Some(api)) => {
                    info.name = [0u16; 248];
                    for (i, c) in name.encode_utf16().take(247).enumerate() {
                        info.name[i] = c;
                    }
                    unsafe { (api.update)(&info) == 0 }
                }
                _ => false,
            },
        };
        log(&format!("bluetooth action finished: ok={}", ok));
        std::thread::sleep(Duration::from_millis(if ok { 1800 } else { 300 }));
        if let Ok(mut g) = BT.lock() {
            g.busy = 0;
        }
        bt_bump();
        BT_POLLING.store(false, Ordering::Release);
        bt_refresh();
    });
}

/// Asks for a new device name in a small Windows input box, then renames.
fn bt_prompt_rename(addr: u64, old: String) {
    use std::os::windows::process::CommandExt;
    std::thread::spawn(move || {
        unsafe {
            AllowSetForegroundWindow(u32::MAX);
        }
        let script = "Add-Type -AssemblyName Microsoft.VisualBasic; [Console]::OutputEncoding = New-Object System.Text.UTF8Encoding $false; [Microsoft.VisualBasic.Interaction]::InputBox('New name for this Bluetooth device:', 'Rename device', $env:BT_OLD)";
        let out = std::process::Command::new("powershell").args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", script]).env("BT_OLD", &old).creation_flags(0x0800_0000).output();
        if let Ok(o) = out {
            let name = String::from_utf8_lossy(&o.stdout).trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}').to_string();
            if !name.is_empty() && name != old {
                bt_job(BtJob::Rename(addr, name));
            }
        }
    });
}

fn bt_open_windows_settings() {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("explorer").arg("ms-settings:bluetooth").creation_flags(0x0800_0000).spawn();
}

// ----------------------------------------------------------------------------
// LOGGING / ERRORS
// ----------------------------------------------------------------------------
static START: OnceLock<Instant> = OnceLock::new();
static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();

fn now_s() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

fn init_log() {
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(d) = exe.parent() {
            dirs.push(d.to_path_buf());
        }
    }
    dirs.push(std::env::temp_dir());
    for d in dirs {
        let p = d.join("taskbar_media.log");
        if std::fs::OpenOptions::new().create(true).append(true).open(&p).is_ok() {
            let _ = LOG_FILE.set(p);
            return;
        }
    }
}

fn log(msg: &str) {
    if let Some(p) = LOG_FILE.get() {
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(p) {
            let _ = writeln!(f, "[{:9.2}] {}", now_s(), msg);
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn message_box(title: &str, text: &str) {
    unsafe {
        MessageBoxW(null_mut(), wide(text).as_ptr(), wide(title).as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn mouse_xy(lp: LPARAM) -> (i32, i32) {
    let v = lp as usize;
    (((v & 0xFFFF) as u16) as i16 as i32, (((v >> 16) & 0xFFFF) as u16) as i16 as i32)
}

fn ease_out(p: f32) -> f32 {
    1.0 - (1.0 - p).powi(3)
}

fn ease_in(p: f32) -> f32 {
    p * p * p
}

/// Ease-out with a small overshoot (springy settle).
fn ease_out_back(p: f32) -> f32 {
    let c1 = 1.70158f32;
    let c3 = c1 + 1.0;
    let q = p - 1.0;
    1.0 + c3 * q * q * q + c1 * q * q
}

fn with_alpha(c: Rgba, a: u8) -> Rgba {
    [c[0], c[1], c[2], a]
}

fn mix(a: Rgba, b: Rgba, t: f32) -> Rgba {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    [l(a[0], b[0]), l(a[1], b[1]), l(a[2], b[2]), l(a[3], b[3])]
}

// ----------------------------------------------------------------------------
// REGISTRY / ACCENT
// ----------------------------------------------------------------------------
fn reg_dword(root: HKEY, sub: &str, name: &str) -> Option<u32> {
    unsafe {
        let mut v: u32 = 0;
        let mut sz: u32 = 4;
        let r = RegGetValueW(root, wide(sub).as_ptr(), wide(name).as_ptr(), RRF_RT_REG_DWORD, null_mut(), &mut v as *mut u32 as *mut c_void, &mut sz);
        if r == 0 {
            Some(v)
        } else {
            None
        }
    }
}

fn reg_string(root: HKEY, sub: &str, name: &str) -> Option<String> {
    unsafe {
        let mut buf = [0u16; 520];
        let mut sz: u32 = (buf.len() * 2) as u32;
        let r = RegGetValueW(root, wide(sub).as_ptr(), wide(name).as_ptr(), RRF_RT_REG_SZ, null_mut(), buf.as_mut_ptr() as *mut c_void, &mut sz);
        if r != 0 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    }
}

fn windows_accent() -> Rgba {
    if let Some(v) = reg_dword(HKEY_CURRENT_USER, "Software\\Microsoft\\Windows\\DWM", "AccentColor") {
        return [(v & 0xFF) as u8, ((v >> 8) & 0xFF) as u8, ((v >> 16) & 0xFF) as u8, 255];
    }
    [0x93, 0x99, 0xb2, 255]
}

/// Lift the accent to a lightness that stays readable on the dark dashboard.
fn readable_accent(c: Rgba) -> Rgba {
    let (r, g, b) = (c[0] as f32 / 255.0, c[1] as f32 / 255.0, c[2] as f32 / 255.0);
    let mx = r.max(g).max(b);
    let mn = r.min(g).min(b);
    let l = (mx + mn) / 2.0;
    let d = mx - mn;
    let s = if d == 0.0 { 0.0 } else { d / (1.0 - (2.0 * l - 1.0).abs()) };
    let h = if d == 0.0 {
        0.0
    } else if mx == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if mx == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    };
    let (s2, l2) = (s.min(0.62), l.max(0.64));
    let cc = (1.0 - (2.0 * l2 - 1.0).abs()) * s2;
    let x = cc * (1.0 - ((h % 2.0) - 1.0).abs());
    let (r1, g1, b1) = match h as i32 {
        0 => (cc, x, 0.0),
        1 => (x, cc, 0.0),
        2 => (0.0, cc, x),
        3 => (0.0, x, cc),
        4 => (x, 0.0, cc),
        _ => (cc, 0.0, x),
    };
    let m = l2 - cc / 2.0;
    [((r1 + m) * 255.0).round() as u8, ((g1 + m) * 255.0).round() as u8, ((b1 + m) * 255.0).round() as u8, 255]
}

// ----------------------------------------------------------------------------
// TIME / CALENDAR / SYSTEM STATS
// ----------------------------------------------------------------------------
#[derive(Clone, Copy)]
struct Now {
    y: i32,
    mo: u32,
    d: u32,
    h: u32,
    mi: u32,
    s: u32,
}

fn local_now() -> Now {
    unsafe {
        let mut st: SYSTEMTIME = mem::zeroed();
        GetLocalTime(&mut st);
        Now { y: st.wYear as i32, mo: st.wMonth as u32, d: st.wDay as u32, h: st.wHour as u32, mi: st.wMinute as u32, s: st.wSecond as u32 }
    }
}

const MONTHS: [&str; 12] =
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const WEEKDAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

fn days_in_month(y: i32, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

/// 0 = Monday ... 6 = Sunday (Sakamoto's algorithm)
fn dow_mon0(y: i32, m: u32, d: u32) -> u32 {
    let t = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
    let yy = if m < 3 { y - 1 } else { y };
    let sun0 = ((yy + yy / 4 - yy / 100 + yy / 400 + t[(m - 1) as usize] + d as i32) % 7) as u32;
    (sun0 + 6) % 7
}

fn greeting(h: u32) -> &'static str {
    if h < 12 {
        "Good morning"
    } else if h < 17 {
        "Good afternoon"
    } else {
        "Good evening"
    }
}

fn uptime_text() -> String {
    let mut s = unsafe { GetTickCount64() } / 1000;
    let d = s / 86400;
    s %= 86400;
    let h = s / 3600;
    s %= 3600;
    let m = s / 60;
    let pl = |n: u64, w: &str| format!("{} {}{}", n, w, if n == 1 { "" } else { "s" });
    let mut parts = Vec::new();
    if d > 0 {
        parts.push(pl(d, "day"));
    }
    if d > 0 || h > 0 {
        parts.push(pl(h, "hour"));
    }
    parts.push(pl(m, "minute"));
    format!("up {}", parts.join(", "))
}

fn fmt_time(sec: f64) -> String {
    let sec = if sec < 0.0 { 0 } else { sec as u64 };
    let (m, s) = (sec / 60, sec % 60);
    let (h, m) = (m / 60, m % 60);
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{}:{:02}", m, s)
    }
}

/// (percent, used GB, total GB)
fn ram_info() -> (f32, f32, f32) {
    unsafe {
        let mut m: MEMORYSTATUSEX = mem::zeroed();
        m.dwLength = mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut m) != 0 {
            let gb = 1073741824.0_f64;
            return (m.dwMemoryLoad as f32, ((m.ullTotalPhys - m.ullAvailPhys) as f64 / gb) as f32, (m.ullTotalPhys as f64 / gb) as f32);
        }
    }
    (0.0, 0.0, 0.0)
}

struct CpuMeter {
    prev: Option<(u64, u64, u64)>,
    value: f32,
}

impl CpuMeter {
    fn new() -> Self {
        CpuMeter { prev: None, value: 0.0 }
    }

    fn times() -> Option<(u64, u64, u64)> {
        unsafe {
            let (mut i, mut k, mut u): (FILETIME, FILETIME, FILETIME) = (mem::zeroed(), mem::zeroed(), mem::zeroed());
            if GetSystemTimes(&mut i, &mut k, &mut u) == 0 {
                return None;
            }
            let f = |x: &FILETIME| ((x.dwHighDateTime as u64) << 32) | x.dwLowDateTime as u64;
            Some((f(&i), f(&k), f(&u))) // idle, kernel (includes idle), user
        }
    }

    fn read(&mut self) -> f32 {
        let cur = Self::times();
        if let (Some(c), Some(p)) = (cur, self.prev) {
            let di = c.0.wrapping_sub(p.0);
            let total = c.1.wrapping_sub(p.1) + c.2.wrapping_sub(p.2);
            if total > 0 {
                self.value = ((total.saturating_sub(di)) as f32 * 100.0 / total as f32).clamp(0.0, 100.0);
            }
        }
        if cur.is_some() {
            self.prev = cur;
        }
        self.value
    }
}

// ----------------------------------------------------------------------------
// FONTS (C:\Windows\Fonts) + glyph cache
// ----------------------------------------------------------------------------
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FontId {
    Ui = 0,
    Semi = 1,
    Bold = 2,
    Mono = 3,
    MonoB = 4,
    Icons = 5,
}

#[derive(Clone, Copy)]
enum Al {
    L,
    C,
    R,
}

struct Glyph {
    w: usize,
    h: usize,
    xmin: i32,
    ymin: i32,
    adv: f32,
    bmp: Vec<u8>,
}

/// Extra Windows fonts used for characters the main UI font lacks (CJK, Indic, Thai, symbols...).
/// Each one is only read from disk the first time a title actually needs it.
struct FallbackState {
    font: OnceLock<Option<Font>>,
    started: AtomicBool,
}

struct Fallback {
    names: &'static [&'static str],
    st: Arc<FallbackState>,
}

const WM_APP_FONTS: u32 = WM_APP + 4; // a fallback font finished loading

/// Read + parse a fallback font on a background thread (big CJK fonts take a while), then tell the UI.
fn request_fallback(f: &Fallback) {
    if f.st.started.swap(true, Ordering::Relaxed) {
        return;
    }
    let (st, names) = (f.st.clone(), f.names);
    std::thread::spawn(move || {
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_LOWEST);
        }
        let font = read_font(names).and_then(parse_font);
        let _ = st.font.set(font);
        unsafe {
            PostMessageW(MAIN_HWND.load(Ordering::Relaxed) as HWND, WM_APP_FONTS, 0, 0);
        }
    });
}

/// Which fallback fonts (indices into FALLBACKS) can hold this character, best first.
fn fallback_slots(ch: char, hint: u8) -> &'static [usize] {
    match ch as u32 {
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => &[3, 2],
        0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => &[4],
        0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0x3000..=0x303F | 0xFF00..=0xFF65 | 0xFFA0..=0xFFEF | 0xF900..=0xFAFF => match hint {
            1 => &[3, 2, 4],
            2 => &[4, 2, 3],
            _ => &[2, 3, 4],
        },
        0x0900..=0x0DFF => &[1],
        0x0E00..=0x0EFF => &[5],
        0x0590..=0x08FF | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF => &[6],
        0x2000..=0x2BFF | 0x1F000..=0x1FAFF => &[0, 6],
        _ => &[6, 0],
    }
}

const FALLBACKS: &[&[&str]] = &[
    &["seguisym.ttf"],                                  // symbols, arrows, misc
    &["nirmala.ttf", "Nirmala.ttc"],                    // Bengali, Hindi, Tamil, other Indic
    &["msyh.ttc", "msyh.ttf", "msjh.ttc", "simsun.ttc"], // Chinese (also kanji / hanja)
    &["YuGothM.ttc", "yugothic.ttf", "meiryo.ttc", "msgothic.ttc"], // Japanese kana
    &["malgun.ttf"],                                    // Korean
    &["leelawui.ttf", "tahoma.ttf"],                    // Thai, Lao
    &["segoeui.ttf", "arial.ttf"],                      // Arabic, Hebrew, Cyrillic, Greek
];

/// The font that should draw `ch`: the requested one if it has the glyph, else a loaded fallback that does.
/// Never blocks: a fallback that is not loaded yet is requested in the background and the UI is told
/// (WM_APP_FONTS) to redraw once it arrives.
fn pick_font<'a>(fonts: &'a [Font], fb: &'a [Fallback], id: FontId, ch: char, hint: u8) -> &'a Font {
    let primary = &fonts[id as usize];
    if ch.is_ascii() || id == FontId::Icons || primary.lookup_glyph_index(ch) != 0 {
        return primary;
    }
    for &i in fallback_slots(ch, hint) {
        let f = &fb[i];
        match f.st.font.get() {
            Some(Some(font)) => {
                if font.lookup_glyph_index(ch) != 0 {
                    return font;
                }
            }
            Some(None) => {}
            None => request_fallback(f),
        }
    }
    primary
}

/// Script hint for a whole string: 1 = contains kana (Japanese), 2 = contains hangul (Korean), 0 = other.
fn script_hint(s: &str) -> u8 {
    let mut hint = 0;
    for c in s.chars() {
        match c as u32 {
            0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => return 1,
            0x1100..=0x11FF | 0x3130..=0x318F | 0xAC00..=0xD7AF => hint = 2,
            _ => {}
        }
    }
    hint
}

struct Fonts {
    fonts: Vec<Font>,
    fallbacks: Vec<Fallback>,
    has_icons: bool,
    cache: HashMap<(u8, u8, char, u32), Glyph>,
}

fn read_font(names: &[&str]) -> Option<Vec<u8>> {
    let win = std::env::var("WINDIR").unwrap_or_else(|_| "C:\\Windows".to_string());
    for n in names {
        if let Ok(b) = std::fs::read(format!("{}\\Fonts\\{}", win, n)) {
            return Some(b);
        }
    }
    None
}

fn parse_font(b: Vec<u8>) -> Option<Font> {
    Font::from_bytes(b, FontSettings::default()).ok()
}

impl Fonts {
    fn load() -> Result<Fonts, String> {
        let ui_bytes = read_font(&["segoeui.ttf", "arial.ttf", "tahoma.ttf"]).ok_or_else(|| "no UI font found in C:\\Windows\\Fonts".to_string())?;
        let ui = parse_font(ui_bytes.clone()).ok_or_else(|| "could not parse the UI font".to_string())?;
        let pick = |names: &[&str]| -> Font { read_font(names).and_then(parse_font).unwrap_or_else(|| parse_font(ui_bytes.clone()).unwrap()) };
        let semi = pick(&["seguisb.ttf", "segoeuib.ttf", "segoeui.ttf"]);
        let bold = pick(&["segoeuib.ttf", "seguisb.ttf", "segoeui.ttf"]);
        let mono = pick(&["consola.ttf", "segoeui.ttf"]);
        let monob = pick(&["consolab.ttf", "consola.ttf", "segoeui.ttf"]);
        let icons_opt = read_font(&["SegoeIcons.ttf", "segmdl2.ttf"]).and_then(parse_font);
        let has_icons = icons_opt.is_some();
        let icons = icons_opt.unwrap_or_else(|| parse_font(ui_bytes.clone()).unwrap());
        let fallbacks = FALLBACKS.iter().map(|n| Fallback { names: n, st: Arc::new(FallbackState { font: OnceLock::new(), started: AtomicBool::new(false) }) }).collect();
        Ok(Fonts { fonts: vec![ui, semi, bold, mono, monob, icons], fallbacks, has_icons, cache: HashMap::new() })
    }

    fn font(&self, id: FontId) -> &Font {
        &self.fonts[id as usize]
    }

    fn glyph(&mut self, id: FontId, ch: char, px: f32, hint: u8) -> &Glyph {
        let key = (id as u8, hint, ch, (px * 8.0) as u32);
        let (fonts, fallbacks) = (&self.fonts, &self.fallbacks);
        self.cache.entry(key).or_insert_with(|| {
            // only needed on a cache miss
            let font = pick_font(fonts, fallbacks, id, ch, hint);
            let (m, bmp) = font.rasterize(ch, px);
            Glyph { w: m.width, h: m.height, xmin: m.xmin, ymin: m.ymin, adv: m.advance_width, bmp }
        })
    }

    /// width in logical px
    fn width(&self, scale: f32, id: FontId, size: f32, s: &str) -> f32 {
        let px = size * scale;
        let hint = script_hint(s);
        let w: f32 = s.chars().map(|c| pick_font(&self.fonts, &self.fallbacks, id, c, hint).metrics(c, px).advance_width).sum();
        w / scale
    }

    fn elide(&self, scale: f32, id: FontId, size: f32, s: &str, max_w: f32) -> String {
        if self.width(scale, id, size, s) <= max_w {
            return s.to_string();
        }
        // one pass: keep a running width instead of re-measuring the whole string per character
        let px = size * scale;
        let hint = script_hint(s);
        let ellipsis = self.font(id).metrics('\u{2026}', px).advance_width;
        let limit = max_w * scale;
        let mut used = 0.0f32;
        let mut out = String::new();
        for ch in s.chars() {
            used += pick_font(&self.fonts, &self.fallbacks, id, ch, hint).metrics(ch, px).advance_width;
            if used + ellipsis > limit {
                break;
            }
            out.push(ch);
        }
        out.push('\u{2026}');
        out
    }

    /// Draw `s` with its vertical centre at `yc` (logical px). `x` is the left/centre/right anchor.
    fn draw(&mut self, cv: &mut Canvas, id: FontId, size: f32, x: f32, yc: f32, s: &str, col: Rgba, al: Al) {
        if id == FontId::Icons && !self.has_icons {
            return;
        }
        let px = size * cv.s;
        let hint = script_hint(s);
        // left-aligned text needs no measuring pass; otherwise use the cached glyph advances
        let w: f32 = match al {
            Al::L => 0.0,
            _ => s.chars().map(|c| self.glyph(id, c, px, hint).adv).sum(),
        };
        let xs = (x + cv.ox) * cv.s;
        let mut pen = match al {
            Al::L => xs,
            Al::C => xs - w / 2.0,
            Al::R => xs - w,
        };
        let (asc, desc) = self.font(id).horizontal_line_metrics(px).map(|m| (m.ascent, m.descent)).unwrap_or((px * 0.8, -px * 0.2));
        let baseline = (yc + cv.oy) * cv.s + (asc + desc) / 2.0;
        let (pw, ph) = (cv.pm.width() as i32, cv.pm.height() as i32);
        // visible area = pixmap intersected with the clip rectangle (computed once, not per pixel)
        let (cx0, cy0, cx1, cy1) = match cv.clip {
            Some(c) => (c.0.max(0), c.1.max(0), c.2.min(pw), c.3.min(ph)),
            None => (0, 0, pw, ph),
        };
        let a8 = (col[3] as f32 * cv.alpha).round() as u32;
        if a8 == 0 {
            return;
        }
        let data = cv.pm.data_mut();
        for ch in s.chars() {
            let g = self.glyph(id, ch, px, hint);
            let gx = (pen + g.xmin as f32).round() as i32;
            let gy = (baseline - g.ymin as f32 - g.h as f32).round() as i32;
            pen += g.adv;
            let (col0, col1) = ((cx0 - gx).max(0), (cx1 - gx).min(g.w as i32));
            let (row0, row1) = ((cy0 - gy).max(0), (cy1 - gy).min(g.h as i32));
            if col0 >= col1 || row0 >= row1 {
                continue;
            }
            for row in row0..row1 {
                let line = row as usize * g.w;
                let cov = &g.bmp[line + col0 as usize..line + col1 as usize];
                let start = (((gy + row) * pw + gx + col0) * 4) as usize;
                let dst = &mut data[start..start + cov.len() * 4];
                for (d, &c) in dst.chunks_exact_mut(4).zip(cov) {
                    if c != 0 {
                        blend_px(d, col, div255(c as u32 * a8));
                    }
                }
            }
        }
    }
}

// ----------------------------------------------------------------------------
// CANVAS (tiny-skia; logical coordinates scaled by DPI; optional rectangular clip)
// ----------------------------------------------------------------------------
struct Canvas {
    pm: Pixmap,
    s: f32,
    mask: Option<Mask>,
    mask_key: [u32; 4],                 // physical rectangle `mask` was built for
    spare_mask: Option<Mask>,           // last clip mask, kept for reuse
    clip: Option<(i32, i32, i32, i32)>, // physical x0,y0,x1,y1
    ox: f32,                            // logical offset applied to everything drawn (widget animation)
    oy: f32,
    alpha: f32,                         // opacity applied to everything drawn (widget animation)
}

/// Exact rounded x / 255 for x in 0..=255*255, without a division.
#[inline(always)]
fn div255(x: u32) -> u32 {
    let t = x + 128;
    (t + (t >> 8)) >> 8
}

/// Source-over of colour `col` at coverage `a` (0..=255) onto one premultiplied RGBA pixel.
#[inline(always)]
fn blend_px(d: &mut [u8], col: Rgba, a: u32) {
    let inv = 255 - a;
    d[0] = div255(col[0] as u32 * a + d[0] as u32 * inv) as u8;
    d[1] = div255(col[1] as u32 * a + d[1] as u32 * inv) as u8;
    d[2] = div255(col[2] as u32 * a + d[2] as u32 * inv) as u8;
    d[3] = div255(255 * a + d[3] as u32 * inv) as u8;
}

/// Source-over of a premultiplied pixmap at an integer position (much cheaper than `draw_pixmap`).
fn composite(dst: &mut Pixmap, src: &Pixmap, x: i32, y: i32, opacity: f32) {
    let o = (opacity.clamp(0.0, 1.0) * 255.0).round() as u32;
    if o == 0 {
        return;
    }
    let (dw, dh) = (dst.width() as i32, dst.height() as i32);
    let (sw, sh) = (src.width() as i32, src.height() as i32);
    let (x0, x1) = ((-x).max(0), (dw - x).min(sw));
    let (y0, y1) = ((-y).max(0), (dh - y).min(sh));
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let n = ((x1 - x0) * 4) as usize;
    let sd = src.data();
    let dd = dst.data_mut();
    for row in y0..y1 {
        let a = ((row * sw + x0) * 4) as usize;
        let b = (((row + y) * dw + x0 + x) * 4) as usize;
        for (d, s) in dd[b..b + n].chunks_exact_mut(4).zip(sd[a..a + n].chunks_exact(4)) {
            if s[3] == 0 {
                continue;
            }
            if o == 255 && s[3] == 255 {
                d.copy_from_slice(s);
                continue;
            }
            let inv = 255 - div255(s[3] as u32 * o);
            for k in 0..4 {
                d[k] = (div255(s[k] as u32 * o) + div255(d[k] as u32 * inv)).min(255) as u8;
            }
        }
    }
}

fn paint(c: Rgba) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color_rgba8(c[0], c[1], c[2], c[3]);
    p.anti_alias = true;
    p
}

fn rrect_path(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<Path> {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    let k = 0.5522847498 * r;
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

impl Canvas {
    fn new(w: i32, h: i32, s: f32) -> Canvas {
        Canvas { pm: Pixmap::new(w.max(1) as u32, h.max(1) as u32).expect("pixmap"), s, mask: None, mask_key: [0; 4], spare_mask: None, clip: None, ox: 0.0, oy: 0.0, alpha: 1.0 }
    }

    fn clear(&mut self) {
        self.pm.fill(Color::TRANSPARENT);
    }

    /// Until `reset_anim`, everything drawn is moved down by `dy` logical px and drawn at `alpha` opacity.
    fn set_anim(&mut self, dy: f32, alpha: f32) {
        self.oy = dy;
        self.alpha = alpha.clamp(0.0, 1.0);
    }

    fn reset_anim(&mut self) {
        self.ox = 0.0;
        self.oy = 0.0;
        self.alpha = 1.0;
    }

    fn fade(&self, c: Rgba) -> Rgba {
        [c[0], c[1], c[2], (c[3] as f32 * self.alpha).round() as u8]
    }

    /// Clip all following drawing to a logical rectangle.
    fn set_clip(&mut self, x: f32, y: f32, w: f32, h: f32) {
        let s = self.s;
        let (x, y) = (x + self.ox, y + self.oy);
        let (x0, y0, x1, y1) = ((x * s) as i32, (y * s) as i32, ((x + w) * s) as i32, ((y + h) * s) as i32);
        self.clip = Some((x0, y0, x1, y1));
        let key = [(x * s).to_bits(), (y * s).to_bits(), (w * s).to_bits(), (h * s).to_bits()];
        if let Some(m) = self.mask.take().or_else(|| self.spare_mask.take()) {
            if key == self.mask_key {
                self.mask = Some(m);
                return;
            }
        }
        if let Some(mut m) = Mask::new(self.pm.width(), self.pm.height()) {
            if let Some(p) = rrect_path(x * s, y * s, w * s, h * s, 0.0) {
                m.fill_path(&p, FillRule::Winding, false, Transform::identity());
                self.mask = Some(m);
                self.mask_key = key;
            }
        }
    }

    fn clear_clip(&mut self) {
        self.clip = None;
        if let Some(m) = self.mask.take() {
            self.spare_mask = Some(m);
        }
    }

    fn stroke_style(&self, width: f32) -> Stroke {
        Stroke { width: width * self.s, line_cap: LineCap::Round, line_join: LineJoin::Round, ..Stroke::default() }
    }

    fn fill(&mut self, p: &Path, c: Rgba) {
        let c = self.fade(c);
        self.pm.fill_path(p, &paint(c), FillRule::Winding, Transform::identity(), self.mask.as_ref());
    }

    fn stroke(&mut self, p: &Path, c: Rgba, width: f32) {
        let c = self.fade(c);
        let st = self.stroke_style(width);
        self.pm.stroke_path(p, &paint(c), &st, Transform::identity(), self.mask.as_ref());
    }

    fn rect(&mut self, x: f32, y: f32, w: f32, h: f32, c: Rgba) {
        let s = self.s;
        let (x, y) = (x + self.ox, y + self.oy);
        if let Some(p) = rrect_path(x * s, y * s, w * s, h * s, 0.0) {
            self.fill(&p, c);
        }
    }

    fn rrect(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: Rgba) {
        let s = self.s;
        let (x, y) = (x + self.ox, y + self.oy);
        if let Some(p) = rrect_path(x * s, y * s, w * s, h * s, r * s) {
            self.fill(&p, c);
        }
    }

    fn rrect_stroke(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, width: f32, c: Rgba) {
        let s = self.s;
        let (x, y) = (x + self.ox, y + self.oy);
        if let Some(p) = rrect_path(x * s, y * s, w * s, h * s, r * s) {
            self.stroke(&p, c, width);
        }
    }

    fn circle(&mut self, cx: f32, cy: f32, r: f32, c: Rgba) {
        let s = self.s;
        let (cx, cy) = (cx + self.ox, cy + self.oy);
        if let Some(p) = PathBuilder::from_circle(cx * s, cy * s, r * s) {
            self.fill(&p, c);
        }
    }

    /// Soft radial glow of colour `c`, fading to nothing at radius `rad`, painted inside a rounded card.
    fn glow(&mut self, card: (f32, f32, f32, f32), r: f32, cx: f32, cy: f32, rad: f32, c: Rgba, strength: f32) {
        let s = self.s;
        let (ox, oy) = (self.ox, self.oy);
        let a = (c[3] as f32 * strength * self.alpha).round().clamp(0.0, 255.0) as u8;
        let p0 = tiny_skia::Point::from_xy((cx + ox) * s, (cy + oy) * s);
        let stops = vec![tiny_skia::GradientStop::new(0.0, Color::from_rgba8(c[0], c[1], c[2], a)), tiny_skia::GradientStop::new(1.0, Color::from_rgba8(c[0], c[1], c[2], 0))];
        let shader = tiny_skia::RadialGradient::new(p0, p0, rad * s, stops, tiny_skia::SpreadMode::Pad, Transform::identity());
        if let (Some(shader), Some(path)) = (shader, rrect_path((card.0 + ox) * s, (card.1 + oy) * s, card.2 * s, card.3 * s, r * s)) {
            let mut pt = Paint::default();
            pt.shader = shader;
            pt.anti_alias = true;
            self.pm.fill_path(&path, &pt, FillRule::Winding, Transform::identity(), self.mask.as_ref());
        }
    }

    fn circle_stroke(&mut self, cx: f32, cy: f32, r: f32, width: f32, c: Rgba) {
        let s = self.s;
        let (cx, cy) = (cx + self.ox, cy + self.oy);
        if let Some(p) = PathBuilder::from_circle(cx * s, cy * s, r * s) {
            self.stroke(&p, c, width);
        }
    }

    /// Arc from `start_deg` sweeping clockwise by `sweep_deg` (0 = 3 o'clock, -90 = 12 o'clock).
    fn arc(&mut self, cx: f32, cy: f32, r: f32, start_deg: f32, sweep_deg: f32, width: f32, c: Rgba) {
        let s = self.s;
        let (cx, cy) = (cx + self.ox, cy + self.oy);
        let steps = ((sweep_deg.abs() / 4.0) as usize).max(2);
        let mut pb = PathBuilder::new();
        for i in 0..=steps {
            let a = (start_deg + sweep_deg * i as f32 / steps as f32).to_radians();
            let (x, y) = ((cx + r * a.cos()) * s, (cy + r * a.sin()) * s);
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        if let Some(p) = pb.finish() {
            self.stroke(&p, c, width);
        }
    }

    fn line(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: Rgba) {
        let s = self.s;
        let (x0, y0, x1, y1) = (x0 + self.ox, y0 + self.oy, x1 + self.ox, y1 + self.oy);
        let mut pb = PathBuilder::new();
        pb.move_to(x0 * s, y0 * s);
        pb.line_to(x1 * s, y1 * s);
        if let Some(p) = pb.finish() {
            self.stroke(&p, c, width);
        }
    }

    /// Draw a pre-rendered pixmap with its top-left at logical (x, y).
    fn blit(&mut self, src: &Pixmap, x: f32, y: f32) {
        let (px, py) = (((x + self.ox) * self.s).round() as i32, ((y + self.oy) * self.s).round() as i32);
        if self.mask.is_none() {
            composite(&mut self.pm, src, px, py, self.alpha);
            return;
        }
        let paint = PixmapPaint { opacity: self.alpha, ..PixmapPaint::default() };
        self.pm.draw_pixmap(px, py, src.as_ref(), &paint, Transform::identity(), self.mask.as_ref());
    }

    /// Anti-aliased line with round caps, rasterised directly (no path or stroker allocations).
    /// Used for the animated ring; ignores the clip mask.
    fn capsule(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, width: f32, c: Rgba) {
        let s = self.s;
        let (ax, ay) = ((x0 + self.ox) * s, (y0 + self.oy) * s);
        let (bx, by) = ((x1 + self.ox) * s, (y1 + self.oy) * s);
        let hw = width * s / 2.0;
        let a8 = c[3] as f32 * self.alpha;
        let (pw, ph) = (self.pm.width() as i32, self.pm.height() as i32);
        let left = ((ax.min(bx) - hw - 1.0).floor() as i32).max(0);
        let right = ((ax.max(bx) + hw + 1.0).ceil() as i32).min(pw);
        let top = ((ay.min(by) - hw - 1.0).floor() as i32).max(0);
        let bottom = ((ay.max(by) + hw + 1.0).ceil() as i32).min(ph);
        let (dx, dy) = (bx - ax, by - ay);
        let inv_len2 = 1.0 / (dx * dx + dy * dy).max(1e-6);
        let outer2 = (hw + 0.5) * (hw + 0.5);
        let data = self.pm.data_mut();
        for py in top..bottom {
            let qy = py as f32 + 0.5 - ay;
            for px in left..right {
                let qx = px as f32 + 0.5 - ax;
                let t = ((qx * dx + qy * dy) * inv_len2).clamp(0.0, 1.0);
                let (ex, ey) = (qx - dx * t, qy - dy * t);
                let d2 = ex * ex + ey * ey;
                if d2 >= outer2 {
                    continue;
                }
                let cov = (hw + 0.5 - d2.sqrt()).min(1.0);
                let i = ((py * pw + px) * 4) as usize;
                blend_px(&mut data[i..i + 4], c, (cov * a8 + 0.5) as u32);
            }
        }
    }

    /// Small anti-aliased rounded rectangle, rasterised directly. Used for the visualizer bars.
    fn bar(&mut self, x: f32, y: f32, w: f32, h: f32, r: f32, c: Rgba) {
        let s = self.s;
        let (x, y) = ((x + self.ox) * s, (y + self.oy) * s);
        let (hw, hh) = (w * s / 2.0, h * s / 2.0);
        let r = (r * s).min(hw).min(hh).max(0.0);
        let (cx, cy) = (x + hw, y + hh);
        let a8 = c[3] as f32 * self.alpha;
        let (pw, ph) = (self.pm.width() as i32, self.pm.height() as i32);
        let left = (x.floor() as i32).max(0);
        let right = ((x + 2.0 * hw).ceil() as i32).min(pw);
        let top = (y.floor() as i32).max(0);
        let bottom = ((y + 2.0 * hh).ceil() as i32).min(ph);
        let data = self.pm.data_mut();
        for py in top..bottom {
            let qy = (py as f32 + 0.5 - cy).abs() - (hh - r);
            for px in left..right {
                let qx = (px as f32 + 0.5 - cx).abs() - (hw - r);
                let outside = if qx > 0.0 && qy > 0.0 { (qx * qx + qy * qy).sqrt() } else { qx.max(qy).max(0.0) };
                let d = outside + qx.max(qy).min(0.0) - r;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let i = ((py * pw + px) * 4) as usize;
                    blend_px(&mut data[i..i + 4], c, (cov * a8 + 0.5) as u32);
                }
            }
        }
    }
}

/// Copy a physical-pixel region from `src` into `dst` (same dimensions).
fn copy_region(dst: &mut Pixmap, src: &Pixmap, x0: i32, y0: i32, x1: i32, y1: i32) {
    let w = dst.width() as i32;
    let h = dst.height() as i32;
    if src.width() as i32 != w || src.height() as i32 != h {
        return;
    }
    let (x0, y0, x1, y1) = (x0.max(0), y0.max(0), x1.min(w), y1.min(h));
    if x1 <= x0 || y1 <= y0 {
        return;
    }
    let sd = src.data();
    let dd = dst.data_mut();
    for y in y0..y1 {
        let a = ((y * w + x0) * 4) as usize;
        let b = ((y * w + x1) * 4) as usize;
        dd[a..b].copy_from_slice(&sd[a..b]);
    }
}

/// Square thumbnail -> circle / rounded square (alpha-masked) pixmap of `d` physical px.
fn mask_art(src: &Pixmap, d: u32, radius_phys: Option<f32>) -> Option<Pixmap> {
    let mut out = Pixmap::new(d, d)?;
    let mut mask = Mask::new(d, d)?;
    let df = d as f32;
    let path = match radius_phys {
        None => PathBuilder::from_circle(df / 2.0, df / 2.0, df / 2.0)?,
        Some(r) => rrect_path(0.0, 0.0, df, df, r)?,
    };
    mask.fill_path(&path, FillRule::Winding, true, Transform::identity());
    let paint = PixmapPaint { quality: FilterQuality::Bicubic, ..PixmapPaint::default() };
    let tf = Transform::from_scale(df / src.width() as f32, df / src.height() as f32);
    out.draw_pixmap(0, 0, src.as_ref(), &paint, tf, Some(&mask));
    Some(out)
}

// ----------------------------------------------------------------------------
// LAYERED-WINDOW SURFACE (32-bit premultiplied DIB -> UpdateLayeredWindow)
// ----------------------------------------------------------------------------
struct Surface {
    w: i32,
    h: i32,
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
}

impl Surface {
    fn new(w: i32, h: i32) -> Surface {
        unsafe {
            let screen = GetDC(null_mut());
            let dc = CreateCompatibleDC(screen);
            let mut bi: BITMAPINFO = mem::zeroed();
            bi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h; // top-down
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            bi.bmiHeader.biCompression = BI_RGB;
            let mut bits: *mut c_void = null_mut();
            let bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
            let old = SelectObject(dc, bmp as HGDIOBJ);
            ReleaseDC(null_mut(), screen);
            if bits.is_null() {
                log("CreateDIBSection failed");
            }
            Surface { w, h, dc, bmp, old, bits: bits as *mut u8 }
        }
    }

    /// RGBA (premultiplied) -> BGRA (premultiplied); only the rectangle x0..x1, y0..y1.
    fn upload_rect(&mut self, pm: &Pixmap, x0: i32, y0: i32, x1: i32, y1: i32) {
        if self.bits.is_null() || pm.width() as i32 != self.w || pm.height() as i32 != self.h {
            return;
        }
        let (x0, y0, x1, y1) = (x0.max(0), y0.max(0), x1.min(self.w), y1.min(self.h));
        if x1 <= x0 || y1 <= y0 {
            return;
        }
        let len = (self.w * self.h * 4) as usize;
        let all = unsafe { std::slice::from_raw_parts_mut(self.bits, len) };
        let n = ((x1 - x0) * 4) as usize;
        let src = pm.data();
        for y in y0..y1 {
            let off = ((y * self.w + x0) * 4) as usize;
            for (d, s) in all[off..off + n].chunks_exact_mut(4).zip(src[off..off + n].chunks_exact(4)) {
                // swap R and B one whole pixel at a time (vectorises well)
                let v = u32::from_le_bytes([s[0], s[1], s[2], s[3]]);
                let o = (v & 0xFF00_FF00) | ((v & 0xFF) << 16) | ((v >> 16) & 0xFF);
                d.copy_from_slice(&o.to_le_bytes());
            }
        }
    }

    fn upload(&mut self, pm: &Pixmap) {
        let (w, h) = (self.w, self.h);
        self.upload_rect(pm, 0, 0, w, h);
    }

    /// Show the top-left (w x h) region of the surface at screen position (x, y).
    fn present(&self, hwnd: HWND, x: i32, y: i32, w: i32, h: i32, alpha: u8) {
        unsafe {
            let pt = POINT { x, y };
            let sz = SIZE { cx: w.min(self.w).max(1), cy: h.min(self.h).max(1) };
            let src = POINT { x: 0, y: 0 };
            let bf = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
            if UpdateLayeredWindow(hwnd, null_mut(), &pt, &sz, self.dc, &src, 0, &bf, ULW_ALPHA) == 0 {
                log(&format!("UpdateLayeredWindow failed, err={}", GetLastError()));
            }
        }
    }

    /// Like `present`, but tells the compositor that only `dirty` (surface pixels) changed.
    fn present_dirty(&self, hwnd: HWND, x: i32, y: i32, w: i32, h: i32, alpha: u8, dirty: (i32, i32, i32, i32)) {
        let (cw, ch) = (w.min(self.w).max(1), h.min(self.h).max(1));
        let rc = RECT { left: dirty.0.max(0), top: dirty.1.max(0), right: dirty.2.min(cw), bottom: dirty.3.min(ch) };
        if rc.right <= rc.left || rc.bottom <= rc.top {
            return;
        }
        let ok = unsafe {
            let pt = POINT { x, y };
            let sz = SIZE { cx: cw, cy: ch };
            let src = POINT { x: 0, y: 0 };
            let bf = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: alpha, AlphaFormat: AC_SRC_ALPHA as u8 };
            let mut info: UPDATELAYEREDWINDOWINFO = mem::zeroed();
            info.cbSize = mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32;
            info.pptDst = &pt;
            info.psize = &sz;
            info.hdcSrc = self.dc;
            info.pptSrc = &src;
            info.pblend = &bf;
            info.dwFlags = ULW_ALPHA;
            info.prcDirty = &rc;
            UpdateLayeredWindowIndirect(hwnd, &info) != 0
        };
        if !ok {
            self.present(hwnd, x, y, w, h, alpha);
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.dc);
        }
    }
}

// ----------------------------------------------------------------------------
// WIN32 HELPERS
// ----------------------------------------------------------------------------
fn work_area() -> RECT {
    unsafe {
        let mut r: RECT = mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut r as *mut RECT as *mut c_void, 0);
        r
    }
}

fn find_window(class: &str) -> HWND {
    unsafe { FindWindowW(wide(class).as_ptr(), null()) }
}

fn tray_windows() -> (HWND, HWND) {
    unsafe {
        let tray = find_window("Shell_TrayWnd");
        let notify = if tray.is_null() { null_mut() } else { FindWindowExW(tray, null_mut(), wide("TrayNotifyWnd").as_ptr(), null()) };
        (tray, notify)
    }
}

fn get_rect(hwnd: HWND) -> Option<RECT> {
    if hwnd.is_null() {
        return None;
    }
    unsafe {
        let mut r: RECT = mem::zeroed();
        if GetWindowRect(hwnd, &mut r) != 0 {
            Some(r)
        } else {
            None
        }
    }
}

/// True if a non-tool window covers the whole monitor that hosts the taskbar.
fn is_fullscreen_active() -> bool {
    unsafe {
        let hwnd = GetForegroundWindow();
        if hwnd.is_null() || hwnd == GetDesktopWindow() || hwnd == GetShellWindow() {
            return false;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(hwnd, cls.as_mut_ptr(), 64);
        if n > 0 {
            let name = String::from_utf16_lossy(&cls[..n as usize]);
            if name == "Progman" || name == "WorkerW" {
                return false;
            }
        }
        let (tray, _) = tray_windows();
        let mon = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        if !tray.is_null() && mon != MonitorFromWindow(tray, MONITOR_DEFAULTTONEAREST) {
            return false;
        }
        let mut mi: MONITORINFO = mem::zeroed();
        mi.cbSize = mem::size_of::<MONITORINFO>() as u32;
        let mut r: RECT = mem::zeroed();
        if GetMonitorInfoW(mon, &mut mi) != 0 && GetWindowRect(hwnd, &mut r) != 0 {
            let m = mi.rcMonitor;
            if r.left <= m.left && r.top <= m.top && r.right >= m.right && r.bottom >= m.bottom {
                let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
                if style & WS_EX_TOOLWINDOW == 0 {
                    return true;
                }
            }
        }
        false
    }
}

/// Keep an overlay above the taskbar: owned by it + topmost.
fn raise_overlay(hwnd: HWND) {
    unsafe {
        let (tray, _) = tray_windows();
        if OWNER_TRICK && !tray.is_null() && GetWindowLongPtrW(hwnd, GWLP_HWNDPARENT) != tray as isize {
            SetWindowLongPtrW(hwnd, GWLP_HWNDPARENT, tray as isize);
        }
        SetWindowPos(hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

/// True while the taskbar's own UI (its right-click menu, the Windows 11 taskbar-settings flyout) has the focus.
/// Pushing our topmost windows back on top at that moment would cover that menu.
fn shell_ui_active() -> bool {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.is_null() {
            return false;
        }
        let mut cls = [0u16; 64];
        let n = GetClassNameW(fg, cls.as_mut_ptr(), 64);
        if n <= 0 {
            return false;
        }
        let name = String::from_utf16_lossy(&cls[..n as usize]);
        name == "#32768"
            || name == "Shell_TrayWnd"
            || name == "Shell_SecondaryTrayWnd"
            || name == "TopLevelWindowForOverflowXamlIsland"
            || name == "Windows.UI.Core.CoreWindow"
            || name.starts_with("Xaml_WindowedPopup")
    }
}

/// Periodic / focus-change version of `raise_overlay`: leaves the taskbar's menus alone and does nothing
/// while the window is already on top (fewer z-order changes also means less work for the compositor).
fn raise_overlay_soft(hwnd: HWND) {
    if shell_ui_active() {
        return;
    }
    unsafe {
        if GetWindow(hwnd, GW_HWNDPREV).is_null() && IsWindowVisible(hwnd) != 0 {
            return;
        }
    }
    raise_overlay(hwnd);
}

fn apply_overlay_styles(hwnd: HWND) {
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE) as isize);
    }
}

// Global low-level mouse hook = the single source of mouse input for every overlay window.
// Windows does not reliably deliver hover/clicks to near-transparent layered windows, so we
// hit-test our own windows' rectangles here and post the events to the main window instead.
// Mouse message numbers are defined here so the build never depends on which windows-sys module exports them.
const WM_MOUSEMOVE: u32 = 0x0200;
const WM_LBUTTONDOWN: u32 = 0x0201;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_RBUTTONDOWN: u32 = 0x0204;
const WM_RBUTTONUP: u32 = 0x0205;
const WM_MOUSEWHEEL: u32 = 0x020A;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_MOUSEACTIVATE: u32 = 0x0021;

const Z: AtomicI32 = AtomicI32::new(0);
static HIT_RECTS: [AtomicI32; 20] = [Z; 20]; // 5 targets x (l, t, r, b); r <= l means "not shown"
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);
static CUR_TARGET: AtomicI32 = AtomicI32::new(-1);
static LAST_MOVE_MS: AtomicU32 = AtomicU32::new(0);
static SWALLOW_L: AtomicBool = AtomicBool::new(false);
static SWALLOW_R: AtomicBool = AtomicBool::new(false);

const T_PILL: usize = 0;
const T_POPUP: usize = 1;
const T_QUIT: usize = 2;
const T_DOCK: usize = 3;
const T_PANEL: usize = 4;
const WM_APP_MOUSE: u32 = WM_APP + 3;
const MK_MOVE: usize = 1;
const MK_LEAVE: usize = 2;
const MK_LDOWN: usize = 3;
const MK_LUP: usize = 4;
const MK_RDOWN: usize = 5;
const MK_RUP: usize = 6;
const MK_WHEEL: usize = 7;

fn set_hit_rect(t: usize, l: i32, tp: i32, r: i32, b: i32) {
    HIT_RECTS[t * 4].store(l, Ordering::Relaxed);
    HIT_RECTS[t * 4 + 1].store(tp, Ordering::Relaxed);
    HIT_RECTS[t * 4 + 2].store(r, Ordering::Relaxed);
    HIT_RECTS[t * 4 + 3].store(b, Ordering::Relaxed);
}

fn clear_hit_rect(t: usize) {
    set_hit_rect(t, 0, 0, 0, 0);
}

// popups keep their old indices: 0 = media popup, 1 = quit popup, 2 = dashboard
fn set_pop_rect(i: usize, l: i32, t: i32, r: i32, b: i32) {
    set_hit_rect([T_POPUP, T_QUIT, T_PANEL][i], l, t, r, b);
}

fn clear_pop_rect(i: usize) {
    clear_hit_rect([T_POPUP, T_QUIT, T_PANEL][i]);
}

fn hit_rect(t: usize) -> (i32, i32, i32, i32) {
    (
        HIT_RECTS[t * 4].load(Ordering::Relaxed),
        HIT_RECTS[t * 4 + 1].load(Ordering::Relaxed),
        HIT_RECTS[t * 4 + 2].load(Ordering::Relaxed),
        HIT_RECTS[t * 4 + 3].load(Ordering::Relaxed),
    )
}

fn rect_open(r: (i32, i32, i32, i32)) -> bool {
    r.2 > r.0 && r.3 > r.1
}

fn point_in(r: (i32, i32, i32, i32), x: i32, y: i32) -> bool {
    rect_open(r) && x >= r.0 && x < r.2 && y >= r.1 && y < r.3
}

/// Which of our windows is under the cursor (topmost first), or -1.
fn hit_target(x: i32, y: i32) -> i32 {
    for t in [T_POPUP, T_QUIT, T_PANEL, T_PILL, T_DOCK] {
        if point_in(hit_rect(t), x, y) {
            return t as i32;
        }
    }
    -1
}

fn post_mouse(target: i32, kind: usize, delta: i16, x: i32, y: i32) {
    let wp = ((target as usize) & 0xFF) | (kind << 8) | ((delta as u16 as usize) << 16);
    let lp = (((y as i64) << 32) | (x as u32 as i64)) as isize;
    unsafe {
        PostMessageW(MAIN_HWND.load(Ordering::Relaxed) as HWND, WM_APP_MOUSE, wp, lp);
    }
}

unsafe extern "system" fn mouse_ll(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 {
        let info = &*(lp as *const MSLLHOOKSTRUCT);
        let (x, y) = (info.pt.x, info.pt.y);
        let msg = wp as u32;
        if msg == WM_MOUSEMOVE {
            let now_ms = (GetTickCount64() & 0xFFFF_FFFF) as u32;
            let t = hit_target(x, y);
            let cur = CUR_TARGET.load(Ordering::Relaxed);
            if t != cur {
                if cur >= 0 {
                    post_mouse(cur, MK_LEAVE, 0, x, y);
                }
                CUR_TARGET.store(t, Ordering::Relaxed);
                if t >= 0 {
                    LAST_MOVE_MS.store(now_ms, Ordering::Relaxed);
                    post_mouse(t, MK_MOVE, 0, x, y);
                }
            } else if t >= 0 {
                // while over one of our windows: moves at ~60 Hz for hover effects
                let last = LAST_MOVE_MS.load(Ordering::Relaxed);
                if now_ms.wrapping_sub(last) >= 15 {
                    LAST_MOVE_MS.store(now_ms, Ordering::Relaxed);
                    post_mouse(t, MK_MOVE, 0, x, y);
                }
            }
        } else if msg == WM_LBUTTONDOWN || msg == WM_RBUTTONDOWN {
            // a click outside an open popup closes it (posted first so toggling works)
            for (i, tgt) in [(0usize, T_POPUP), (1usize, T_QUIT), (2usize, T_PANEL)] {
                let r = hit_rect(tgt);
                if rect_open(r) && !point_in(r, x, y) {
                    PostMessageW(MAIN_HWND.load(Ordering::Relaxed) as HWND, WM_APP_OUTSIDE, i, 0);
                }
            }
            let t = hit_target(x, y);
            if t >= 0 {
                let left = msg == WM_LBUTTONDOWN;
                if left {
                    SWALLOW_L.store(true, Ordering::Relaxed);
                } else {
                    SWALLOW_R.store(true, Ordering::Relaxed);
                }
                post_mouse(t, if left { MK_LDOWN } else { MK_RDOWN }, 0, x, y);
                return 1; // our window consumed the click: don't pass it to the app underneath
            }
        } else if msg == WM_LBUTTONUP || msg == WM_RBUTTONUP {
            let left = msg == WM_LBUTTONUP;
            let flag = if left { &SWALLOW_L } else { &SWALLOW_R };
            if flag.swap(false, Ordering::Relaxed) {
                post_mouse(hit_target(x, y), if left { MK_LUP } else { MK_RUP }, 0, x, y);
                return 1;
            }
        } else if msg == WM_MOUSEWHEEL {
            let t = hit_target(x, y);
            if t == T_PANEL as i32 {
                let delta = (info.mouseData >> 16) as u16 as i16;
                post_mouse(t, MK_WHEEL, delta, x, y);
                return 1;
            }
        }
    }
    CallNextHookEx(null_mut(), code, wp, lp)
}

static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// Install the global mouse hook on a dedicated thread. A low-level hook runs on the thread that
/// installed it, and Windows waits for it on every mouse move system-wide, so it must never share
/// a thread with painting or font loading, or the whole PC's cursor stutters.
fn spawn_mouse_hook() -> bool {
    let (tx, rx) = mpsc::channel::<bool>();
    std::thread::spawn(move || unsafe {
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_TIME_CRITICAL);
        let mut hook = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_ll), GetModuleHandleW(null()), 0);
        if hook.is_null() {
            log(&format!("mouse hook FAILED (err={})", GetLastError()));
            let _ = tx.send(false);
            return;
        }
        HOOK_THREAD_ID.store(GetCurrentThreadId(), Ordering::Relaxed);
        let _ = tx.send(true);
        let mut msg: MSG = mem::zeroed();
        // Windows can silently drop a low-level hook (e.g. after a system stall), which would leave
        // the pill ignoring the mouse. It cannot be detected, so install a fresh one every 30 s.
        SetTimer(null_mut(), 0, 30_000, None);
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_TIMER {
                let fresh = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_ll), GetModuleHandleW(null()), 0);
                if !fresh.is_null() {
                    UnhookWindowsHookEx(hook);
                    hook = fresh;
                }
            }
        }
        UnhookWindowsHookEx(hook);
    });
    rx.recv_timeout(Duration::from_secs(3)).unwrap_or(false)
}

unsafe extern "system" fn win_event(_h: HWINEVENTHOOK, _ev: u32, _hwnd: HWND, _o: i32, _c: i32, _t: u32, _ms: u32) {
    PostMessageW(MAIN_HWND.load(Ordering::Relaxed) as HWND, WM_APP_TOP, 0, 0);
}

// ============================================================================
// BACKENDS
// ============================================================================

// ---- thumbnails ------------------------------------------------------------
struct Thumb {
    id: u64, // unique per decoded image (a memory address can be reused, so it cannot identify an image)
    w: u32,
    h: u32,
    rgba: Vec<u8>, // straight alpha
}

static THUMB_ID: AtomicU64 = AtomicU64::new(1);

fn thumb_hash(t: &Thumb) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in t.rgba.iter().step_by(61) {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Decode an image, centre-crop to a square, resize to `target` x `target`.
fn decode_thumb(bytes: &[u8], target: u32) -> Option<Thumb> {
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let side = w.min(h);
    let (x0, y0) = ((w - side) / 2, (h - side) / 2);
    let sq = image::imageops::crop_imm(&img, x0, y0, side, side).to_image();
    let r = image::imageops::resize(&sq, target, target, image::imageops::FilterType::Triangle);
    Some(Thumb { id: THUMB_ID.fetch_add(1, Ordering::Relaxed), w: target, h: target, rgba: r.into_raw() })
}

/// The built-in logo, resampled straight to `d` physical px so it stays crisp.
fn logo_pixmap(d: u32) -> Option<Pixmap> {
    let img = image::load_from_memory(LOGO_PNG).ok()?.to_rgba8();
    let r = image::imageops::resize(&img, d, d, image::imageops::FilterType::Lanczos3);
    thumb_to_pixmap(&Thumb { id: 0, w: d, h: d, rgba: r.into_raw() })
}

/// Logo pixmaps for every place album art appears, prepared once at startup.
struct Logo {
    popup: Option<Pixmap>,
    small: Option<Pixmap>,
    big: Option<Pixmap>,
}

impl Logo {
    fn load(s: f32) -> Logo {
        let px = |logical: f32| (logical * s).round() as u32;
        let (p, a, b) = (px(76.0), px(ring_art_diameter(132.0)), px(ring_art_diameter(300.0)));
        let logo = Logo {
            popup: logo_pixmap(p).and_then(|pm| mask_art(&pm, p, Some(8.0 * s))),
            small: logo_pixmap(a).and_then(|pm| mask_art(&pm, a, None)),
            big: logo_pixmap(b).and_then(|pm| mask_art(&pm, b, None)),
        };
        if logo.popup.is_none() {
            log("could not decode the built-in logo (is the image crate's png feature enabled?)");
        }
        logo
    }
}

fn thumb_to_pixmap(t: &Thumb) -> Option<Pixmap> {
    let mut pm = Pixmap::new(t.w, t.h)?;
    let dst = pm.data_mut();
    if dst.len() != t.rgba.len() {
        return None;
    }
    for (d, s) in dst.chunks_exact_mut(4).zip(t.rgba.chunks_exact(4)) {
        let a = s[3] as u32;
        d[0] = ((s[0] as u32 * a + 127) / 255) as u8;
        d[1] = ((s[1] as u32 * a + 127) / 255) as u8;
        d[2] = ((s[2] as u32 * a + 127) / 255) as u8;
        d[3] = s[3];
    }
    Some(pm)
}

// ---- media session (GSMTC) ---------------------------------------------------
#[derive(Clone)]
struct MediaState {
    has_session: bool,
    title: String,
    artist: String,
    playing: bool,
    thumb: Option<Arc<Thumb>>,
    position: f64,
    duration: f64,
    pos_at: Instant,
    rate: f64,
    source: String,
    start: f64, // timeline start (seconds); seek targets are start + position
}

impl MediaState {
    fn empty() -> MediaState {
        MediaState {
            has_session: false,
            title: String::new(),
            artist: String::new(),
            playing: false,
            thumb: None,
            position: 0.0,
            duration: 0.0,
            pos_at: Instant::now(),
            rate: 1.0,
            source: String::new(),
            start: 0.0,
        }
    }
}

#[derive(Clone, Copy)]
enum MediaCmd {
    Prev,
    Toggle,
    Next,
    Seek(f64), // absolute timeline position in seconds
    Poll,      // just refresh now (wake-up call, no command)
}

struct MediaHandle {
    state: Arc<Mutex<MediaState>>,
    tx: mpsc::Sender<MediaCmd>,
    stop: Arc<AtomicBool>,
    active: Arc<AtomicBool>, // true while something on screen shows media info
}

impl MediaHandle {
    fn state(&self) -> MediaState {
        match self.state.lock() {
            Ok(g) => g.clone(),
            Err(_) => MediaState::empty(),
        }
    }

    fn command(&self, c: MediaCmd) {
        let _ = self.tx.send(c);
    }

    /// Jump to an absolute timeline position (seconds). The displayed position updates immediately.
    fn seek(&self, abs_secs: f64) {
        if let Ok(mut g) = self.state.lock() {
            g.position = (abs_secs - g.start).max(0.0);
            g.pos_at = Instant::now();
        }
        let _ = self.tx.send(MediaCmd::Seek(abs_secs));
    }

    /// Poll only while the pill text, popup or dashboard is showing media info; otherwise sleep.
    fn set_active(&self, on: bool) {
        if self.active.swap(on, Ordering::Relaxed) != on && on {
            let _ = self.tx.send(MediaCmd::Poll);
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(MediaCmd::Poll); // wake the thread so it can exit
    }
}

fn spawn_media() -> MediaHandle {
    let state = Arc::new(Mutex::new(MediaState::empty()));
    let (tx, rx) = mpsc::channel::<MediaCmd>();
    let stop = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicBool::new(false));
    let (s2, st2, a2) = (state.clone(), stop.clone(), active.clone());
    std::thread::spawn(move || media_thread(s2, rx, st2, a2));
    MediaHandle { state, tx, stop, active }
}

fn pretty_source(aumid: &str) -> String {
    let mut s = aumid.trim().rsplit('!').next().unwrap_or("").to_string();
    if s.to_lowercase().ends_with(".exe") {
        s.truncate(s.len() - 4);
    }
    if let Some(i) = s.rfind('.') {
        s = s[i + 1..].to_string();
    }
    if let Some(i) = s.find('_') {
        s.truncate(i);
    }
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

fn filetime_now() -> i64 {
    unsafe {
        let mut ft: FILETIME = mem::zeroed();
        GetSystemTimeAsFileTime(&mut ft);
        (((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64)) as i64
    }
}

fn read_thumbnail(props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties) -> Option<Arc<Thumb>> {
    use windows::core::Interface;
    use windows::Storage::Streams::{DataReader, IInputStream};
    let reference = props.Thumbnail().ok()?;
    let stream = reference.OpenReadAsync().ok()?.get().ok()?;
    let size = stream.Size().ok()? as u32;
    if size == 0 {
        return None;
    }
    let input: IInputStream = stream.cast().ok()?;
    let reader = DataReader::CreateDataReader(&input).ok()?;
    // LoadAsync returns a DataReaderLoadOperation; view it as IAsyncOperation<u32> to block on it
    let load: windows::Foundation::IAsyncOperation<u32> = reader.LoadAsync(size).ok()?.cast().ok()?;
    load.get().ok()?;
    let mut buf = vec![0u8; size as usize];
    reader.ReadBytes(&mut buf).ok()?;
    decode_thumb(&buf, 256).map(Arc::new)
}

/// Artwork already read for recent tracks, so switching between sessions (several playing tabs)
/// never re-decodes an image and the same `Arc` is handed out each time.
struct ThumbCache {
    map: HashMap<(String, String, String), ThumbEntry>,
    last: HashMap<String, (String, u64)>, // per source: (track, picture hash) of the last confirmed artwork
}

struct ThumbEntry {
    thumb: Option<Arc<Thumb>>,
    tries: u32,
    suspect: bool, // same picture as the previous track: maybe the old artwork that has not been replaced yet
    hash: u64,
}

fn poll_session(
    s: &windows::Media::Control::GlobalSystemMediaTransportControlsSession,
    cache: &mut ThumbCache,
) -> windows::core::Result<MediaState> {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionPlaybackStatus as Status;
    let props = s.TryGetMediaPropertiesAsync()?.get()?;
    let title = props.Title().map(|h| h.to_string()).unwrap_or_default();
    let artist = props.Artist().map(|h| h.to_string()).unwrap_or_default();

    // only read the thumbnail once per track (per source); retry a few times because apps
    // often publish artwork slightly after the title
    let source = s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
    let k = (source.clone(), title.clone(), artist.clone());
    if cache.map.len() > 12 && !cache.map.contains_key(&k) {
        cache.map.clear();
    }
    let track_id = format!("{}\u{1}{}", title, artist);
    let prev = cache.last.get(&source).cloned();
    let entry = cache.map.entry(k).or_insert(ThumbEntry { thumb: None, tries: 0, suspect: false, hash: 0 });
    if (entry.thumb.is_none() && entry.tries < 6) || (entry.suspect && entry.tries < 30) {
        entry.tries += 1;
        if let Some(t) = read_thumbnail(&props) {
            let h = thumb_hash(&t);
            if entry.thumb.is_none() || h != entry.hash {
                entry.thumb = Some(t);
                entry.hash = h;
            }
            // Browsers often keep showing the previous track's picture for a while after the title changed.
            // A picture equal to the previous track's is shown right away (same album is common), but re-read
            // for a few seconds so the real artwork replaces it as soon as the app publishes it.
            entry.suspect = matches!(&prev, Some((pid, ph)) if *pid != track_id && *ph == h);
        }
    }
    let thumb = entry.thumb.clone();
    let (has, susp, hash) = (entry.thumb.is_some(), entry.suspect, entry.hash);
    if has && !susp {
        cache.last.insert(source.clone(), (track_id, hash));
    }

    let info = s.GetPlaybackInfo()?;
    let playing = info.PlaybackStatus()? == Status::Playing;
    let mut rate = info.PlaybackRate().and_then(|r| r.Value()).unwrap_or(1.0);
    if rate == 0.0 {
        rate = 1.0;
    }

    let (mut position, mut duration, mut start_out) = (0.0f64, 0.0f64, 0.0f64);
    if let Ok(tl) = s.GetTimelineProperties() {
        let start = tl.StartTime().map(|t| t.Duration).unwrap_or(0) as f64 / 1e7;
        start_out = start;
        let end = tl.EndTime().map(|t| t.Duration).unwrap_or(0) as f64 / 1e7;
        let pos = tl.Position().map(|t| t.Duration).unwrap_or(0) as f64 / 1e7;
        duration = (end - start).max(0.0);
        position = (pos - start).max(0.0);
        if playing && duration > 0.0 {
            if let Ok(lu) = tl.LastUpdatedTime() {
                let age = (filetime_now() - lu.UniversalTime) as f64 / 1e7;
                if age > 0.0 && age < 86400.0 {
                    position += age * rate;
                }
            }
        }
        if duration > 0.0 {
            position = position.min(duration);
        }
    }
    Ok(MediaState { has_session: true, title, artist, playing, thumb, position, duration, pos_at: Instant::now(), rate, source, start: start_out })
}

fn run_media_cmd(mgr: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager, cmd: MediaCmd) {
    if let MediaCmd::Poll = cmd {
        return;
    }
    if let Ok(s) = mgr.GetCurrentSession() {
        let r = match cmd {
            MediaCmd::Poll => return,
            MediaCmd::Prev => s.TrySkipPreviousAsync().and_then(|a| a.get()),
            MediaCmd::Next => s.TrySkipNextAsync().and_then(|a| a.get()),
            MediaCmd::Toggle => s.TryTogglePlayPauseAsync().and_then(|a| a.get()),
            MediaCmd::Seek(secs) => s.TryChangePlaybackPositionAsync((secs * 1e7) as i64).and_then(|a| a.get()),
        };
        if let Err(e) = r {
            log(&format!("media command failed: {}", e));
        }
    }
}

fn media_thread(state: Arc<Mutex<MediaState>>, rx: mpsc::Receiver<MediaCmd>, stop: Arc<AtomicBool>, active: Arc<AtomicBool>) {
    use windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager as Manager;
    unsafe {
        let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED);
    }
    let mgr = match Manager::RequestAsync().and_then(|a| a.get()) {
        Ok(m) => m,
        Err(e) => {
            log(&format!("could not get media session manager: {}", e));
            return;
        }
    };
    let mut cache = ThumbCache { map: HashMap::new(), last: HashMap::new() };
    while !stop.load(Ordering::Relaxed) {
        let mut delay = MEDIA_POLL_IDLE;
        match mgr.GetCurrentSession() {
            Err(_) => {
                cache.map.clear();
                if let Ok(mut g) = state.lock() {
                    *g = MediaState::empty();
                }
            }
            Ok(s) => match poll_session(&s, &mut cache) {
                Ok(ms) => {
                    if let Ok(mut g) = state.lock() {
                        *g = ms;
                    }
                    delay = MEDIA_POLL_ACTIVE;
                }
                Err(e) => log(&format!("media poll failed: {}", e)),
            },
        }
        // nothing on screen needs media info: sleep until woken (a wake-up or command ends the wait)
        if !active.load(Ordering::Relaxed) {
            delay = 600.0;
        }
        let deadline = Instant::now() + Duration::from_secs_f64(delay);
        loop {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match rx.recv_timeout(left) {
                Ok(MediaCmd::Poll) => break,
                Ok(cmd) => {
                    run_media_cmd(&mgr, cmd);
                    std::thread::sleep(Duration::from_millis(250));
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
    }
}

// ---- audio loopback + FFT ------------------------------------------------------
struct AudioOut {
    target: [f32; NUM_BARS],
    vu: f32,
    last_data: Option<Instant>,
}

struct AudioHandle {
    out: Arc<Mutex<AudioOut>>,
    stop: Arc<AtomicBool>,
    thread: std::thread::Thread,
}

impl AudioHandle {
    /// (target bars, vu, fresh)
    fn read(&self) -> ([f32; NUM_BARS], f32, bool) {
        match self.out.lock() {
            Ok(g) => {
                let fresh = g.last_data.map(|t| t.elapsed() < Duration::from_millis(150)).unwrap_or(false);
                (g.target, g.vu, fresh)
            }
            Err(_) => ([0.0; NUM_BARS], 0.0, false),
        }
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
        self.thread.unpark();
    }
}

fn spawn_audio() -> AudioHandle {
    let out = Arc::new(Mutex::new(AudioOut { target: [0.0; NUM_BARS], vu: 0.0, last_data: None }));
    let stop = Arc::new(AtomicBool::new(false));
    let (o2, s2) = (out.clone(), stop.clone());
    let h = std::thread::spawn(move || audio_thread(o2, s2));
    AudioHandle { out, stop, thread: h.thread().clone() }
}

fn sleep_interruptible(stop: &AtomicBool, secs: f64) {
    let end = Instant::now() + Duration::from_secs_f64(secs);
    while !stop.load(Ordering::Relaxed) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::park_timeout(left); // one wait; stop() unparks us
    }
}

struct AudioProc {
    out: Arc<Mutex<AudioOut>>,
    channels: usize,
    buf: Vec<f32>,
    window: Vec<f32>,
    ranges: Vec<(usize, usize)>,
    eq: [f32; NUM_BARS],
    fft: Arc<dyn rustfft::Fft<f32>>,
    scratch: Vec<rustfft::num_complex::Complex<f32>>,
    peak: f32,
    band_peak: [f32; NUM_BARS],
    decay: f32,
    active: bool, // last published block was loud enough to show bars
    woke_at: Instant, // last time the UI thread was woken
}

impl AudioProc {
    fn new(rate: f32, channels: usize, out: Arc<Mutex<AudioOut>>) -> AudioProc {
        let mut planner = rustfft::FftPlanner::<f32>::new();
        let fft = planner.plan_fft_forward(BLOCK);
        let window: Vec<f32> = (0..BLOCK).map(|n| 0.5 - 0.5 * (2.0 * std::f32::consts::PI * n as f32 / (BLOCK as f32 - 1.0)).cos()).collect();

        let ranges = band_ranges(rate);
        let eq = [1.0f32; NUM_BARS]; // the real curve is built per block from the bass/treble setting

        let decay = 0.5f32.powf(HOP as f32 / rate / AUTO_GAIN_HALF_LIFE.max(0.1));
        AudioProc {
            out,
            channels: channels.max(1),
            buf: Vec::with_capacity(BLOCK * 2),
            window,
            ranges,
            eq,
            fft,
            scratch: vec![rustfft::num_complex::Complex::new(0.0, 0.0); BLOCK],
            peak: MIN_PEAK,
            band_peak: [MIN_PEAK; NUM_BARS],
            active: false,
            woke_at: Instant::now(),
            decay,
        }
    }

    fn push_f32(&mut self, d: &[f32]) {
        for frame in d.chunks(self.channels) {
            let m: f32 = frame.iter().sum::<f32>() / frame.len() as f32;
            self.buf.push(m);
        }
        self.drain();
    }

    fn push_i16(&mut self, d: &[i16]) {
        for frame in d.chunks(self.channels) {
            let m: f32 = frame.iter().map(|&s| s as f32 / 32768.0).sum::<f32>() / frame.len() as f32;
            self.buf.push(m);
        }
        self.drain();
    }

    fn drain(&mut self) {
        while self.buf.len() >= BLOCK {
            self.process();
            self.buf.drain(..HOP);
        }
    }

    fn publish(&mut self, target: [f32; NUM_BARS], vu: f32) {
        if let Ok(mut o) = self.out.lock() {
            o.target = target;
            o.vu = vu;
            o.last_data = Some(Instant::now());
        }
        // silence -> sound: wake the UI thread, whose timer sleeps while nothing plays
        let loud = vu > 0.02;
        // Loopback sends no blocks at all while nothing plays, so `active` can stay true across a pause,
        // and a posted message can be lost. Therefore also repeat the wake-up once a second.
        if loud && (!self.active || self.woke_at.elapsed() >= Duration::from_secs(1)) {
            self.woke_at = Instant::now();
            unsafe {
                PostMessageW(MAIN_HWND.load(Ordering::Relaxed) as HWND, WM_APP_AUDIO, 0, 0);
            }
        }
        self.active = loud;
    }

    fn process(&mut self) {
        if self.buf[..BLOCK].iter().all(|v| v.abs() < SILENCE) {
            self.publish([0.0; NUM_BARS], 0.0);
            return;
        }
        for i in 0..BLOCK {
            self.scratch[i] = rustfft::num_complex::Complex::new(self.buf[i] * self.window[i], 0.0);
        }
        self.fft.process(&mut self.scratch);
        let eq = band_eq(A_TILT.load(Ordering::Relaxed) as i32);
        let levels = band_levels(&self.scratch, BLOCK as f32 / 2.0, &self.ranges, &eq);
        let rms = (self.buf[..BLOCK].iter().map(|v| v * v).sum::<f32>() / BLOCK as f32).sqrt();
        let frame_max = levels.iter().cloned().fold(0.0f32, f32::max);
        let mode = A_MODE.load(Ordering::Relaxed);
        let sens = f32::from_bits(A_SENS.load(Ordering::Relaxed));
        let gamma = f32::from_bits(A_GAMMA.load(Ordering::Relaxed));
        let gate = if mode == 1 { 1e-4 } else { NOISE_GATE };
        let mut target = [0f32; NUM_BARS];
        let mut vu = 0.0f32;
        if frame_max >= gate {
            target = shape_levels(&levels, frame_max, rms, &mut self.peak, &mut self.band_peak, self.decay, mode, sens, gamma);
            vu = target.iter().sum::<f32>() / NUM_BARS as f32;
        }
        self.publish(target, vu);
    }
}

fn run_capture(out: &Arc<Mutex<AudioOut>>, stop: &Arc<AtomicBool>) -> Result<(), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let device = host.default_output_device().ok_or_else(|| "no default output device".to_string())?;
    let out_name = device.name().unwrap_or_default();
    let cfg = device.default_output_config().map_err(|e| e.to_string())?;
    let channels = cfg.channels() as usize;
    let rate = cfg.sample_rate().0 as f32;
    let fmt = cfg.sample_format();
    let stream_cfg: cpal::StreamConfig = cfg.into();
    let mut proc = AudioProc::new(rate, channels, out.clone());
    let failed = Arc::new(AtomicBool::new(false));
    let failed_cb = failed.clone();
    let err_fn = move |e: cpal::StreamError| {
        if !failed_cb.swap(true, Ordering::Relaxed) {
            log(&format!("audio stream error: {}", e));
        }
    };
    let stream = match fmt {
        cpal::SampleFormat::F32 => device.build_input_stream(&stream_cfg, move |d: &[f32], _: &cpal::InputCallbackInfo| proc.push_f32(d), err_fn, None),
        cpal::SampleFormat::I16 => device.build_input_stream(&stream_cfg, move |d: &[i16], _: &cpal::InputCallbackInfo| proc.push_i16(d), err_fn, None),
        other => return Err(format!("unsupported sample format {:?}", other)),
    }
    .map_err(|e| e.to_string())?;
    stream.play().map_err(|e| e.to_string())?;
    log(&format!("audio capture started on '{}' ({} ch, {} Hz)", out_name, channels, rate));
    loop {
        sleep_interruptible(stop, DEVICE_CHECK_SECONDS);
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if failed.load(Ordering::Relaxed) {
            log("restarting audio capture after a stream error");
            return Ok(());
        }
        let current = host.default_output_device().and_then(|d| d.name().ok()).unwrap_or_else(|| out_name.clone());
        if current != out_name {
            log(&format!("default output changed ('{}' -> '{}'); restarting capture", out_name, current));
            return Ok(());
        }
    }
}

fn audio_thread(out: Arc<Mutex<AudioOut>>, stop: Arc<AtomicBool>) {
    let mut fails = 0u32;
    while !stop.load(Ordering::Relaxed) {
        let mut delay = 0.5f64;
        match run_capture(&out, &stop) {
            Ok(()) => fails = 0,
            Err(e) => {
                fails += 1;
                if fails == 1 {
                    log(&format!("audio capture failed - will retry with backoff: {}", e));
                }
                delay = (3.0 * fails as f64).min(30.0);
            }
        }
        sleep_interruptible(&stop, delay);
    }
}

// ---- weather (Open-Meteo, background thread, cached) -----------------------------
#[derive(Clone)]
struct Weather {
    temp: f64,
    feels: f64,
    code: i64,
    is_day: bool,
    hi: f64,
    lo: f64,
}

struct WeatherShared {
    data: Option<Weather>,
    ver: u32,
    failed: bool,
    busy: bool,
    next: Instant,
}

#[derive(Clone, Copy, PartialEq)]
enum Wx {
    Clear,
    PartlyCloudy,
    Cloudy,
    Fog,
    Rain,
    Snow,
    Thunder,
    Unknown,
}

fn wmo_info(code: i64) -> (Wx, &'static str) {
    match code {
        0 => (Wx::Clear, "Clear sky"),
        1 => (Wx::Clear, "Mainly clear"),
        2 => (Wx::PartlyCloudy, "Partly cloudy"),
        3 => (Wx::Cloudy, "Overcast"),
        45 | 48 => (Wx::Fog, "Fog"),
        51 | 53 => (Wx::Rain, "Drizzle"),
        55 => (Wx::Rain, "Heavy drizzle"),
        61 => (Wx::Rain, "Light rain"),
        63 | 80 | 81 => (Wx::Rain, "Rain"),
        65 | 82 => (Wx::Rain, "Heavy rain"),
        71 | 73 | 77 | 85 => (Wx::Snow, "Snow"),
        75 | 86 => (Wx::Snow, "Heavy snow"),
        95 | 96 | 99 => (Wx::Thunder, "Thunderstorm"),
        _ => (Wx::Unknown, "Unknown"),
    }
}

fn fetch_weather() -> Result<Weather, String> {
    let unit = if WEATHER_FAHRENHEIT { "fahrenheit" } else { "celsius" };
    let url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={}&longitude={}&current=temperature_2m,apparent_temperature,weather_code,is_day&daily=temperature_2m_max,temperature_2m_min&timezone=auto&forecast_days=1&temperature_unit={}",
        WEATHER_LAT, WEATHER_LON, unit
    );
    // Windows' own TLS (schannel) instead of a bundled rustls: noticeably smaller exe
    let tls = native_tls::TlsConnector::new().map_err(|e| e.to_string())?;
    let agent = ureq::AgentBuilder::new().tls_connector(Arc::new(tls)).build();
    let v: serde_json::Value = agent
        .get(&url)
        .timeout(Duration::from_secs(8))
        .call()
        .map_err(|e| e.to_string())?
        .into_json()
        .map_err(|e| e.to_string())?;
    let cur = &v["current"];
    let day = &v["daily"];
    Ok(Weather {
        temp: cur["temperature_2m"].as_f64().ok_or("no temperature")?,
        feels: cur["apparent_temperature"].as_f64().unwrap_or(0.0),
        code: cur["weather_code"].as_i64().unwrap_or(-1),
        is_day: cur["is_day"].as_i64().unwrap_or(1) != 0,
        hi: day["temperature_2m_max"][0].as_f64().unwrap_or(0.0),
        lo: day["temperature_2m_min"][0].as_f64().unwrap_or(0.0),
    })
}

fn weather_refresh(sh: &Arc<Mutex<WeatherShared>>) {
    {
        let mut g = match sh.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        if g.busy || Instant::now() < g.next {
            return;
        }
        g.busy = true;
    }
    let sh2 = sh.clone();
    std::thread::spawn(move || {
        let r = fetch_weather();
        if let Ok(mut g) = sh2.lock() {
            match r {
                Ok(w) => {
                    g.data = Some(w);
                    g.ver += 1;
                    g.failed = false;
                    g.next = Instant::now() + WEATHER_REFRESH;
                }
                Err(e) => {
                    log(&format!("weather fetch failed: {}", e));
                    g.failed = true;
                    g.next = Instant::now() + Duration::from_secs(60);
                }
            }
            g.busy = false;
        }
    });
}

// ---- account picture (profile avatar) --------------------------------------------
struct AvatarShared {
    thumb: Option<Thumb>,
    done: bool,
}

fn spawn_avatar(sh: Arc<Mutex<AvatarShared>>) {
    std::thread::spawn(move || {
        let t = find_account_picture().and_then(|p| std::fs::read(p).ok()).and_then(|b| decode_thumb(&b, 256));
        if let Ok(mut g) = sh.lock() {
            g.thumb = t;
            g.done = true;
        }
    });
}

fn find_account_picture() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let out = std::process::Command::new("whoami").args(["/user", "/fo", "csv", "/nh"]).creation_flags(0x0800_0000).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).to_string();
    let sid = s.trim().split(',').nth(1)?.trim().trim_matches('"').to_string();
    let key = format!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\AccountPicture\\Users\\{}", sid);
    for name in ["Image448", "Image240", "Image192", "Image96"] {
        if let Some(p) = reg_string(HKEY_LOCAL_MACHINE, &key, name) {
            if std::path::Path::new(&p).exists() {
                return Some(p);
            }
        }
    }
    None
}

// ---- window list / focus / icons ---------------------------------------------------
#[derive(Clone, PartialEq)]
struct WinInfo {
    hwnd: isize,
    title: String,
    exe: String,
}

fn window_exe(hwnd: HWND) -> String {
    unsafe {
        let mut pid: u32 = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 {
            return String::new();
        }
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut len: u32 = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len);
        CloseHandle(h);
        if ok != 0 {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
    let out = &mut *(lp as *mut Vec<WinInfo>);
    if IsWindowVisible(hwnd) == 0 || !GetWindow(hwnd, GW_OWNER).is_null() {
        return 1;
    }
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    if (ex & WS_EX_TOOLWINDOW) != 0 && (ex & WS_EX_APPWINDOW) == 0 {
        return 1;
    }
    let mut cloaked: u32 = 0;
    DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED as u32, &mut cloaked as *mut u32 as *mut c_void, 4);
    if cloaked != 0 {
        return 1;
    }
    let n = GetWindowTextLengthW(hwnd);
    if n <= 0 {
        return 1;
    }
    let mut buf = vec![0u16; n as usize + 1];
    let got = GetWindowTextW(hwnd, buf.as_mut_ptr(), n + 1);
    if got <= 0 {
        return 1;
    }
    let title = String::from_utf16_lossy(&buf[..got as usize]).trim().to_string();
    if title.is_empty() || title == "Program Manager" {
        return 1;
    }
    out.push(WinInfo { hwnd: hwnd as isize, title, exe: window_exe(hwnd) });
    1
}

fn list_app_windows() -> Vec<WinInfo> {
    let mut v: Vec<WinInfo> = Vec::new();
    unsafe {
        EnumWindows(Some(enum_cb), &mut v as *mut Vec<WinInfo> as LPARAM);
    }
    v
}

fn focus_window(hwnd: isize) {
    unsafe {
        let h = hwnd as HWND;
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        }
        keybd_event(VK_MENU as u8, 0, 0, 0); // tap ALT so Windows lets us take the foreground
        keybd_event(VK_MENU as u8, 0, KEYEVENTF_KEYUP, 0);
        SetForegroundWindow(h);
    }
}

/// Draw an HICON onto an opaque `bg` square (32x32) and return it as a pixmap.
fn render_icon_on(hicon: HICON, bg: Rgba) -> Option<Pixmap> {
    unsafe {
        let screen = GetDC(null_mut());
        let dc = CreateCompatibleDC(screen);
        let mut bi: BITMAPINFO = mem::zeroed();
        bi.bmiHeader.biSize = mem::size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = 32;
        bi.bmiHeader.biHeight = -32;
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB;
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(screen, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        ReleaseDC(null_mut(), screen);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp as HGDIOBJ);
        let px = std::slice::from_raw_parts_mut(bits as *mut u8, 32 * 32 * 4);
        for p in px.chunks_exact_mut(4) {
            p[0] = bg[2];
            p[1] = bg[1];
            p[2] = bg[0];
            p[3] = 255;
        }
        DrawIconEx(dc, 0, 0, hicon, 32, 32, 0, null_mut(), DI_NORMAL);
        let pm = Pixmap::new(32, 32).map(|mut pm| {
            for (d, s) in pm.data_mut().chunks_exact_mut(4).zip(px.chunks_exact(4)) {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = 255;
            }
            pm
        });
        SelectObject(dc, old);
        DeleteObject(bmp as HGDIOBJ);
        DeleteDC(dc);
        pm
    }
}

/// (normal, hover) icon pixmaps for an executable, composed over the tile colours.
fn icon_pair_for_exe(path: &str) -> Option<(Pixmap, Pixmap)> {
    if path.is_empty() {
        return None;
    }
    unsafe {
        let mut sfi: SHFILEINFOW = mem::zeroed();
        let r = SHGetFileInfoW(wide(path).as_ptr(), 0, &mut sfi, mem::size_of::<SHFILEINFOW>() as u32, SHGFI_ICON | SHGFI_LARGEICON);
        if r == 0 || sfi.hIcon.is_null() {
            return None;
        }
        let a = render_icon_on(sfi.hIcon, D_CARD);
        let b = render_icon_on(sfi.hIcon, TILE_HOVER);
        DestroyIcon(sfi.hIcon);
        match (a, b) {
            (Some(a), Some(b)) => Some((a, b)),
            _ => None,
        }
    }
}

const TILE_HOVER: Rgba = [26, 39, 64, 255];

// ============================================================================
// DRAWING
// ============================================================================
impl Canvas {
    fn polygon(&mut self, pts: &[(f32, f32)], c: Rgba) {
        let s = self.s;
        let mut pb = PathBuilder::new();
        for (i, p) in pts.iter().enumerate() {
            let (x, y) = ((p.0 + self.ox) * s, (p.1 + self.oy) * s);
            if i == 0 {
                pb.move_to(x, y);
            } else {
                pb.line_to(x, y);
            }
        }
        pb.close();
        if let Some(path) = pb.finish() {
            self.fill(&path, c);
        }
    }

    /// Draw a square pixmap scaled to `size` logical px with its top-left at (x, y).
    fn blit_scaled(&mut self, src: &Pixmap, x: f32, y: f32, size: f32) {
        let sc = size * self.s / src.width() as f32;
        let (px, py) = (((x + self.ox) * self.s).round(), ((y + self.oy) * self.s).round());
        let paint = PixmapPaint { quality: FilterQuality::Bilinear, opacity: self.alpha, ..PixmapPaint::default() };
        self.pm.draw_pixmap(0, 0, src.as_ref(), &paint, Transform::from_row(sc, 0.0, 0.0, sc, px, py), self.mask.as_ref());
    }
}

// ---- taskbar pill ------------------------------------------------------------------
struct PillView<'a> {
    w: f32,
    h: f32,
    expanded: bool,
    text: &'a str,
    show_vis: bool,
}

/// What the cached pill background was rendered from.
#[derive(Clone, PartialEq)]
struct PillKey {
    w: u32,
    h: u32,
    expanded: bool,
    show_vis: bool,
    text: String,
}

// <<PORTABLE-BEGIN pill>>
/// Horizontal position of the visualizer capsule: (x, width).
fn pill_vis_rect(w: f32, show_vis: bool) -> (f32, f32) {
    let bars_w = NUM_BARS as f32 * BAR_WIDTH + (NUM_BARS as f32 - 1.0) * BAR_GAP;
    let vis_w = if show_vis { PAD * 2.0 + bars_w } else { 0.0 };
    (w - vis_w, vis_w)
}

/// Height of each bar in quarter physical pixels: two frames with equal values look the same.
fn pill_bar_steps(display: &[f32; NUM_BARS], h: f32, s: f32, bar_h: f32) -> [u16; NUM_BARS] {
    let max_h = bar_h.min(h - 8.0);
    let mut out = [0u16; NUM_BARS];
    for (o, &v) in out.iter_mut().zip(display.iter()) {
        *o = ((v.clamp(0.0, 1.0) * max_h).max(1.5) * s * 4.0).round() as u16;
    }
    out
}

/// Physical-pixel rectangle that contains every bar and peak cap.
fn pill_bar_area(w: f32, h: f32, s: f32, bar_h: f32) -> (i32, i32, i32, i32) {
    let (vx, vis_w) = pill_vis_rect(w, true);
    let max_h = bar_h.min(h - 8.0);
    let base = (h + max_h) / 2.0;
    (
        (((vx + PAD) * s).floor() as i32 - 1).max(0),
        (((base - max_h.max(1.5)) * s).floor() as i32 - 1).max(0),
        ((vx + vis_w - PAD) * s).ceil() as i32 + 1,
        (base * s).ceil() as i32 + 1,
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_pill_bars(cv: &mut Canvas, w: f32, h: f32, steps: &[u16; NUM_BARS], peaks: &[u16; NUM_BARS], bar_h: f32, mirror: bool, show_peaks: bool, p: &VisPaint) {
    let (vx, _) = pill_vis_rect(w, true);
    let max_h = bar_h.min(h - 8.0);
    let base = (h + max_h) / 2.0;
    let mid = h / 2.0;
    let start = vx + PAD;
    for (i, &q) in steps.iter().enumerate() {
        let bh = q as f32 / (4.0 * cv.s);
        let x = start + i as f32 * (BAR_WIDTH + BAR_GAP);
        let col = p.at(i as f32 / (NUM_BARS - 1) as f32);
        let top = if mirror { mid - bh / 2.0 } else { base - bh };
        cv.bar(x, top, BAR_WIDTH, bh, 1.0, col);
        if show_peaks {
            let ph = peaks[i] as f32 / (4.0 * cv.s);
            if ph > bh + 2.0 {
                let cap = mix(col, P_WHITE, 0.55);
                if mirror {
                    cv.bar(x, mid - ph / 2.0, BAR_WIDTH, 1.6, 0.8, cap);
                    cv.bar(x, mid + ph / 2.0 - 1.6, BAR_WIDTH, 1.6, 0.8, cap);
                } else {
                    cv.bar(x, base - ph, BAR_WIDTH, 1.6, 0.8, cap);
                }
            }
        }
    }
}
// <<PORTABLE-END>>

/// Everything in the pill except the moving bars.
fn draw_pill_base(cv: &mut Canvas, f: &mut Fonts, v: &PillView) {
    cv.clear();
    let (w, h) = (v.w, v.h);
    if !v.expanded && w <= 26.0 {
        cv.rect(0.0, 0.0, w, h, HIT); // invisible but clickable
        cv.circle_stroke(w / 2.0, h / 2.0, 5.0, 2.0, P_FG);
        return;
    }
    let (vx, vis_w) = pill_vis_rect(w, v.show_vis);
    let gap = if !v.text.is_empty() && v.show_vis { 6.0 } else { 0.0 };
    let media_w = (w - vis_w - gap).max(0.0);
    let radius = (h / 2.0).min(16.0);
    if !v.text.is_empty() && media_w > 16.0 {
        cv.rrect(0.5, 0.5, media_w - 1.0, h - 1.0, radius, P_BG);
        cv.rrect_stroke(0.5, 0.5, media_w - 1.0, h - 1.0, radius, 1.0, P_BORDER);
        f.draw(cv, FontId::Semi, 12.0, PAD, h / 2.0, v.text, P_FG, Al::L);
    }
    if v.show_vis {
        cv.rrect(vx + 0.5, 0.5, vis_w - 1.0, h - 1.0, radius, P_BG);
        cv.rrect_stroke(vx + 0.5, 0.5, vis_w - 1.0, h - 1.0, radius, 1.0, P_WHITE);
    }
}

// ---- compact popup player -------------------------------------------------------------
const POPUP_W: f32 = 335.0;
const POPUP_H: f32 = 160.0;
const VU_RED: Rgba = [239, 68, 68, 255];

struct PopupView {
    title: String,
    artist: String,
    playing: bool,
    pos_txt: String,
    dur_txt: String,
    frac: f32,
    vu: f32,
    hover: i32, // 0 none, 1 prev, 2 play, 3 next
    knob: bool, // show the seek knob (hovering / dragging the bar)
    accent: Rgba,
}

fn popup_btn_rects() -> [(f32, f32, f32, f32); 3] {
    [(151.5, 76.0, 26.0, 26.0), (183.5, 74.0, 30.0, 30.0), (219.5, 76.0, 26.0, 26.0)]
}

/// Clickable area of the popup's progress bar (logical px), taller than the bar itself.
fn popup_prog_rect() -> (f32, f32, f32, f32) {
    (62.0, 110.0, 211.0, 22.0)
}

/// Dotted VU meter (8 dots, lit from the bottom).
fn draw_vu_dots(cv: &mut Canvas, vu: f32) {
    let dots = 8usize;
    let lit = ((vu.clamp(0.0, 1.0) * dots as f32).round() as usize).min(dots);
    let spacing = (76.0 - dots as f32 * 4.0) / (dots as f32 + 1.0);
    for i in 0..dots {
        let y = 27.0 + spacing + i as f32 * (4.0 + spacing) + 2.0;
        let on = i >= dots - lit;
        cv.circle(302.0, y, 2.0, if on { VU_RED } else { P_TRACK });
    }
}

fn draw_popup(cv: &mut Canvas, f: &mut Fonts, v: &PopupView, thumb: Option<&Pixmap>) {
    cv.clear();
    cv.rrect(12.0, 12.0, 311.0, 136.0, 12.0, P_BG);
    cv.rrect_stroke(12.5, 12.5, 310.0, 135.0, 12.0, 1.0, P_BORDER);

    match thumb {
        Some(t) => cv.blit(t, 26.0, 26.0),
        None => {
            cv.rrect(26.0, 26.0, 76.0, 76.0, 8.0, P_TRACK);
            f.draw(cv, FontId::Icons, 24.0, 64.0, 64.0, "\u{E8D6}", [113, 113, 122, 255], Al::C);
        }
    }
    let title = f.elide(cv.s, FontId::Bold, 13.0, &v.title, 160.0);
    f.draw(cv, FontId::Bold, 13.0, 116.0, 36.0, &title, P_FG, Al::L);
    let artist = f.elide(cv.s, FontId::Ui, 11.0, &v.artist, 160.0);
    f.draw(cv, FontId::Ui, 11.0, 116.0, 58.0, &artist, P_SUB, Al::L);

    // transport buttons
    let r = popup_btn_rects();
    if v.hover == 1 {
        cv.rrect(r[0].0, r[0].1, r[0].2, r[0].3, 6.0, [255, 255, 255, 26]);
    }
    if v.hover == 3 {
        cv.rrect(r[2].0, r[2].1, r[2].2, r[2].3, 6.0, [255, 255, 255, 26]);
    }
    cv.rrect(r[1].0, r[1].1, r[1].2, r[1].3, 14.0, [255, 255, 255, if v.hover == 2 { 32 } else { 13 }]);
    f.draw(cv, FontId::Icons, 15.0, r[0].0 + 13.0, r[0].1 + 13.0, "\u{E892}", P_FG, Al::C);
    f.draw(cv, FontId::Icons, 16.0, r[1].0 + 15.0, r[1].1 + 15.0, if v.playing { "\u{E769}" } else { "\u{E768}" }, v.accent, Al::C);
    f.draw(cv, FontId::Icons, 15.0, r[2].0 + 13.0, r[2].1 + 13.0, "\u{E893}", P_FG, Al::C);

    draw_vu_dots(cv, v.vu);
    // timeline
    f.draw(cv, FontId::Ui, 11.0, 60.0, 121.0, &v.pos_txt, P_SUB, Al::R);
    cv.rrect(68.0, 119.0, 199.0, 4.0, 2.0, P_TRACK);
    if v.frac > 0.0 {
        cv.rrect(68.0, 119.0, (199.0 * v.frac.clamp(0.0, 1.0)).max(4.0), 4.0, 2.0, v.accent);
    }
    if v.knob {
        cv.circle(68.0 + 199.0 * v.frac.clamp(0.0, 1.0), 121.0, 5.5, P_WHITE);
    }
    f.draw(cv, FontId::Ui, 11.0, 275.0, 121.0, &v.dur_txt, P_SUB, Al::L);
}

// ---- quit popup ---------------------------------------------------------------------------
const QUIT_W: f32 = 252.0;
const QUIT_H: f32 = 133.0;

fn quit_btn_rect() -> (f32, f32, f32, f32) {
    (26.0, 75.0, 200.0, 32.0)
}

/// The project logo mark (visualizer ring + play button), drawn small for UI use.
fn draw_logo(cv: &mut Canvas, cx: f32, cy: f32, size: f32) {
    let r = size / 2.0;
    let half = [0.45f32, 0.75, 0.5, 0.85, 0.65, 0.95, 0.5, 0.7, 0.4];
    let n = half.len() * 2;
    for i in 0..n {
        let v = if i < half.len() { half[i] } else { half[n - 1 - i] };
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::TAU / n as f32;
        let r0 = r * 0.66;
        let r1 = r0 + r * 0.34 * v;
        cv.line(cx + a.cos() * r0, cy + a.sin() * r0, cx + a.cos() * r1, cy + a.sin() * r1, (size * 0.07).max(1.2), BRAND);
    }
    cv.circle(cx, cy, r * 0.54, [16, 26, 44, 255]);
    cv.circle_stroke(cx, cy, r * 0.54, (size * 0.04).max(0.8), BRAND);
    cv.polygon(&[(cx - r * 0.16, cy - r * 0.24), (cx - r * 0.16, cy + r * 0.24), (cx + r * 0.28, cy)], [142, 193, 240, 255]);
}

fn draw_quit(cv: &mut Canvas, f: &mut Fonts, hover: bool) {
    cv.clear();
    cv.rrect(12.0, 12.0, 228.0, 109.0, 12.0, P_BG);
    cv.rrect_stroke(12.5, 12.5, 227.0, 108.0, 12.0, 1.0, P_BORDER);
    draw_logo(cv, 38.0, 35.0, 24.0);
    f.draw(cv, FontId::Bold, 13.0, 56.0, 35.0, "Taskbar Media", P_FG, Al::L);
    f.draw(cv, FontId::Ui, 11.0, 26.0, 60.0, "Closes the widget and audio capture", P_SUB, Al::L);
    let b = quit_btn_rect();
    cv.rrect(b.0, b.1, b.2, b.3, 8.0, if hover { [239, 68, 68, 56] } else { [255, 255, 255, 15] });
    f.draw(cv, FontId::Bold, 12.0, b.0 + b.2 / 2.0, b.1 + b.3 / 2.0, "Quit taskbar media", if hover { [252, 165, 165, 255] } else { P_FG }, Al::C);
}

// ---- window preview -----------------------------------------------------------------------
const PV_MAX_W: f32 = 360.0;
const PV_MAX_H: f32 = 225.0;
const PV_HEAD: f32 = 28.0;
const PV_PAD: f32 = 8.0;

fn draw_preview(cv: &mut Canvas, f: &mut Fonts, w: f32, h: f32, title: &str, icon: Option<&Pixmap>, note: &str) {
    cv.pm.fill(Color::from_rgba8(14, 22, 38, 255));
    cv.rrect_stroke(0.5, 0.5, w - 1.0, h - 1.0, 0.0, 1.0, [42, 58, 85, 255]);
    let mut x = PV_PAD;
    if let Some(ic) = icon {
        cv.blit_scaled(ic, x, (PV_HEAD - 16.0) / 2.0 + 2.0, 16.0);
        x += 24.0;
    }
    let t = f.elide(cv.s, FontId::Bold, 12.0, title, w - x - PV_PAD);
    f.draw(cv, FontId::Bold, 12.0, x, PV_HEAD / 2.0 + 2.0, &t, P_FG, Al::L);
    let (bx, by, bw, bh) = (PV_PAD, PV_HEAD + PV_PAD, w - 2.0 * PV_PAD, h - PV_HEAD - 2.0 * PV_PAD);
    cv.rect(bx, by, bw, bh, [6, 10, 18, 255]);
    if !note.is_empty() {
        f.draw(cv, FontId::Ui, 12.0, bx + bw / 2.0, by + bh / 2.0, note, D_DIM, Al::C);
    }
}

// ---- weather icon (vector, no emoji font needed) ----------------------------------------------
fn draw_cloud(cv: &mut Canvas, cx: f32, cy: f32, sz: f32, col: Rgba) {
    cv.rrect(cx - 0.36 * sz, cy + 0.02 * sz, 0.72 * sz, 0.22 * sz, 0.11 * sz, col);
    cv.circle(cx - 0.17 * sz, cy + 0.04 * sz, 0.16 * sz, col);
    cv.circle(cx + 0.03 * sz, cy - 0.06 * sz, 0.22 * sz, col);
    cv.circle(cx + 0.22 * sz, cy + 0.07 * sz, 0.15 * sz, col);
}

fn draw_sun(cv: &mut Canvas, cx: f32, cy: f32, r: f32) {
    let sun: Rgba = [250, 204, 21, 255];
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::FRAC_PI_4;
        cv.line(cx + a.cos() * r * 1.35, cy + a.sin() * r * 1.35, cx + a.cos() * r * 1.75, cy + a.sin() * r * 1.75, (r * 0.22).max(1.5), sun);
    }
    cv.circle(cx, cy, r, sun);
}

fn draw_weather_icon(cv: &mut Canvas, kind: Wx, is_day: bool, cx: f32, cy: f32, sz: f32) {
    let cloud: Rgba = [203, 213, 225, 255];
    let rain: Rgba = [96, 165, 250, 255];
    match kind {
        Wx::Clear => {
            if is_day {
                draw_sun(cv, cx, cy, sz * 0.24);
            } else {
                cv.circle(cx, cy, sz * 0.26, [226, 232, 240, 255]);
                cv.circle(cx + sz * 0.13, cy - sz * 0.09, sz * 0.22, D_CARD);
            }
        }
        Wx::PartlyCloudy => {
            if is_day {
                draw_sun(cv, cx - sz * 0.14, cy - sz * 0.14, sz * 0.15);
            } else {
                cv.circle(cx - sz * 0.14, cy - sz * 0.14, sz * 0.16, [226, 232, 240, 255]);
            }
            draw_cloud(cv, cx + sz * 0.04, cy + sz * 0.1, sz * 0.9, cloud);
        }
        Wx::Cloudy => draw_cloud(cv, cx, cy, sz, [148, 163, 184, 255]),
        Wx::Fog => {
            draw_cloud(cv, cx, cy - sz * 0.12, sz * 0.9, [148, 163, 184, 255]);
            for i in 0..3 {
                let y = cy + sz * (0.2 + 0.12 * i as f32);
                cv.line(cx - sz * 0.32, y, cx + sz * 0.32, y, sz * 0.06, [148, 163, 184, 255]);
            }
        }
        Wx::Rain => {
            draw_cloud(cv, cx, cy - sz * 0.12, sz * 0.9, [148, 163, 184, 255]);
            for i in 0..3 {
                let x = cx - sz * 0.22 + sz * 0.22 * i as f32;
                cv.line(x, cy + sz * 0.2, x - sz * 0.07, cy + sz * 0.4, sz * 0.07, rain);
            }
        }
        Wx::Snow => {
            draw_cloud(cv, cx, cy - sz * 0.12, sz * 0.9, [148, 163, 184, 255]);
            for i in 0..3 {
                let x = cx - sz * 0.22 + sz * 0.22 * i as f32;
                cv.circle(x, cy + sz * 0.32, sz * 0.05, [226, 240, 255, 255]);
            }
        }
        Wx::Thunder => {
            draw_cloud(cv, cx, cy - sz * 0.12, sz * 0.9, [100, 116, 139, 255]);
            cv.polygon(
                &[(cx + sz * 0.04, cy + sz * 0.1), (cx - sz * 0.1, cy + sz * 0.34), (cx, cy + sz * 0.34), (cx - sz * 0.06, cy + sz * 0.5), (cx + sz * 0.14, cy + sz * 0.26), (cx + sz * 0.03, cy + sz * 0.26)],
                [250, 204, 21, 255],
            );
        }
        Wx::Unknown => cv.circle_stroke(cx, cy, sz * 0.25, 2.0, D_MUTED),
    }
}

// ---- dashboard -----------------------------------------------------------------------------------
const PANEL_W: f32 = 760.0;
const PANEL_H: f32 = 490.0;
const TABS_BOTTOM: f32 = 55.0;
const CAL_X: f32 = 261.0;
const CAL_Y: f32 = 235.0;
const CAL_W: f32 = 250.0;
const CAL_H: f32 = 228.0;
const TILE_COLS: usize = 3;
const TILE_H: f32 = 62.0;
const TILE_GAP: f32 = 10.0;
const VIEW: (f32, f32, f32, f32) = (17.0, 91.0, 726.0, 368.0);

fn tile_w() -> f32 {
    (726.0 - 8.0 - 2.0 * TILE_GAP) / TILE_COLS as f32
}

fn tile_rect(i: usize, scroll: f32) -> (f32, f32, f32, f32) {
    let (c, r) = (i % TILE_COLS, i / TILE_COLS);
    (VIEW.0 + c as f32 * (tile_w() + TILE_GAP), VIEW.1 + r as f32 * (TILE_H + TILE_GAP) - scroll, tile_w(), TILE_H)
}

fn max_scroll(n: usize) -> f32 {
    let rows = (n + TILE_COLS - 1) / TILE_COLS;
    let content = if rows == 0 { 0.0 } else { rows as f32 * (TILE_H + TILE_GAP) - TILE_GAP };
    (content - VIEW.3).max(0.0)
}

fn in_rect(r: (f32, f32, f32, f32), x: f32, y: f32) -> bool {
    x >= r.0 && x < r.0 + r.2 && y >= r.1 && y < r.1 + r.3
}

fn cal_prev_rect() -> (f32, f32, f32, f32) {
    (CAL_X + 12.0, CAL_Y + 10.0, 26.0, 26.0)
}

fn cal_next_rect() -> (f32, f32, f32, f32) {
    (CAL_X + CAL_W - 12.0 - 26.0, CAL_Y + 10.0, 26.0, 26.0)
}

struct MediaLayout {
    card: (f32, f32, f32, f32),
    art_x: f32,
    art_y: f32,
    art: f32,
    tx: f32,
    tw: f32,
    tw_text: f32, // width available to the title / artist (the Lyrics button takes some)
    title_px: f32,
    artist_px: f32,
    source_px: f32,
    time_px: f32,
    y_title: f32,
    y_artist: f32,
    y_source: f32,
    btn_y: f32,
    btn: f32,
    y_prog: f32,
}

fn media_layout(big: bool) -> MediaLayout {
    let mut l = media_layout_base(big);
    if big && ly_on() {
        // lyrics mode: title and artist move up, the lyrics take the middle, the controls sit at the bottom
        let c = l.card;
        l.y_title = c.1 + 34.0;
        l.title_px = 22.0;
        l.y_artist = c.1 + 60.0;
        l.artist_px = 15.0;
        l.y_source = -200.0;
        l.tw_text = 262.0;
        l.y_prog = c.1 + c.3 - 26.0;
        l.btn_y = l.y_prog - 17.0 - l.btn;
    }
    l
}

fn media_layout_base(big: bool) -> MediaLayout {
    if !big {
        let card = (261.0, 67.0, 482.0, 156.0);
        let top = card.1 + 12.0;
        let btn_y = top + 22.0 + 3.0 + 18.0 + 3.0 + 14.0 + 14.0;
        MediaLayout {
            card,
            art_x: card.0 + 12.0,
            art_y: card.1 + 12.0,
            art: 132.0,
            tx: card.0 + 12.0 + 132.0 + 18.0,
            tw: 308.0,
            tw_text: 232.0,
            title_px: 17.0,
            artist_px: 14.0,
            source_px: 11.0,
            time_px: 12.0,
            y_title: top + 11.0,
            y_artist: top + 22.0 + 3.0 + 9.0,
            y_source: top + 22.0 + 3.0 + 18.0 + 3.0 + 7.0,
            btn_y,
            btn: 38.0,
            y_prog: btn_y + 38.0 + 6.0 + 7.0,
        }
    } else {
        let card = (17.0, 67.0, 726.0, 396.0);
        let top = card.1 + (396.0 - 181.0) / 2.0;
        let btn_y = top + 30.0 + 8.0 + 22.0 + 8.0 + 17.0 + 26.0;
        MediaLayout {
            card,
            art_x: card.0 + 24.0,
            art_y: card.1 + (396.0 - 300.0) / 2.0,
            art: 300.0,
            tx: card.0 + 24.0 + 300.0 + 30.0,
            tw: 348.0,
            tw_text: 348.0,
            title_px: 24.0,
            artist_px: 16.0,
            source_px: 13.0,
            time_px: 14.0,
            y_title: top + 15.0,
            y_artist: top + 30.0 + 8.0 + 11.0,
            y_source: top + 30.0 + 8.0 + 22.0 + 8.0 + 8.5,
            btn_y,
            btn: 46.0,
            y_prog: btn_y + 46.0 + 10.0 + 7.0,
        }
    }
}

/// x of the 3 transport buttons (prev, play, next) for a media layout
fn media_btn_rects(l: &MediaLayout) -> [(f32, f32, f32, f32); 3] {
    let b = l.btn;
    [(l.tx, l.btn_y, b, b), (l.tx + b + 8.0, l.btn_y, b, b), (l.tx + 2.0 * (b + 8.0), l.btn_y, b, b)]
}

struct DashModel {
    tab: usize,
    now: Now,
    cal_y: i32,
    cal_m: u32,
    accent: Rgba,
    user: String,
    host: String,
    uptime: String,
    ram: (f32, f32, f32),
    cpu: f32,
    threads: usize,
    media: MediaState,
    display: [f32; NUM_BARS],
    weather: Option<Weather>,
    weather_failed: bool,
    wins: Vec<WinInfo>,
    win_hover: Option<usize>,
    scroll: f32,
    btn_hover: i32, // 0 none, 1 prev, 2 play, 3 next (media buttons of the visible tab)
    seek_frac: Option<f32>, // Some(..) while dragging the progress bar
    prog_hover: bool,
    intro: f32, // seconds since the dashboard (or tab) opened; 99 when finished
    outro: f32, // seconds since closing started; negative when not closing
    peaks: [f32; NUM_BARS],
    paint: VisPaint,
    ring: RingCfg,
    settings: Settings,
    win_accent: Rgba,
    bt: BtState,
    bt_menu: Option<usize>,
    bt_scroll: usize,
    bt_confirm: bool,
    bg: [Rgba; 2],
}

/// Clickable area of the media progress bar (logical px), taller than the bar itself.
fn dash_prog_rect(big: bool) -> (f32, f32, f32, f32) {
    let l = media_layout(big);
    (l.tx, l.y_prog - 9.0, l.tw, 18.0)
}

/// Per-widget entrance / exit animation: (slide offset in logical px, opacity), or None while hidden.
fn widget_anim(intro: f32, outro: f32, idx: usize) -> Option<(f32, f32)> {
    let closing = outro >= 0.0;
    if !closing && idx == 0 && BT_PARTIAL.load(Ordering::Relaxed) {
        return Some((0.0, 1.0));
    }
    let p = if closing {
        let delay = 5usize.saturating_sub(idx) as f32 * 0.03; // the last widget leaves first
        1.0 - ((outro - delay) / 0.17).clamp(0.0, 1.0)
    } else {
        let delay = 0.10 + idx as f32 * 0.075;
        ((intro - delay) / 0.45).clamp(0.0, 1.0)
    };
    if p <= 0.0 {
        return None;
    }
    let e = if closing { ease_out(p) } else { ease_out_back(p) };
    Some(((1.0 - e) * 22.0, ease_out(p)))
}

struct DashAssets<'a> {
    avatar: Option<&'a Pixmap>,
    art_small: Option<&'a Pixmap>,
    art_big: Option<&'a Pixmap>,
    icons: &'a HashMap<String, (Pixmap, Pixmap)>,
}

fn card(cv: &mut Canvas, x: f32, y: f32, w: f32, h: f32) {
    cv.rrect(x, y, w, h, 16.0, D_CARD);
}

fn gauge(cv: &mut Canvas, f: &mut Fonts, x: f32, y: f32, w: f32, h: f32, frac: f32, center: &str, label: &str, sub: &str, acc: Rgba) {
    card(cv, x, y, w, h);
    let cx = x + w / 2.0;
    let cy = y + 12.0 + 31.0;
    cv.circle_stroke(cx, cy, 28.0, 6.0, [255, 255, 255, 30]);
    if frac > 0.0 {
        cv.arc(cx, cy, 28.0, -90.0, frac.min(1.0) * 359.0, 6.0, acc);
    }
    f.draw(cv, FontId::MonoB, 13.0, cx, cy, center, P_FG, Al::C);
    f.draw(cv, FontId::MonoB, 11.0, cx, y + 12.0 + 62.0 + 11.0, label, acc, Al::C);
    f.draw(cv, FontId::Mono, 10.0, cx, y + 12.0 + 62.0 + 26.0, sub, D_DIM, Al::C);
}

fn draw_profile(cv: &mut Canvas, f: &mut Fonts, m: &DashModel, a: &DashAssets) {
    let acc = m.accent;
    card(cv, 17.0, 67.0, 232.0, 396.0);
    let cx = 17.0 + 116.0;
    let ry = 67.0 + 16.0 + 75.0;
    cv.circle_stroke(cx, ry, 72.0, 1.0, [255, 255, 255, 22]);
    for i in 0..60u32 {
        let ang = -std::f32::consts::FRAC_PI_2 + i as f32 * (std::f32::consts::TAU / 60.0);
        let col = if i <= m.now.s { with_alpha(acc, (60.0 + 180.0 * i as f32 / 60.0) as u8) } else { [255, 255, 255, 26] };
        cv.circle(cx + ang.cos() * 63.0, ry + ang.sin() * 63.0, 1.7, col);
    }
    cv.circle(cx, ry, 40.0, [23, 34, 54, 255]);
    match a.avatar {
        Some(p) => cv.blit(p, cx - 40.0, ry - 40.0),
        None => f.draw(cv, FontId::Icons, 30.0, cx, ry, "\u{E77B}", [111, 127, 156, 255], Al::C),
    }
    cv.circle_stroke(cx, ry, 40.0, 2.0, acc);

    f.draw(cv, FontId::Mono, 13.0, cx, 247.0, greeting(m.now.h), acc, Al::C);
    let name: String = m.user.to_uppercase().chars().take(14).collect();
    f.draw(cv, FontId::MonoB, 19.0, cx, 272.0, &name, P_FG, Al::C);
    let mut up_y = 298.0;
    if SHOW_HOSTNAME {
        let hw = f.width(cv.s, FontId::Mono, 13.0, &m.host);
        let start = cx - (18.0 + hw) / 2.0;
        f.draw(cv, FontId::Icons, 13.0, start, 296.0, "\u{E7F4}", P_FG, Al::L);
        f.draw(cv, FontId::Mono, 13.0, start + 20.0, 296.0, &m.host, P_FG, Al::L);
        up_y = 317.0;
    }
    f.draw(cv, FontId::Mono, 12.0, cx, up_y, &m.uptime, P_FG, Al::C);
    draw_bt_chip(cv, f, &m.bt, acc);

    // clock "03 : 15 PM"
    let hh = (m.now.h + 11) % 12 + 1;
    let t1 = format!("{:02}", hh);
    let t2 = format!("{:02}", m.now.mi);
    let ampm = if m.now.h < 12 { " AM" } else { " PM" };
    let colon = if m.now.s % 2 == 0 { acc } else { [59, 74, 99, 255] };
    let w1 = f.width(cv.s, FontId::MonoB, 44.0, &t1);
    let wc = f.width(cv.s, FontId::Mono, 38.0, ":");
    let w2 = f.width(cv.s, FontId::MonoB, 44.0, &t2);
    let wa = f.width(cv.s, FontId::Mono, 14.0, ampm);
    let mut x = cx - (w1 + wc + w2 + wa) / 2.0;
    let yc = 403.0;
    f.draw(cv, FontId::MonoB, 44.0, x, yc, &t1, P_FG, Al::L);
    x += w1;
    f.draw(cv, FontId::Mono, 38.0, x, yc - 2.0, ":", colon, Al::L);
    x += wc;
    f.draw(cv, FontId::MonoB, 44.0, x, yc, &t2, P_FG, Al::L);
    x += w2;
    f.draw(cv, FontId::Mono, 14.0, x, yc + 10.0, ampm, D_DIM, Al::L);
    let wd = WEEKDAYS[(dow_mon0(m.now.y, m.now.mo, m.now.d) % 7) as usize];
    let date = format!("{}, {} {}", wd, m.now.d, MONTHS[(m.now.mo - 1) as usize]);
    f.draw(cv, FontId::Mono, 13.0, cx, 440.0, &date, D_DIM, Al::C);
}

fn draw_calendar(cv: &mut Canvas, f: &mut Fonts, m: &DashModel) {
    let (x, y, w, h) = (CAL_X, CAL_Y, CAL_W, CAL_H);
    card(cv, x, y, w, h);
    for (r, g) in [(cal_prev_rect(), "\u{E76B}"), (cal_next_rect(), "\u{E76C}")] {
        cv.rrect(r.0, r.1, r.2, r.3, 10.0, [255, 255, 255, 15]);
        f.draw(cv, FontId::Icons, 11.0, r.0 + 13.0, r.1 + 13.0, g, P_FG, Al::C);
    }
    let title = format!("{} {}", MONTHS[(m.cal_m - 1) as usize], m.cal_y);
    f.draw(cv, FontId::MonoB, 13.0, x + w / 2.0, y + 23.0, &title, P_FG, Al::C);

    let gx = x + 12.0;
    let gy = y + 10.0 + 26.0 + 4.0;
    let gw = w - 24.0;
    let gh = h - (10.0 + 26.0 + 4.0) - 8.0;
    let hdr = 20.0;
    let rh = (gh - hdr) / 6.0;
    let cwid = gw / 7.0;
    for (i, ch) in ["M", "T", "W", "T", "F", "S", "S"].iter().enumerate() {
        let col = if i >= 5 { m.accent } else { D_DIM };
        f.draw(cv, FontId::MonoB, 11.0, gx + cwid * i as f32 + cwid / 2.0, gy + hdr / 2.0, ch, col, Al::C);
    }
    let first = dow_mon0(m.cal_y, m.cal_m, 1) as i32;
    let dim = days_in_month(m.cal_y, m.cal_m) as i32;
    let (py, pm) = if m.cal_m == 1 { (m.cal_y - 1, 12) } else { (m.cal_y, m.cal_m - 1) };
    let pdim = days_in_month(py, pm) as i32;
    for n in 0..42i32 {
        let dn = n - first + 1;
        let (day, inmonth) = if dn < 1 {
            (pdim + dn, false)
        } else if dn > dim {
            (dn - dim, false)
        } else {
            (dn, true)
        };
        let (r, c) = ((n / 7) as f32, (n % 7) as f32);
        let cx = gx + cwid * c + cwid / 2.0;
        let cy = gy + hdr + rh * r + rh / 2.0;
        let today = inmonth && m.now.y == m.cal_y && m.now.mo == m.cal_m && m.now.d as i32 == day;
        let col = if today {
            D_BG
        } else if inmonth {
            P_FG
        } else {
            [91, 106, 132, 255]
        };
        if today {
            cv.circle(cx, cy, (rh / 2.0 - 1.0).min(12.0), m.accent);
        }
        f.draw(cv, FontId::Mono, 12.0, cx, cy, &day.to_string(), col, Al::C);
    }
}

fn draw_weather(cv: &mut Canvas, f: &mut Fonts, m: &DashModel) {
    let (x, y, w, h) = (523.0, 235.0, 220.0, 108.0);
    card(cv, x, y, w, h);
    let unit = if WEATHER_FAHRENHEIT { "F" } else { "C" };
    match &m.weather {
        Some(wd) => {
            let (kind, text) = wmo_info(wd.code);
            draw_weather_icon(cv, kind, wd.is_day, x + 16.0 + 24.0, y + 10.0 + 26.0, 46.0);
            f.draw(cv, FontId::MonoB, 28.0, x + 75.0, y + 27.0, &format!("{:.0}\u{00B0}{}", wd.temp, unit), P_FG, Al::L);
            f.draw(cv, FontId::Mono, 13.0, x + 75.0, y + 52.0, text, m.accent, Al::L);
            f.draw(cv, FontId::Mono, 12.0, x + 16.0, y + h - 18.0, &format!("L {:.0}\u{00B0}", wd.lo), D_DIM, Al::L);
            f.draw(cv, FontId::Mono, 12.0, x + w / 2.0, y + h - 18.0, &format!("Feels {:.0}\u{00B0}", wd.feels), D_DIM, Al::C);
            f.draw(cv, FontId::Mono, 12.0, x + w - 16.0, y + h - 18.0, &format!("H {:.0}\u{00B0}", wd.hi), D_DIM, Al::R);
        }
        None => {
            let msg = if m.weather_failed { "Weather unavailable" } else { "Loading weather\u{2026}" };
            f.draw(cv, FontId::Mono, 13.0, x + w / 2.0, y + h / 2.0, msg, m.accent, Al::C);
        }
    }
}

/// Media card without the ring (card, text, buttons, time, progress).
fn draw_media_static(cv: &mut Canvas, f: &mut Fonts, m: &DashModel, big: bool) {
    let l = media_layout(big);
    cv.rrect(l.card.0, l.card.1, l.card.2, l.card.3, if big { 18.0 } else { 16.0 }, D_CARD);
    if m.settings.v[S_ADAPT] == 1 {
        draw_adaptive_bg(cv, l.card, if big { 18.0 } else { 16.0 }, (l.art_x + l.art / 2.0, l.art_y + l.art / 2.0), &m.bg);
    }
    let st = &m.media;
    let title = if st.title.is_empty() { "No media playing".to_string() } else { st.title.clone() };
    let title = f.elide(cv.s, FontId::MonoB, l.title_px, &title, l.tw_text);
    f.draw(cv, FontId::MonoB, l.title_px, l.tx, l.y_title, &title, P_FG, Al::L);
    if !st.artist.is_empty() {
        let artist = f.elide(cv.s, FontId::Mono, l.artist_px, &st.artist, l.tw_text);
        f.draw(cv, FontId::Mono, l.artist_px, l.tx, l.y_artist, &artist, D_DIM, Al::L);
    }
    let src = pretty_source(&st.source);
    if !src.is_empty() && l.y_source > 0.0 {
        f.draw(cv, FontId::Mono, l.source_px, l.tx, l.y_source, &src, D_MUTED, Al::L);
    }
    // Lyrics button
    let pr = ly_btn_rect(big);
    let lon = big && ly_on();
    cv.rrect(pr.0, pr.1, pr.2, pr.3, pr.3 / 2.0, if lon { with_alpha(m.accent, 70) } else { [255, 255, 255, 18] });
    f.draw(cv, FontId::Mono, 12.0, pr.0 + pr.2 / 2.0, pr.1 + pr.3 / 2.0, "Lyrics", if lon { m.accent } else { P_FG }, Al::C);
    // buttons
    let rects = media_btn_rects(&l);
    let rad = if big { 14.0 } else { 10.0 };
    let glyphs = ["\u{E892}", if st.playing { "\u{E769}" } else { "\u{E768}" }, "\u{E893}"];
    for i in 0..3 {
        let r = rects[i];
        let hov = m.btn_hover == i as i32 + 1;
        if i == 1 {
            let c = if hov { mix(m.accent, P_WHITE, 0.15) } else { m.accent };
            cv.rrect(r.0, r.1, r.2, r.3, rad, c);
            f.draw(cv, FontId::Icons, if big { 22.0 } else { 17.0 }, r.0 + r.2 / 2.0, r.1 + r.3 / 2.0, glyphs[i], D_BG, Al::C);
        } else {
            cv.rrect(r.0, r.1, r.2, r.3, rad, [255, 255, 255, if hov { 36 } else { 15 }]);
            f.draw(cv, FontId::Icons, if big { 20.0 } else { 16.0 }, r.0 + r.2 / 2.0, r.1 + r.3 / 2.0, glyphs[i], P_FG, Al::C);
        }
    }
    // time + progress
    let mut pos = st.position;
    if st.playing && st.duration > 0.0 {
        pos += st.pos_at.elapsed().as_secs_f64() * st.rate;
    }
    if st.duration > 0.0 {
        pos = pos.min(st.duration);
    }
    let mut frac = if st.duration > 0.0 { (pos / st.duration) as f32 } else { 0.0 };
    if let Some(sf) = m.seek_frac {
        frac = sf; // dragging: show the position we will jump to
        pos = sf as f64 * st.duration;
    }
    let ttxt = if st.duration > 0.0 { format!("{} / {}", fmt_time(pos), fmt_time(st.duration)) } else { "--:-- / --:--".to_string() };
    f.draw(cv, FontId::Mono, l.time_px, l.tx + l.tw, l.btn_y + l.btn / 2.0, &ttxt, D_DIM, Al::R);
    cv.rrect(l.tx, l.y_prog - 2.0, l.tw, 4.0, 2.0, P_TRACK);
    if frac > 0.0 {
        cv.rrect(l.tx, l.y_prog - 2.0, (l.tw * frac).max(4.0), 4.0, 2.0, m.accent);
    }
    if m.seek_frac.is_some() || m.prog_hover {
        cv.circle(l.tx + l.tw * frac, l.y_prog, if big { 7.0 } else { 6.0 }, P_WHITE);
    }
}

/// (x, y, size) of the visualizer ring for a tab, if that tab shows one.
fn ring_rect(tab: usize) -> Option<(f32, f32, f32)> {
    match tab {
        0 if bt_open() => None,
        0 => {
            let l = media_layout(false);
            Some((l.art_x, l.art_y, l.art))
        }
        1 => {
            let l = media_layout(true);
            Some((l.art_x, l.art_y, l.art))
        }
        3 => None, // the settings tab has no live ring preview (room is used by the controls)
        _ => None,
    }
}

fn ring_art_diameter(size: f32) -> f32 {
    size * 0.58
}

// <<PORTABLE-BEGIN ring>>
/// Linear interpolation over the spectrum at position `t` (0..NUM_BARS-1).
fn sample_bars(v: &[f32; NUM_BARS], t: f32) -> f32 {
    let i0 = (t.floor() as usize).min(NUM_BARS - 1);
    let i1 = (i0 + 1).min(NUM_BARS - 1);
    let fr = t - i0 as f32;
    v[i0] * (1.0 - fr) + v[i1] * fr
}

#[allow(clippy::too_many_arguments)]
fn draw_ring(cv: &mut Canvas, f: &mut Fonts, x: f32, y: f32, size: f32, levels: &[f32; NUM_BARS], peaks: &[f32; NUM_BARS], art: Option<&Pixmap>, p: &VisPaint, rc: &RingCfg) {
    let r_big = size / 2.0;
    let (cx, cy) = (x + r_big, y + r_big);
    let art_r = r_big * 0.58;
    let r_in = art_r + r_big * 0.10;
    let n = rc.n.max(8) & !1;
    let half = n / 2;
    let pitch = std::f32::consts::TAU * r_in / n as f32;
    let bw = (pitch * 0.58).max(1.6);
    // leave room at the tip for the glow and the peak dots, so nothing is drawn outside the ring square
    let max_len = ((r_big - r_in - 2.5 - bw * 1.5) * rc.len).max(2.0);
    let mean = (levels.iter().sum::<f32>() / NUM_BARS as f32).clamp(0.0, 1.0);

    // soft ring that swells with the overall level
    let rp = art_r + (r_in - art_r) * (0.3 + 0.45 * mean);
    cv.circle_stroke(cx, cy, rp, 1.0 + 1.6 * mean, with_alpha(p.at(0.5), (28.0 + 150.0 * mean) as u8));

    let dot_pitch = (bw * 1.6).max(3.0);
    for i in 0..n {
        // mirrored left/right, colour runs from the top of the ring to the bottom
        let idx = if i < half { i } else { n - 1 - i };
        let ct = idx as f32 / (half - 1) as f32;
        let t = ct * (NUM_BARS - 1) as f32;
        let lv = sample_bars(levels, t).clamp(0.0, 1.0).powf(0.7);
        let pk = sample_bars(peaks, t).clamp(0.0, 1.0).powf(0.7);
        let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::TAU / n as f32;
        let (sin, cos) = a.sin_cos();
        if rc.style == 1 {
            // stacks of dots: lit up to the level, faint ghosts above
            let segs = ((max_len / dot_pitch).floor() as usize + 1).max(2);
            let lit = (lv * segs as f32).ceil() as usize;
            let pk_i = (pk * segs as f32).ceil() as usize;
            for g in 0..segs {
                let r = r_in + 1.5 + g as f32 * dot_pitch;
                let col = if g < lit {
                    with_alpha(p.at(ct * 0.5 + g as f32 / segs as f32 * 0.5), 235)
                } else if rc.peaks && g + 1 == pk_i && pk_i > lit {
                    [255, 255, 255, 220]
                } else {
                    [255, 255, 255, 14]
                };
                let (dx, dy) = (cx + cos * r, cy + sin * r);
                cv.capsule(dx, dy, dx, dy, bw * 0.9, col);
            }
        } else {
            let r1 = r_in + 1.5 + lv * max_len;
            let col = with_alpha(p.at(ct), (110.0 + 145.0 * lv) as u8);
            if rc.glow && lv > 0.04 {
                cv.capsule(cx + cos * r_in, cy + sin * r_in, cx + cos * r1, cy + sin * r1, bw * 2.2, with_alpha(col, (lv * 52.0) as u8));
            }
            cv.capsule(cx + cos * r_in, cy + sin * r_in, cx + cos * r1, cy + sin * r1, bw, col);
            if rc.peaks && pk > lv + 0.03 {
                let rp = r_in + 1.5 + pk * max_len + bw * 0.9;
                let (dx, dy) = (cx + cos * rp, cy + sin * rp);
                cv.capsule(dx, dy, dx, dy, bw * 0.8, with_alpha(mix(col, P_WHITE, 0.55), 230));
            }
        }
    }
    match art {
        Some(pm) => cv.blit(pm, cx - art_r, cy - art_r),
        None => {
            cv.circle(cx, cy, art_r, [27, 39, 64, 255]);
            f.draw(cv, FontId::Icons, art_r * 0.8, cx, cy, "\u{E8D6}", [75, 90, 117, 255], Al::C);
        }
    }
    cv.circle_stroke(cx, cy, art_r, 1.5, [255, 255, 255, 45]);
}

/// Album art for the ring on a tab (the settings preview has none and shows a placeholder).
fn ring_art<'a>(tab: usize, small: Option<&'a Pixmap>, big: Option<&'a Pixmap>) -> Option<&'a Pixmap> {
    match tab {
        0 => small,
        1 => big,
        _ => None,
    }
}
// <<PORTABLE-END>>

fn draw_workspaces(cv: &mut Canvas, f: &mut Fonts, m: &DashModel, a: &DashAssets) {
    f.draw(cv, FontId::Mono, 12.0, 17.0, 75.0, "Open windows - hold the cursor on one to preview it, click to switch", D_DIM, Al::L);
    cv.set_clip(VIEW.0, VIEW.1, VIEW.2, VIEW.3);
    if m.wins.is_empty() {
        f.draw(cv, FontId::Mono, 13.0, PANEL_W / 2.0, 200.0, "No open windows", D_DIM, Al::C);
    }
    for (i, w) in m.wins.iter().enumerate() {
        let r = tile_rect(i, m.scroll);
        if r.1 + r.3 < VIEW.1 || r.1 > VIEW.1 + VIEW.3 {
            continue;
        }
        let hov = m.win_hover == Some(i);
        cv.rrect(r.0, r.1, r.2, r.3, 12.0, if hov { TILE_HOVER } else { D_CARD });
        if hov {
            cv.rrect(r.0, r.1 + 14.0, 3.0, r.3 - 28.0, 1.5, m.accent);
        }
        let ix = r.0 + 14.0;
        let iy = r.1 + (r.3 - 32.0) / 2.0;
        match a.icons.get(&w.exe) {
            Some((n, hv)) => cv.blit(if hov { hv } else { n }, ix, iy),
            None => cv.rrect_stroke(ix + 2.0, iy + 4.0, 28.0, 24.0, 4.0, 1.5, D_MUTED),
        }
        let tx = ix + 32.0 + 12.0;
        let tw = r.0 + r.2 - tx - 12.0;
        let title = f.elide(cv.s, FontId::MonoB, 13.0, &w.title, tw);
        f.draw(cv, FontId::MonoB, 13.0, tx, r.1 + 20.0, &title, P_FG, Al::L);
        let name = std::path::Path::new(&w.exe).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        f.draw(cv, FontId::Mono, 11.0, tx, r.1 + 41.0, &name, D_MUTED, Al::L);
    }
    let ms = max_scroll(m.wins.len());
    if ms > 0.0 {
        let track = VIEW.3;
        let th = (track * track / (track + ms)).max(24.0);
        let ty = VIEW.1 + (track - th) * (m.scroll / ms);
        cv.rrect(VIEW.0 + VIEW.2 - 5.0, ty, 4.0, th, 2.0, [255, 255, 255, 46]);
    }
    cv.clear_clip();
}

/// Widgets shown on a tab: (animation index, logical bounding box).
fn widget_slots(tab: usize) -> &'static [(usize, (f32, f32, f32, f32))] {
    match tab {
        0 if bt_open() => &[(0, (17.0, 67.0, 232.0, 396.0)), (1, (261.0, 67.0, 482.0, 396.0))],
        0 => &[
            (0, (17.0, 67.0, 232.0, 396.0)),
            (1, (261.0, 67.0, 482.0, 156.0)),
            (2, (CAL_X, CAL_Y, CAL_W, CAL_H)),
            (3, (523.0, 235.0, 220.0, 108.0)),
            (4, (523.0, 353.0, 105.0, 110.0)),
            (5, (638.0, 353.0, 105.0, 110.0)),
        ],
        _ => &[(1, (17.0, 67.0, 726.0, 396.0))],
    }
}

fn draw_widget(cv: &mut Canvas, f: &mut Fonts, m: &DashModel, a: &DashAssets, idx: usize) {
    let acc = m.accent;
    match (m.tab, idx) {
        (0, 0) => draw_profile(cv, f, m, a),
        (0, 1) if bt_open() => draw_bt_panel(cv, f, &m.bt, m.bt_menu, m.bt_scroll, m.bt_confirm, acc),
        (0, 1) => draw_media_static(cv, f, m, false),
        (0, 2) => draw_calendar(cv, f, m),
        (0, 3) => draw_weather(cv, f, m),
        (0, 4) => gauge(cv, f, 523.0, 353.0, 105.0, 110.0, m.ram.0 / 100.0, &format!("{:.0}%", m.ram.0), "RAM", &format!("{:.1} / {:.1} GB", m.ram.1, m.ram.2), acc),
        (0, 5) => gauge(cv, f, 638.0, 353.0, 105.0, 110.0, m.cpu / 100.0, &format!("{:.0}%", m.cpu), "CPU", &format!("{} threads", m.threads), acc),
        (3, _) => draw_settings(cv, f, &m.settings, m.accent, m.win_accent),
        (1, _) => draw_media_static(cv, f, m, true),
        _ => draw_workspaces(cv, f, m, a),
    }
}

/// Background, border and tab strip (never animated).
fn draw_panel_base(cv: &mut Canvas, f: &mut Fonts, m: &DashModel) {
    let acc = m.accent;
    cv.clear_clip();
    cv.clear();
    cv.rrect(0.5, 0.5, PANEL_W - 1.0, PANEL_H - 1.0, 20.0, D_BG);
    cv.rrect_stroke(0.5, 0.5, PANEL_W - 1.0, PANEL_H - 1.0, 20.0, 1.0, D_BORDER);

    let cw = (PANEL_W - 2.0) / 4.0;
    let tabs = [("\u{E80F}", "Dashboard"), ("\u{E8D6}", "Media"), ("\u{E7C4}", "Workspaces"), ("\u{E713}", "Settings")];
    cv.line(17.0, TABS_BOTTOM, PANEL_W - 17.0, TABS_BOTTOM, 1.0, [255, 255, 255, 22]);
    for (i, (g, t)) in tabs.iter().enumerate() {
        let cx = 1.0 + cw * i as f32 + cw / 2.0;
        let on = i == m.tab;
        let col = if on { acc } else { D_DIM };
        f.draw(cv, FontId::Icons, 18.0, cx, 19.0, g, col, Al::C);
        f.draw(cv, FontId::Mono, 13.0, cx, 40.0, t, col, Al::C);
        if on {
            cv.rrect(cx - 42.0, TABS_BOTTOM - 2.5, 84.0, 2.5, 1.2, acc);
        }
    }
}

fn draw_panel_handle(cv: &mut Canvas, accent: Rgba) {
    cv.rrect((PANEL_W - 64.0) / 2.0, PANEL_H - 1.0 - 22.0 + 9.0, 64.0, 4.0, 2.0, with_alpha(accent, 210));
}

/// Everything except the visualizer rings.
fn draw_panel(cv: &mut Canvas, f: &mut Fonts, m: &DashModel, a: &DashAssets) {
    draw_panel_base(cv, f, m);
    for &(idx, _) in widget_slots(m.tab) {
        if let Some((dy, al)) = widget_anim(m.intro, m.outro, idx) {
            cv.set_anim(dy, al);
            draw_widget(cv, f, m, a, idx);
        }
    }
    cv.reset_anim();
    draw_panel_handle(cv, m.accent);
}

/// Pre-rendered dashboard pieces. While widgets slide in or out they are only moved and faded,
/// so each frame costs a few pixel copies instead of a full redraw.
struct PanelLayers {
    base: Pixmap,
    items: Vec<(usize, i32, i32, Pixmap)>, // (animation index, physical x, physical y, pixels)
}

fn build_panel_layers(s: f32, w: i32, h: i32, f: &mut Fonts, m: &DashModel, a: &DashAssets) -> PanelLayers {
    let mut base = Canvas::new(w, h, s);
    draw_panel_base(&mut base, f, m);
    let pad = 3.0;
    let items = widget_slots(m.tab)
        .iter()
        .map(|&(idx, (x, y, bw, bh))| {
            let (px, py) = (((x - pad) * s).floor() as i32, ((y - pad) * s).floor() as i32);
            let mut cv = Canvas::new(((bw + 2.0 * pad) * s).ceil() as i32 + 1, ((bh + 2.0 * pad) * s).ceil() as i32 + 1, s);
            // shift the origin so the widget keeps using panel coordinates
            cv.ox = -(px as f32) / s;
            cv.oy = -(py as f32) / s;
            draw_widget(&mut cv, f, m, a, idx);
            (idx, px, py, cv.pm)
        })
        .collect();
    PanelLayers { base: base.pm, items }
}

/// The visualizer ring of the visible media card (drawn on top of a clean background).
#[allow(clippy::too_many_arguments)]
fn draw_dash_ring(cv: &mut Canvas, f: &mut Fonts, tab: usize, anim: Option<(f32, f32)>, levels: &[f32; NUM_BARS], peaks: &[f32; NUM_BARS], art: Option<&Pixmap>, paint: &VisPaint, rc: &RingCfg) {
    if let (Some((x, y, size)), Some((dy, al))) = (ring_rect(tab), anim) {
        cv.set_anim(dy, al);
        draw_ring(cv, f, x, y, size, levels, peaks, art, paint, rc);
        cv.reset_anim();
    }
}

/// Ring bar lengths in half physical pixels, used to skip frames that would look identical.
fn ring_steps(levels: &[f32; NUM_BARS], size_px: f32) -> [u16; NUM_BARS] {
    let mut out = [0u16; NUM_BARS];
    for (o, &v) in out.iter_mut().zip(levels.iter()) {
        *o = (v.clamp(0.0, 1.0).powf(0.7) * size_px * 0.3).round() as u16;
    }
    out
}

// ============================================================================
// APP STATE
// ============================================================================
#[derive(Clone, Copy, PartialEq)]
enum PState {
    Hidden,
    Opening,
    Open,
    Closing,
}

struct PillWin {
    hwnd: HWND,
    surf: Surface,
    cv: Canvas,
    visible: bool,
    w_cur: f32,
    anim_from: f32,
    anim_to: f32,
    anim_end: f32,
    anim_t0: Instant,
    animating: bool,
    pill_h: f32,
    anchored: bool,
    anchor_x: f32,
    base_y: f32,
    last_pos: Option<(i32, i32)>,
    display: [f32; NUM_BARS],
    bars_visible: bool,
    peeking: bool,
    peek_until: f64,
    text: String,
    shown_text: String,
    text_w: f32,
    paint_text: String,
    paint_vis: bool,
    media_text: String, // "title - artist", rebuilt only when the media state is re-read
    base: Pixmap,       // cached pill without bars
    base_key: Option<PillKey>,
    bar_steps: [u16; NUM_BARS],
    shown_geom: Option<(i32, i32, i32, i32)>, // last presented x, y, w, h
    last_active: f64,
    vu: f32,
    live: bool,
    prev_live: bool,
    st: MediaState,
    st_t: f64,
    popup_t: f64,
    tick_ms: u32,
    fast_ms: u32,
    rise: f32,
    fall: f32,
    step_at: Instant,  // last bar smoothing step
    stall_logged: f64, // rate limit for the stall log
    peaks: [f32; NUM_BARS],
    peak_steps: [u16; NUM_BARS],
    hue_q: u16,
}

#[derive(Clone, PartialEq)]
struct PopupSig {
    title: String,
    artist: String,
    playing: bool,
    pos: String,
    dur: String,
    frac: i32,
    lit: i32,
    thumb: usize,
    hover: i32,
    knob: bool,
}

struct PopupWin {
    hwnd: HWND,
    surf: Surface,
    cv: Canvas,
    visible: bool,
    closed_at: f64,
    hover: i32,
    tracking: bool,
    sig: Option<PopupSig>,
    thumb_key: usize,
    thumb_pm: Option<Pixmap>,
    pos: (i32, i32),
    w: i32,
    h: i32,
    seek_drag: bool,
    seek_frac: f32,
    prog_hover: bool,
}

struct QuitWin {
    hwnd: HWND,
    surf: Surface,
    cv: Canvas,
    visible: bool,
    closed_at: f64,
    hover: bool,
    tracking: bool,
    pos: (i32, i32),
    w: i32,
    h: i32,
}

struct DockWin {
    hwnd: HWND,
    surf: Surface,
    cv: Canvas,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    visible: bool,
    tracking: bool,
    dwell: Option<Instant>,
    progress: f32,
    logged_move: bool,
}

struct Stats {
    t: Instant,
    ram: (f32, f32, f32),
    cpu: f32,
    uptime: String,
}

struct PanelWin {
    hwnd: HWND,
    surf: Surface,
    cv: Canvas,
    state: PState,
    t0: Instant,
    final_pos: (i32, i32),
    cur: (i32, i32, u8),
    visible: bool,
    tab: usize,
    cal_y: i32,
    cal_m: u32,
    last_sec: u32,
    closed_at: f64,
    drag_y0: Option<f32>,
    tracking: bool,
    fg_at_open: HWND,
    display: [f32; NUM_BARS],
    peaks: [f32; NUM_BARS],
    drag_ctl: Option<usize>, // settings slider being dragged
    live: bool,
    frame_ms: u32,
    rise: f32,
    fall: f32,
    snapshot: Option<Pixmap>,
    layers: Option<PanelLayers>,
    last_timeline: (f64, f64), // media (position, duration) at the last full redraw
    ring_sig: Option<([u16; NUM_BARS], [u16; NUM_BARS], u16)>,
    avatar_pm: Option<Pixmap>,
    avatar_loaded: bool,
    art_small: Option<Pixmap>,
    art_big: Option<Pixmap>,
    art_key: usize,
    bg_from: [Rgba; 2],
    bg_to: [Rgba; 2],
    bg_t0: Instant,
    bg_ready: bool,
    ly_scroll: f32,
    ly_t: Instant,
    ly_ver: u32,
    ly_sig: Option<(i32, u32, u8)>,
    ly_manual: f32,
    wins: Vec<WinInfo>,
    win_hover: Option<usize>,
    scroll: f32,
    btn_hover: i32,
    pending: Option<usize>,
    preview_idx: Option<usize>,
    media_sig: (String, String, bool, usize),
    weather_sig: (u32, bool),
    bt_menu: Option<usize>,
    bt_scroll: usize,
    bt_confirm: bool,
    bt_ver: u32,
    bt_poll_at: Option<Instant>,
    tick_n: u32,
    seek_drag: bool,
    seek_frac: f32,
    prog_hover: bool,
    opened_at: Instant,
    intro_done: bool,
    close_y0: i32,
    close_a0: f32,
    step_at: Instant, // last ring smoothing step
}

struct PreviewWin {
    hwnd: HWND,
    surf: Surface,
    cv: Canvas,
    visible: bool,
    thumb: isize,
    src: (i32, i32),
    w: i32,
    h: i32,
    box_l: (f32, f32, f32, f32), // logical (x, y, w, h) of the thumbnail box
}

struct App {
    s: f32,
    scr_w: i32,
    scr_h: i32,
    accent: Rgba,
    accent2: Rgba,
    dash_accent: Rgba,
    dash_accent2: Rgba,
    win_accent: Rgba,
    settings: Settings,
    fonts: Fonts,
    logo: Logo,
    media: MediaHandle,
    audio: AudioHandle,
    pill: PillWin,
    popup: PopupWin,
    quit: QuitWin,
    dock: DockWin,
    panel: PanelWin,
    preview: PreviewWin,
    cpu: CpuMeter,
    stats: Stats,
    weather: Arc<Mutex<WeatherShared>>,
    avatar: Arc<Mutex<AvatarShared>>,
    user: String,
    host: String,
    icons: HashMap<String, (Pixmap, Pixmap)>,
    mouse_hook: HHOOK,
    event_hook: HWINEVENTHOOK,
    closing: bool,
}

thread_local! {
    static APP: RefCell<Option<App>> = RefCell::new(None);
}

/// Rescale per-tick smoothing to the time that really passed, so late or uneven timer ticks
/// do not change how fast the bars move. `nominal` is the tick length rise/fall were made for.
fn timed_smoothing(rise: f32, fall: f32, since: &mut Instant, nominal: f32) -> (f32, f32, f32) {
    let now = Instant::now();
    let dt = now.duration_since(*since).as_secs_f32();
    let k = (dt / nominal).clamp(0.25, 4.0);
    *since = now;
    (1.0 - (1.0 - rise).powf(k), fall.powf(k), dt.min(0.25))
}

fn arc_key(t: &Option<Arc<Thumb>>) -> usize {
    t.as_ref().map(|a| a.id as usize).unwrap_or(0)
}

fn esc_down() -> bool {
    unsafe { (GetAsyncKeyState(VK_ESCAPE as i32) as u16 & 0x8000) != 0 }
}

impl App {
    fn start(&mut self) {
        MAIN_HWND.store(self.pill.hwnd as isize, Ordering::Relaxed);
        unsafe {
            SetTimer(self.pill.hwnd, ID_TICK, IDLE_TICK_MS, None);
            SetTimer(self.pill.hwnd, ID_TOP, 1500, None);
            self.event_hook = SetWinEventHook(EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND, null_mut(), Some(win_event), 0, 0, WINEVENT_OUTOFCONTEXT);
            if RegisterHotKey(self.pill.hwnd, HOTKEY_ID, MOD_CONTROL | MOD_ALT, 0x44) == 0 {
                log("could not register the Ctrl+Alt+D hotkey (already in use?)");
            }
        }
        if spawn_mouse_hook() {
            self.mouse_hook = 1usize as HHOOK; // marker: the hook lives on its own thread
            log("global mouse hook installed (own thread)");
        } else {
            log("mouse hook failed; falling back to window messages");
        }
        self.pill_relayout();
        self.pill_keep_on_top();
        log(&format!(
            "started: scale={:.2} screen={}x{} dock=({},{} {}x{}) dashboard={}",
            self.s, self.scr_w, self.scr_h, self.dock.x, self.dock.y, self.dock.w, self.dock.h, DASH_ENABLED
        ));
    }

    // ------------------------------------------------------------------------------------
    // taskbar pill
    // ------------------------------------------------------------------------------------
    fn pill_relayout(&mut self) {
        let s = self.s;
        let shown = self.fonts.elide(s, FontId::Semi, 12.0, &self.pill.text, MAX_TEXT_WIDTH);
        let text_w = if shown.is_empty() { 0.0 } else { self.fonts.width(s, FontId::Semi, 12.0, &shown) };
        self.pill.shown_text = shown.clone();
        self.pill.text_w = text_w;
        let bars_w = NUM_BARS as f32 * BAR_WIDTH + (NUM_BARS as f32 - 1.0) * BAR_GAP;
        let target_w;
        if self.pill.bars_visible || self.pill.peeking {
            self.pill.paint_text = shown.clone();
            self.pill.paint_vis = self.pill.bars_visible;
            let media_w = if !shown.is_empty() { PAD * 2.0 + text_w } else { 0.0 };
            let vis_w = if self.pill.bars_visible { PAD * 2.0 + bars_w } else { 0.0 };
            let gap = if media_w > 0.0 && vis_w > 0.0 { 6.0 } else { 0.0 };
            target_w = media_w + gap + vis_w;
        } else {
            target_w = 24.0;
        }
        if (target_w - self.pill.anim_end).abs() > 0.001 {
            self.pill.anim_from = self.pill.w_cur;
            self.pill.anim_to = target_w;
            self.pill.anim_end = target_w;
            self.pill.anim_t0 = Instant::now();
            self.pill.animating = true;
        }
    }

    fn pill_refresh_anchor(&mut self) {
        let (tray, notify) = tray_windows();
        let r = match get_rect(tray) {
            Some(r) => r,
            None => return,
        };
        let s = self.s;
        let tb_h = (r.bottom - r.top) as f32 / s;
        let h = ((tb_h - 2.0 * V_MARGIN) as i32).max(22) + EXTRA_HEIGHT;
        if h as f32 != self.pill.pill_h {
            self.pill.pill_h = h as f32;
            self.pill_relayout();
        }
        self.pill.base_y = r.bottom as f32 - (V_MARGIN - OFFSET_Y) * s;
        self.pill.anchor_x = if POSITION_RIGHT {
            let nl = get_rect(notify).map(|nr| nr.left).unwrap_or(r.right);
            nl as f32 - OFFSET_X * s
        } else {
            r.left as f32 + OFFSET_X * s
        };
        self.pill.anchored = true;
    }

    fn pill_size_phys(&self) -> (i32, i32) {
        (((self.pill.w_cur * self.s).round() as i32).max(1), ((self.pill.pill_h * self.s).round() as i32).max(1))
    }

    /// Where the pill belongs on screen: (x, y, w, h) in physical px.
    fn pill_geom(&self) -> (i32, i32, i32, i32) {
        let (wp, hp) = self.pill_size_phys();
        let y = (self.pill.base_y - hp as f32) as i32;
        let x = if POSITION_RIGHT { (self.pill.anchor_x - wp as f32) as i32 } else { self.pill.anchor_x as i32 };
        (x, y, wp, hp)
    }

    /// Present the pill; `dirty` limits the update to the part that changed.
    fn pill_present(&mut self, dirty: Option<(i32, i32, i32, i32)>) {
        if !self.pill.anchored {
            return;
        }
        let g = self.pill_geom();
        let (x, y, wp, hp) = g;
        self.pill.last_pos = Some((x, y));
        match dirty {
            Some(d) if self.pill.shown_geom == Some(g) => self.pill.surf.present_dirty(self.pill.hwnd, x, y, wp, hp, 255, d),
            _ => self.pill.surf.present(self.pill.hwnd, x, y, wp, hp, 255),
        }
        self.pill.shown_geom = Some(g);
        if self.pill.visible {
            set_hit_rect(T_PILL, x, y, x + wp, y + hp);
        }
    }

    fn pill_paint(&mut self) {
        let s = self.s;
        let (w, h) = (self.pill.w_cur, self.pill.pill_h);
        let expanded = self.pill.bars_visible || self.pill.peeking;
        let show_vis = self.pill.paint_vis && (expanded || w > 26.0);
        let bar_h = self.settings.v[S_PILL_H] as f32;
        let peaks_on = self.settings.v[S_PILL_PEAKS] == 1;
        let steps = if show_vis { pill_bar_steps(&self.pill.display, h, s, bar_h) } else { [0; NUM_BARS] };
        let psteps = if show_vis && peaks_on { pill_bar_steps(&self.pill.peaks, h, s, bar_h) } else { [0; NUM_BARS] };
        let hue_q = if show_vis && self.settings.v[S_RGB] == 1 { (self.vis_hue() * 256.0) as u16 } else { 0 };
        let same_base = self.pill.base_key.as_ref().map_or(false, |k| {
            k.w == w.to_bits() && k.h == h.to_bits() && k.expanded == expanded && k.show_vis == self.pill.paint_vis && k.text == self.pill.paint_text
        });
        if same_base && steps == self.pill.bar_steps && psteps == self.pill.peak_steps && hue_q == self.pill.hue_q {
            return; // nothing visible changed
        }
        if same_base {
            // only the bars moved: restore, redraw and upload just that small rectangle
            let (x0, y0, x1, y1) = pill_bar_area(w, h, s, bar_h);
            copy_region(&mut self.pill.cv.pm, &self.pill.base, x0, y0, x1, y1);
        } else {
            let view = PillView { w, h, expanded, text: &self.pill.paint_text, show_vis: self.pill.paint_vis };
            draw_pill_base(&mut self.pill.cv, &mut self.fonts, &view);
            self.pill.base.data_mut().copy_from_slice(self.pill.cv.pm.data());
            self.pill.base_key = Some(PillKey { w: w.to_bits(), h: h.to_bits(), expanded, show_vis: self.pill.paint_vis, text: self.pill.paint_text.clone() });
        }
        self.pill.bar_steps = steps;
        self.pill.peak_steps = psteps;
        self.pill.hue_q = hue_q;
        if show_vis {
            let paint = self.pill_vis_paint();
            draw_pill_bars(&mut self.pill.cv, w, h, &steps, &psteps, bar_h, self.settings.v[S_PILL_STYLE] == 1, peaks_on, &paint);
        }
        let dirty = if same_base {
            pill_bar_area(w, h, s, bar_h)
        } else {
            let (wp, hp) = self.pill_size_phys();
            (0, 0, wp, hp)
        };
        self.pill.surf.upload_rect(&self.pill.cv.pm, dirty.0, dirty.1, dirty.2, dirty.3);
        if self.pill.visible {
            self.pill_present(if same_base { Some(dirty) } else { None });
        }
    }

    /// 500 ms timer + foreground changes: fullscreen hide/show, taskbar geometry, z-order.
    fn pill_keep_on_top(&mut self) {
        if self.closing {
            return;
        }
        let fs = is_fullscreen_active();
        self.overlays_sync(fs);
        if fs {
            if self.pill.visible {
                self.close_media_popup();
                self.close_quit_popup();
                unsafe {
                    ShowWindow(self.pill.hwnd, SW_HIDE);
                }
                self.pill.visible = false;
                clear_hit_rect(T_PILL);
            }
            return;
        }
        if !self.pill_enabled() {
            self.hide_pill();
            return;
        }
        self.pill_refresh_anchor();
        if !self.pill.visible {
            if !self.pill.anchored {
                return;
            }
            self.pill.visible = true;
            self.pill.base_key = None; // force a full repaint + present
            self.pill.shown_geom = None;
            self.pill_paint();
            unsafe {
                ShowWindow(self.pill.hwnd, SW_SHOWNOACTIVATE);
            }
            raise_overlay(self.pill.hwnd);
        } else {
            self.pill_paint(); // no-op unless the taskbar height changed
            if self.pill.shown_geom != Some(self.pill_geom()) {
                self.pill_present(None); // the taskbar or tray moved
            }
            raise_overlay_soft(self.pill.hwnd);
        }
    }

    /// Tell the media thread whether anything on screen currently shows media info.
    fn media_demand_sync(&mut self) {
        let want = (self.pill_enabled() && (self.pill.bars_visible || self.pill.peeking || self.popup.visible)) || self.panel.visible;
        self.media.set_active(want);
    }

    fn pill_update(&mut self) {
        if self.closing {
            return;
        }
        if !self.pill_enabled() {
            // pill switched off: no timer, no painting
            if self.pill.tick_ms != 0 {
                self.pill.tick_ms = 0;
                unsafe {
                    KillTimer(self.pill.hwnd, ID_TICK);
                }
            }
            return;
        }
        let now = now_s();

        // width animation (OutCubic, 280 ms)
        let mut anim_repaint = false;
        if self.pill.animating {
            let t = (self.pill.anim_t0.elapsed().as_secs_f32() / 0.28).min(1.0);
            let w = self.pill.anim_from + (self.pill.anim_to - self.pill.anim_from) * ease_out(t);
            self.pill.w_cur = if t >= 1.0 { self.pill.anim_to } else { w };
            if t >= 1.0 {
                self.pill.animating = false;
            }
            anim_repaint = true;
        }

        let (target, vu_raw, fresh) = self.audio.read();
        self.pill.vu = if fresh { vu_raw } else { 0.0 };
        if self.pill.vu > 0.02 {
            self.pill.last_active = now;
        }

        // bar smoothing only while audio flows or bars are still falling
        if fresh || self.pill.live {
            let tgt = if fresh { target } else { [0.0; NUM_BARS] };
            let gap = self.pill.step_at.elapsed();
            if self.pill.live && self.pill.tick_ms == self.pill.fast_ms && gap > Duration::from_millis(100) && now - self.pill.stall_logged > 10.0 {
                self.pill.stall_logged = now;
                log(&format!("stall: {} ms between visualizer frames", gap.as_millis()));
            }
            let (rise, fall, dt) = timed_smoothing(self.pill.rise, self.pill.fall, &mut self.pill.step_at, 1.0 / vis_fps() as f32);
            let mut mx = 0.0f32;
            for i in 0..NUM_BARS {
                let d = self.pill.display[i];
                let nd = if tgt[i] > d { d + (tgt[i] - d) * rise } else { d * fall };
                self.pill.display[i] = nd;
                let pk = self.pill.peaks[i];
                self.pill.peaks[i] = if nd >= pk { nd } else { (pk - dt * 0.9).max(nd) };
                mx = mx.max(nd).max(self.pill.peaks[i]);
            }
            // a stream that only delivers silence must not keep the animation running
            self.pill.live = mx > 0.003 || (fresh && target.iter().any(|&v| v > 0.0));
            if !self.pill.live {
                self.pill.display = [0.0; NUM_BARS];
                self.pill.peaks = [0.0; NUM_BARS];
            }
        }

        let bars_vis = (now - self.pill.last_active) < self.settings.v[S_PILL_HIDE] as f64;

        if now - self.pill.st_t > 0.1 {
            self.pill.st = self.media.state();
            self.pill.st_t = now;
            let st = &self.pill.st;
            self.pill.media_text = if !st.title.is_empty() && !st.artist.is_empty() {
                format!("{} - {}", st.title, st.artist)
            } else if !st.title.is_empty() {
                st.title.clone()
            } else {
                st.artist.clone()
            };
        }

        if bars_vis {
            self.pill.peek_until = 0.0;
        }
        let popup_open = self.popup.visible;
        let peeking = !bars_vis && (now < self.pill.peek_until || popup_open);
        let new_text: &str = if bars_vis {
            &self.pill.media_text
        } else if peeking {
            if PEEK_SHOW_PAUSED_TITLE && self.pill.st.has_session && !self.pill.media_text.is_empty() {
                &self.pill.media_text
            } else {
                "No media playing"
            }
        } else {
            ""
        };

        let changed = bars_vis != self.pill.bars_visible || peeking != self.pill.peeking || new_text != self.pill.text;
        if changed {
            let new_text = new_text.to_string();
            self.pill.bars_visible = bars_vis;
            self.pill.peeking = peeking;
            self.pill.text = new_text;
            self.pill_relayout();
        }

        if popup_open && now - self.pill.popup_t >= 0.05 {
            self.pill.popup_t = now;
            self.popup_draw(false);
        }
        if (self.popup.visible || self.quit.visible) && esc_down() {
            self.close_media_popup();
            self.close_quit_popup();
        }

        self.media_demand_sync();

        // adaptive tick: full frame rate only while something is moving; no timer at all when the pill
        // is a collapsed circle and nothing plays (WM_APP_AUDIO, a click or a popup wakes it again)
        let idle = !self.pill.live
            && !self.pill.animating
            && !self.pill.bars_visible
            && !self.pill.peeking
            && !self.popup.visible
            && !self.quit.visible;
        if idle {
            if self.pill.tick_ms != 0 {
                self.pill.tick_ms = 0;
                unsafe {
                    KillTimer(self.pill.hwnd, ID_TICK);
                }
            }
        } else {
            let want = if self.pill.live || self.pill.animating {
                self.pill.fast_ms
            } else if self.popup.visible {
                POPUP_TICK_MS
            } else {
                IDLE_TICK_MS
            };
            if want != self.pill.tick_ms {
                self.pill.tick_ms = want;
                unsafe {
                    SetTimer(self.pill.hwnd, ID_TICK, want, None);
                }
            }
        }

        if changed || self.pill.live || self.pill.prev_live || anim_repaint {
            self.pill_paint();
        }
        self.pill.prev_live = self.pill.live;
    }

    fn pill_press(&mut self, left: bool) {
        let expanded = self.pill.bars_visible || self.pill.peeking;
        let now = now_s();
        if left {
            if !expanded {
                self.pill.peek_until = now + PEEK_SECONDS;
                self.pill_update();
            } else if self.popup.visible {
                self.close_media_popup();
            } else if now - self.popup.closed_at > 0.2 {
                self.open_media_popup();
            }
        } else if self.quit.visible {
            self.close_quit_popup();
        } else if now - self.quit.closed_at > 0.2 {
            self.close_media_popup();
            self.open_quit_popup();
        }
    }

    fn pill_msg(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_APP_MOUSE => {
                self.on_mouse(wp, lp);
                Some(0)
            }
            WM_LBUTTONDOWN => {
                self.pill_press(true);
                Some(0)
            }
            WM_RBUTTONDOWN => {
                self.pill_press(false);
                Some(0)
            }
            WM_TIMER => {
                if wp == ID_TICK {
                    self.pill_update();
                } else if wp == ID_TOP {
                    self.pill_keep_on_top();
                } else if wp == ID_TOP2 {
                    unsafe {
                        KillTimer(self.pill.hwnd, ID_TOP2);
                    }
                    self.pill_keep_on_top();
                }
                Some(0)
            }
            WM_APP_TOP => {
                // foreground window changed: re-assert z-order now and again shortly after,
                // and close the popups (like focus-loss closes a Qt popup)
                self.pill_keep_on_top();
                unsafe {
                    SetTimer(self.pill.hwnd, ID_TOP2, 150, None);
                }
                self.close_media_popup();
                self.close_quit_popup();
                Some(0)
            }
            WM_APP_OUTSIDE => {
                match wp {
                    0 => self.close_media_popup(),
                    1 => self.close_quit_popup(),
                    _ => self.close_panel(),
                }
                Some(0)
            }
            WM_HOTKEY => {
                self.toggle_panel();
                Some(0)
            }
            WM_APP_AUDIO => {
                self.pill_update();
                Some(0)
            }
            WM_APP_FONTS => {
                // a fallback font arrived: drop glyphs cached with the placeholder box and redraw
                self.fonts.cache.clear();
                self.pill.base_key = None;
                self.pill_relayout();
                self.pill_paint();
                if self.popup.visible {
                    self.popup_draw(true);
                }
                if self.panel.visible && self.panel.state == PState::Open {
                    self.render_panel_full();
                    self.panel_present();
                }
                Some(0)
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------------------------
    // mouse hook (only while a popup is open)
    // ------------------------------------------------------------------------------------
    /// The mouse hook is installed once at startup (see `start`); nothing to do per popup.
    fn sync_hook(&mut self) {}

    fn screen_clamp_x(&self, x: i32, w: i32) -> i32 {
        let m = (4.0 * self.s) as i32;
        x.max(m).min(self.scr_w - w - m)
    }

    // ------------------------------------------------------------------------------------
    // compact popup player
    // ------------------------------------------------------------------------------------
    fn popup_draw(&mut self, force: bool) {
        let st = self.media.state();
        let s = self.s;
        let key = arc_key(&st.thumb);
        if key != self.popup.thumb_key {
            self.popup.thumb_key = key;
            self.popup.thumb_pm = st
                .thumb
                .as_ref()
                .and_then(|t| thumb_to_pixmap(t))
                .and_then(|pm| mask_art(&pm, (76.0 * s).round() as u32, Some(8.0 * s)))
                .or_else(|| self.logo.popup.clone());
        }
        let mut pos = st.position;
        if st.playing && st.duration > 0.0 {
            pos += st.pos_at.elapsed().as_secs_f64() * st.rate;
        }
        if st.duration > 0.0 {
            pos = pos.min(st.duration);
        }
        let (mut pos_txt, dur_txt) = if st.duration > 0.0 { (fmt_time(pos), fmt_time(st.duration)) } else { ("--:--".to_string(), "--:--".to_string()) };
        let mut frac = if st.duration > 0.0 { (pos / st.duration) as f32 } else { 0.0 };
        let knob = self.popup.seek_drag || self.popup.prog_hover;
        if self.popup.seek_drag && st.duration > 0.0 {
            frac = self.popup.seek_frac; // while dragging, show the target position
            pos_txt = fmt_time(frac as f64 * st.duration);
        }
        let vu = self.pill.vu;
        let title = if st.title.is_empty() { "No media playing".to_string() } else { st.title.clone() };
        let sig = PopupSig {
            title: title.clone(),
            artist: st.artist.clone(),
            playing: st.playing,
            pos: pos_txt.clone(),
            dur: dur_txt.clone(),
            frac: (frac * 1000.0) as i32,
            lit: (vu.clamp(0.0, 1.0) * 8.0).round() as i32,
            thumb: key,
            hover: self.popup.hover,
            knob,
        };
        if !force {
            if let Some(old) = self.popup.sig.as_mut() {
                if *old == sig {
                    return;
                }
                let lit = old.lit;
                old.lit = sig.lit;
                if *old == sig && self.popup.visible {
                    // only the meter moved: repaint and upload just that strip
                    self.popup.cv.rect(299.0, 30.0, 6.0, 70.0, P_BG);
                    draw_vu_dots(&mut self.popup.cv, vu);
                    let (x0, y0) = ((299.0 * s) as i32 - 1, (30.0 * s) as i32 - 1);
                    let (x1, y1) = ((305.0 * s).ceil() as i32 + 1, (100.0 * s).ceil() as i32 + 1);
                    self.popup.surf.upload_rect(&self.popup.cv.pm, x0, y0, x1, y1);
                    let (px, py) = self.popup.pos;
                    self.popup.surf.present_dirty(self.popup.hwnd, px, py, self.popup.w, self.popup.h, 255, (x0, y0, x1, y1));
                    return;
                }
                old.lit = lit;
            }
        }
        self.popup.sig = Some(sig);
        let view = PopupView { title, artist: st.artist, playing: st.playing, pos_txt, dur_txt, frac, vu, hover: self.popup.hover, knob, accent: self.accent };
        draw_popup(&mut self.popup.cv, &mut self.fonts, &view, self.popup.thumb_pm.as_ref());
        self.popup.surf.upload(&self.popup.cv.pm);
        if self.popup.visible {
            self.popup.surf.present(self.popup.hwnd, self.popup.pos.0, self.popup.pos.1, self.popup.w, self.popup.h, 255);
        }
    }

    fn open_media_popup(&mut self) {
        let s = self.s;
        self.popup.hover = 0;
        self.popup_draw(true);
        let (px, py) = self.pill.last_pos.unwrap_or((0, 0));
        let (wp, _) = self.pill_size_phys();
        let (pw, ph) = (self.popup.w, self.popup.h);
        let x = self.screen_clamp_x(px + wp / 2 - pw / 2, pw);
        let y = py - ph - (4.0 * s) as i32;
        self.popup.pos = (x, y);
        self.popup.visible = true;
        self.popup.surf.present(self.popup.hwnd, x, y, pw, ph, 255);
        unsafe {
            ShowWindow(self.popup.hwnd, SW_SHOWNOACTIVATE);
        }
        raise_overlay(self.popup.hwnd);
        let m = (12.0 * s) as i32;
        set_pop_rect(0, x + m, y + m, x + pw - m, y + ph - m);
        self.sync_hook();
        self.pill_update();
    }

    fn close_media_popup(&mut self) {
        if !self.popup.visible {
            return;
        }
        self.popup.visible = false;
        self.popup.seek_drag = false;
        self.popup.closed_at = now_s();
        clear_pop_rect(0);
        unsafe {
            ShowWindow(self.popup.hwnd, SW_HIDE);
        }
        self.sync_hook();
    }

    fn popup_seek_to(&mut self, lx: f32) {
        let f = ((lx - 68.0) / 199.0).clamp(0.0, 1.0);
        if (f - self.popup.seek_frac).abs() > 0.0005 {
            self.popup.seek_frac = f;
            self.popup_draw(false);
        }
    }

    fn popup_hover(&mut self, lx: f32, ly: f32) {
        if self.popup.seek_drag {
            self.popup_seek_to(lx);
            return;
        }
        let mut hv = 0;
        for (i, r) in popup_btn_rects().iter().enumerate() {
            if in_rect(*r, lx, ly) {
                hv = i as i32 + 1;
            }
        }
        let ph = in_rect(popup_prog_rect(), lx, ly);
        if hv != self.popup.hover || ph != self.popup.prog_hover {
            self.popup.hover = hv;
            self.popup.prog_hover = ph;
            self.popup_draw(false);
        }
    }

    fn popup_leave(&mut self) {
        if self.popup.hover != 0 || self.popup.prog_hover {
            self.popup.hover = 0;
            self.popup.prog_hover = false;
            self.popup_draw(false);
        }
    }

    fn popup_click(&mut self, lx: f32, ly: f32) {
        for (i, r) in popup_btn_rects().iter().enumerate() {
            if in_rect(*r, lx, ly) {
                let cmd = match i {
                    0 => MediaCmd::Prev,
                    1 => MediaCmd::Toggle,
                    _ => MediaCmd::Next,
                };
                self.media.command(cmd);
            }
        }
        if in_rect(popup_prog_rect(), lx, ly) && self.media.state().duration > 0.0 {
            self.popup.seek_drag = true; // drag the bar, release to jump
            self.popup.seek_frac = ((lx - 68.0) / 199.0).clamp(0.0, 1.0);
            self.popup_draw(false);
        }
    }

    fn popup_up(&mut self) {
        if self.popup.seek_drag {
            self.popup.seek_drag = false;
            let st = self.media.state();
            if st.duration > 0.0 {
                self.media.seek(st.start + self.popup.seek_frac as f64 * st.duration);
            }
            self.popup_draw(true);
        }
    }

    /// Window-level mouse messages (only used if the global hook could not be installed).
    fn popup_msg(&mut self, msg: u32, lp: LPARAM) -> Option<LRESULT> {
        let s = self.s;
        let (px, py) = mouse_xy(lp);
        let (x, y) = (px as f32 / s, py as f32 / s);
        match msg {
            WM_MOUSEMOVE => {
                self.popup_hover(x, y);
                Some(0)
            }
            WM_MOUSELEAVE => {
                self.popup_leave();
                Some(0)
            }
            WM_LBUTTONDOWN => {
                self.popup_click(x, y);
                Some(0)
            }
            WM_LBUTTONUP => {
                self.popup_up();
                Some(0)
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------------------------
    // quit popup
    // ------------------------------------------------------------------------------------
    fn quit_draw(&mut self) {
        draw_quit(&mut self.quit.cv, &mut self.fonts, self.quit.hover);
        self.quit.surf.upload(&self.quit.cv.pm);
        if self.quit.visible {
            self.quit.surf.present(self.quit.hwnd, self.quit.pos.0, self.quit.pos.1, self.quit.w, self.quit.h, 255);
        }
    }

    fn open_quit_popup(&mut self) {
        let s = self.s;
        self.quit.hover = false;
        self.quit_draw();
        let (px, py) = self.pill.last_pos.unwrap_or((0, 0));
        let (wp, _) = self.pill_size_phys();
        let (qw, qh) = (self.quit.w, self.quit.h);
        let x = self.screen_clamp_x(px + wp / 2 - qw / 2, qw);
        let y = py - qh - (4.0 * s) as i32;
        self.quit.pos = (x, y);
        self.quit.visible = true;
        self.quit.surf.present(self.quit.hwnd, x, y, qw, qh, 255);
        unsafe {
            ShowWindow(self.quit.hwnd, SW_SHOWNOACTIVATE);
        }
        raise_overlay(self.quit.hwnd);
        let m = (12.0 * s) as i32;
        set_pop_rect(1, x + m, y + m, x + qw - m, y + qh - m);
        self.sync_hook();
        self.pill_update(); // keeps the timer running so Esc can close the popup
    }

    fn close_quit_popup(&mut self) {
        if !self.quit.visible {
            return;
        }
        self.quit.visible = false;
        self.quit.closed_at = now_s();
        clear_pop_rect(1);
        unsafe {
            ShowWindow(self.quit.hwnd, SW_HIDE);
        }
        self.sync_hook();
    }

    fn quit_hover(&mut self, lx: f32, ly: f32) {
        let hv = in_rect(quit_btn_rect(), lx, ly);
        if hv != self.quit.hover {
            self.quit.hover = hv;
            self.quit_draw();
        }
    }

    fn quit_leave(&mut self) {
        if self.quit.hover {
            self.quit.hover = false;
            self.quit_draw();
        }
    }

    fn quit_click(&mut self, lx: f32, ly: f32) {
        if in_rect(quit_btn_rect(), lx, ly) {
            log("quit requested from the popup");
            unsafe {
                PostQuitMessage(0);
            }
        }
    }

    /// Window-level mouse messages (only used if the global hook could not be installed).
    fn quit_msg(&mut self, msg: u32, lp: LPARAM) -> Option<LRESULT> {
        let s = self.s;
        let (px, py) = mouse_xy(lp);
        let (x, y) = (px as f32 / s, py as f32 / s);
        match msg {
            WM_MOUSEMOVE => {
                self.quit_hover(x, y);
                Some(0)
            }
            WM_MOUSELEAVE => {
                self.quit_leave();
                Some(0)
            }
            WM_LBUTTONDOWN => {
                self.quit_click(x, y);
                Some(0)
            }
            _ => None,
        }
    }
}

// ============================================================================
// DOCK LINE + DASHBOARD + PREVIEW
// ============================================================================
impl App {
    // ------------------------------------------------------------------------------------
    // overlays shared housekeeping (called from the pill's 500 ms tick / foreground change)
    // ------------------------------------------------------------------------------------
    fn overlays_sync(&mut self, fs: bool) {
        if !DASH_ENABLED {
            return;
        }
        if fs {
            if self.panel.visible {
                self.finish_hide_panel();
            }
            if self.dock.visible {
                self.cancel_dwell();
                unsafe {
                    ShowWindow(self.dock.hwnd, SW_HIDE);
                }
                self.dock.visible = false;
                clear_hit_rect(T_DOCK);
            }
            return;
        }
        if !self.dock.visible {
            self.render_dock();
            unsafe {
                ShowWindow(self.dock.hwnd, SW_SHOWNOACTIVATE);
            }
            self.dock.visible = true;
            set_hit_rect(T_DOCK, self.dock.x, self.dock.y, self.dock.x + self.dock.w, self.dock.y + self.dock.h);
            log("dock line shown");
        }
        raise_overlay_soft(self.dock.hwnd);
        if self.panel.visible {
            raise_overlay_soft(self.panel.hwnd);
        }
    }

    // ------------------------------------------------------------------------------------
    // dock line (hold 0.6 s / click to open the dashboard)
    // ------------------------------------------------------------------------------------
    fn render_dock(&mut self) {
        let t = self.dock.progress;
        let a = self.dash_accent;
        {
            let cv = &mut self.dock.cv;
            cv.pm.fill(Color::from_rgba8(HIT[0], HIT[1], HIT[2], HIT[3]));
            let lerp = |w: u8, c: u8| (w as f32 + (c as f32 - w as f32) * t) as u8;
            let col = [lerp(255, a[0]), lerp(255, a[1]), lerp(255, a[2]), (120.0 + 135.0 * t) as u8];
            let w = DASH_LINE_W * (1.0 + 0.5 * t);
            let h = 4.0 + t;
            cv.rrect((DASH_HOT_W - w) / 2.0, DOCK_H - h - 2.0, w, h, h / 2.0, col);
        }
        self.dock.surf.upload(&self.dock.cv.pm);
        self.dock.surf.present(self.dock.hwnd, self.dock.x, self.dock.y, self.dock.w, self.dock.h, 255);
    }

    fn dock_can_open(&self) -> bool {
        !self.panel.visible && now_s() - self.panel.closed_at > 0.25
    }

    fn cancel_dwell(&mut self) {
        unsafe {
            KillTimer(self.dock.hwnd, ID_DWELL);
        }
        self.dock.dwell = None;
        if self.dock.progress != 0.0 {
            self.dock.progress = 0.0;
            self.render_dock();
        }
    }

    fn dock_enter(&mut self) {
        if !self.dock.logged_move {
            self.dock.logged_move = true;
            log("dock line: cursor is over it (hover works)");
        }
        if self.dock_can_open() && self.dock.dwell.is_none() {
            self.dock.dwell = Some(Instant::now());
            unsafe {
                SetTimer(self.dock.hwnd, ID_DWELL, 16, None);
            }
        }
    }

    fn dock_leave(&mut self) {
        self.cancel_dwell();
    }

    fn dock_click(&mut self) {
        log("dock line clicked");
        if self.dock_can_open() {
            self.cancel_dwell();
            self.open_panel();
        }
    }

    fn dock_msg(&mut self, msg: u32, wp: WPARAM) -> Option<LRESULT> {
        match msg {
            WM_MOUSEMOVE => {
                self.dock_enter();
                Some(0)
            }
            WM_MOUSELEAVE => {
                self.dock_leave();
                Some(0)
            }
            WM_LBUTTONDOWN => {
                self.dock_click();
                Some(0)
            }
            WM_TIMER => {
                if wp == ID_DWELL {
                    if let Some(t0) = self.dock.dwell {
                        let p = (t0.elapsed().as_secs_f32() / DASH_DWELL.as_secs_f32()).min(1.0);
                        if p >= 1.0 {
                            log("dwell complete - opening dashboard");
                            self.cancel_dwell();
                            self.open_panel();
                        } else {
                            self.dock.progress = p;
                            self.render_dock();
                        }
                    }
                }
                Some(0)
            }
            _ => None,
        }
    }

    /// Mouse events from the global hook (posted to the main window).
    fn on_mouse(&mut self, wp: WPARAM, lp: LPARAM) {
        let t = wp & 0xFF; // 0xFF = none
        let kind = (wp >> 8) & 0xFF;
        let delta = ((wp >> 16) & 0xFFFF) as u16 as i16;
        let x = ((lp as i64) & 0xFFFF_FFFF) as u32 as i32;
        let y = ((lp as i64) >> 32) as i32;
        let s = self.s;
        if kind == MK_LUP {
            self.panel_up();
            self.popup_up();
            return;
        }
        if kind == MK_RUP {
            return;
        }
        let loc = |ox: i32, oy: i32| ((x - ox) as f32 / s, (y - oy) as f32 / s);
        match t {
            T_PILL => match kind {
                MK_LDOWN => self.pill_press(true),
                MK_RDOWN => self.pill_press(false),
                _ => {}
            },
            T_POPUP => {
                let o = self.popup.pos;
                let (lx, ly) = loc(o.0, o.1);
                match kind {
                    MK_MOVE => self.popup_hover(lx, ly),
                    MK_LEAVE => self.popup_leave(),
                    MK_LDOWN => self.popup_click(lx, ly),
                    _ => {}
                }
            }
            T_QUIT => {
                let o = self.quit.pos;
                let (lx, ly) = loc(o.0, o.1);
                match kind {
                    MK_MOVE => self.quit_hover(lx, ly),
                    MK_LEAVE => self.quit_leave(),
                    MK_LDOWN => self.quit_click(lx, ly),
                    _ => {}
                }
            }
            T_DOCK => match kind {
                MK_MOVE => self.dock_enter(),
                MK_LEAVE => self.dock_leave(),
                MK_LDOWN => self.dock_click(),
                _ => {}
            },
            T_PANEL => {
                let (lx, ly) = loc(self.panel.cur.0, self.panel.cur.1);
                match kind {
                    MK_MOVE => self.panel_move(lx, ly),
                    MK_LEAVE => self.panel_leave(),
                    MK_LDOWN => self.panel_down(lx, ly),
                    MK_WHEEL => self.panel_wheel(delta as f32),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------------------------
    // dashboard panel
    // ------------------------------------------------------------------------------------
    fn make_model(&mut self) -> DashModel {
        if self.stats.t.elapsed() >= Duration::from_millis(900) {
            let cpu = self.cpu.read();
            self.stats = Stats { t: Instant::now(), ram: ram_info(), cpu, uptime: uptime_text() };
        }
        let (weather, failed) = match self.weather.lock() {
            Ok(g) => (g.data.clone(), g.failed),
            Err(_) => (None, false),
        };
        DashModel {
            tab: self.panel.tab,
            now: local_now(),
            cal_y: self.panel.cal_y,
            cal_m: self.panel.cal_m,
            accent: self.dash_accent,
            user: self.user.clone(),
            host: self.host.clone(),
            uptime: self.stats.uptime.clone(),
            ram: self.stats.ram,
            cpu: self.stats.cpu,
            threads: {
                static THREADS: OnceLock<usize> = OnceLock::new();
                *THREADS.get_or_init(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1))
            },
            media: self.media.state(),
            display: self.panel.display,
            weather,
            weather_failed: failed,
            wins: self.panel.wins.clone(),
            win_hover: self.panel.win_hover,
            scroll: self.panel.scroll,
            btn_hover: self.panel.btn_hover,
            seek_frac: if self.panel.seek_drag { Some(self.panel.seek_frac) } else { None },
            prog_hover: self.panel.prog_hover,
            intro: if self.panel.intro_done { 99.0 } else { self.panel.opened_at.elapsed().as_secs_f32() },
            outro: if self.panel.state == PState::Closing { self.panel.t0.elapsed().as_secs_f32() } else { -1.0 },
            peaks: self.panel.peaks,
            paint: self.dash_vis_paint(),
            ring: self.ring_cfg(),
            settings: self.settings.clone(),
            win_accent: self.win_accent,
            bt: bt_snapshot(),
            bt_menu: self.panel.bt_menu,
            bt_scroll: self.panel.bt_scroll,
            bt_confirm: self.panel.bt_confirm,
            bg: self.bg_now(),
        }
    }

    fn render_panel_full(&mut self) {
        let m = self.make_model();
        self.panel.last_sec = m.now.s;
        self.panel.last_timeline = (m.media.position, m.media.duration);
        self.panel.layers = None; // content may have changed
        self.panel.ring_sig = None;
        {
            let assets = DashAssets {
                avatar: self.panel.avatar_pm.as_ref(),
                art_small: self.panel.art_small.as_ref(),
                art_big: self.panel.art_big.as_ref(),
                icons: &self.icons,
            };
            draw_panel(&mut self.panel.cv, &mut self.fonts, &m, &assets);
            if ring_rect(m.tab).is_some() {
                // reuse the snapshot buffer instead of allocating a new one every redraw
                match self.panel.snapshot.as_mut() {
                    Some(snap) => snap.data_mut().copy_from_slice(self.panel.cv.pm.data()),
                    None => self.panel.snapshot = Some(self.panel.cv.pm.clone()),
                }
                let art = ring_art(m.tab, assets.art_small, assets.art_big);
                let anim = widget_anim(m.intro, m.outro, 1);
                draw_dash_ring(&mut self.panel.cv, &mut self.fonts, m.tab, anim, &m.display, &m.peaks, art, &m.paint, &m.ring);
            } else {
                self.panel.snapshot = None;
            }
        }
        self.ly_step(true); // lyric lines (Media tab with lyrics on)
        self.panel.surf.upload(&self.panel.cv.pm);
    }

    /// One frame of the slide-in / slide-out animation, composed from cached layers.
    fn render_panel_anim(&mut self) {
        if self.panel.layers.is_none() {
            let m = self.make_model();
            self.panel.last_sec = m.now.s;
            let assets = DashAssets {
                avatar: self.panel.avatar_pm.as_ref(),
                art_small: self.panel.art_small.as_ref(),
                art_big: self.panel.art_big.as_ref(),
                icons: &self.icons,
            };
            let (w, h) = (self.panel.surf.w, self.panel.surf.h);
            self.panel.layers = Some(build_panel_layers(self.s, w, h, &mut self.fonts, &m, &assets));
        }
        let intro = if self.panel.intro_done { 99.0 } else { self.panel.opened_at.elapsed().as_secs_f32() };
        let outro = if self.panel.state == PState::Closing { self.panel.t0.elapsed().as_secs_f32() } else { -1.0 };
        let s = self.s;
        let tab = self.panel.tab;
        if let Some(layers) = self.panel.layers.as_ref() {
            self.panel.cv.pm.data_mut().copy_from_slice(layers.base.data());
            for (idx, x, y, pm) in &layers.items {
                if let Some((dy, al)) = widget_anim(intro, outro, *idx) {
                    composite(&mut self.panel.cv.pm, pm, *x, *y + (dy * s).round() as i32, al);
                }
            }
        }
        draw_panel_handle(&mut self.panel.cv, self.dash_accent);
        let art = ring_art(tab, self.panel.art_small.as_ref(), self.panel.art_big.as_ref());
        let anim = widget_anim(intro, outro, 1);
        let (paint, rc) = (self.dash_vis_paint(), self.ring_cfg());
        draw_dash_ring(&mut self.panel.cv, &mut self.fonts, tab, anim, &self.panel.display, &self.panel.peaks, art, &paint, &rc);
        self.panel.surf.upload(&self.panel.cv.pm);
    }

    fn panel_present(&self) {
        let (x, y, a) = self.panel.cur;
        self.panel.surf.present(self.panel.hwnd, x, y, self.panel.surf.w, self.panel.surf.h, a);
    }

    /// (Re)build the circular album-art pixmaps when the track's thumbnail changes.
    /// Background colours right now: a smooth fade from the previous track's colours.
    fn bg_now(&self) -> [Rgba; 2] {
        let e = ease_out((self.panel.bg_t0.elapsed().as_secs_f32() / 0.9).clamp(0.0, 1.0));
        [mix(self.panel.bg_from[0], self.panel.bg_to[0], e), mix(self.panel.bg_from[1], self.panel.bg_to[1], e)]
    }

    fn panel_sync_art(&mut self) {
        let st = self.media.state();
        let key = arc_key(&st.thumb);
        if key == self.panel.art_key {
            return;
        }
        self.panel.art_key = key;
        let target = st.thumb.as_ref().and_then(|t| art_palette(&t.rgba, t.w, t.h)).unwrap_or([self.dash_accent, self.dash_accent2]);
        self.panel.bg_from = if self.panel.bg_ready { self.bg_now() } else { target };
        self.panel.bg_to = target;
        self.panel.bg_t0 = Instant::now();
        self.panel.bg_ready = true;
        let s = self.s;
        match st.thumb.as_ref().and_then(|t| thumb_to_pixmap(t)) {
            Some(pm) => {
                self.panel.art_small = mask_art(&pm, (ring_art_diameter(132.0) * s).round() as u32, None);
                self.panel.art_big = mask_art(&pm, (ring_art_diameter(300.0) * s).round() as u32, None);
            }
            None => {
                self.panel.art_small = self.logo.small.clone();
                self.panel.art_big = self.logo.big.clone();
            }
        }
    }

    fn toggle_panel(&mut self) {
        if self.panel.visible {
            self.close_panel();
        } else if now_s() - self.panel.closed_at > 0.1 {
            self.open_panel();
        }
    }

    fn open_panel(&mut self) {
        if !DASH_ENABLED || self.panel.visible {
            return;
        }
        let n = local_now();
        self.panel.tab = 0;
        BT_OPEN.store(false, Ordering::Relaxed);
        BT_PARTIAL.store(false, Ordering::Relaxed);
        self.panel.bt_menu = None;
        self.panel.bt_scroll = 0;
        self.panel.bt_confirm = false;
        self.panel.bt_poll_at = None;
        self.panel.cal_y = n.y;
        self.panel.cal_m = n.mo;
        self.panel.scroll = 0.0;
        self.panel.win_hover = None;
        self.panel.btn_hover = 0;
        self.panel.display = [0.0; NUM_BARS];
        self.panel.peaks = [0.0; NUM_BARS];
        self.panel.live = false;
        self.panel_sync_art();
        weather_refresh(&self.weather);
        self.panel.opened_at = Instant::now();
        self.panel.intro_done = false;
        self.panel.seek_drag = false;
        self.panel.prog_hover = false;
        self.render_panel_full();
        let wa = work_area();
        let (pw, ph) = (self.panel.surf.w, self.panel.surf.h);
        let fx = wa.left + ((wa.right - wa.left) - pw) / 2;
        let fy = wa.bottom - ph - (10.0 * self.s) as i32;
        self.panel.final_pos = (fx, fy);
        self.panel.state = PState::Opening;
        self.panel.t0 = Instant::now();
        self.panel.cur = (fx, fy + (40.0 * self.s) as i32, 0);
        self.panel_present();
        self.panel.visible = true;
        self.media_demand_sync();
        unsafe {
            self.panel.fg_at_open = GetForegroundWindow();
            ShowWindow(self.panel.hwnd, SW_SHOWNOACTIVATE);
        }
        raise_overlay(self.panel.hwnd);
        set_pop_rect(2, fx, fy, fx + pw, fy + ph);
        self.sync_hook();
        self.panel.frame_ms = 1000 / vis_fps();
        unsafe {
            SetTimer(self.panel.hwnd, ID_ANIM, 16, None);
            SetTimer(self.panel.hwnd, ID_TICK, 100, None);
            SetTimer(self.panel.hwnd, ID_FRAME, self.panel.frame_ms, None);
        }
        log(&format!("dashboard opened at ({}, {}) size {}x{}", fx, fy, pw, ph));
    }

    fn close_panel(&mut self) {
        if !self.panel.visible || self.panel.state == PState::Closing {
            return;
        }
        self.panel.close_y0 = self.panel.cur.1;
        self.panel.close_a0 = self.panel.cur.2 as f32 / 255.0;
        self.panel.state = PState::Closing;
        self.panel.t0 = Instant::now();
        self.panel.layers = None; // rebuild from the current content for the exit animation
        self.hide_preview();
        unsafe {
            SetTimer(self.panel.hwnd, ID_ANIM, 16, None);
        }
    }

    /// Hide immediately (no animation) and release timers / hook.
    fn finish_hide_panel(&mut self) {
        unsafe {
            for id in [ID_ANIM, ID_TICK, ID_FRAME, ID_PREVIEW, ID_PHIDE] {
                KillTimer(self.panel.hwnd, id);
            }
            ReleaseCapture();
            ShowWindow(self.panel.hwnd, SW_HIDE);
        }
        self.hide_preview();
        self.panel.state = PState::Hidden;
        self.panel.visible = false;
        self.media_demand_sync();
        self.panel.drag_y0 = None;
        self.panel.tracking = false;
        self.panel.win_hover = None;
        self.panel.pending = None;
        self.panel.seek_drag = false;
        self.panel.drag_ctl = None;
        self.panel.prog_hover = false;
        self.panel.snapshot = None;
        self.panel.layers = None;
        self.panel.closed_at = now_s();
        clear_pop_rect(2);
        self.sync_hook();
        log("dashboard closed");
    }

    fn anim_step(&mut self) {
        let el = self.panel.t0.elapsed().as_secs_f32();
        let (fx, fy) = self.panel.final_pos;
        match self.panel.state {
            PState::Opening | PState::Open => {
                if self.panel.state == PState::Opening {
                    // springy slide-up with a small overshoot, fading in over the first part
                    let p = (el / 0.45).min(1.0);
                    let e = ease_out_back(p);
                    let a = ease_out((p / 0.5).min(1.0));
                    self.panel.cur = (fx, fy + ((40.0 * self.s) * (1.0 - e)) as i32, (255.0 * a) as u8);
                    if p >= 1.0 {
                        self.panel.state = PState::Open;
                    }
                }
                if !self.panel.intro_done {
                    // widgets are still sliding in: redraw the panel each frame
                    if self.panel.opened_at.elapsed().as_secs_f32() >= INTRO_TOTAL {
                        self.panel.intro_done = true;
                        self.render_panel_full(); // final frame; also takes the ring snapshot
                    } else {
                        self.render_panel_anim();
                    }
                }
                self.panel_present();
                if self.panel.state == PState::Open && self.panel.intro_done {
                    unsafe {
                        KillTimer(self.panel.hwnd, ID_ANIM);
                    }
                }
            }
            PState::Closing => {
                // widgets leave one after another while the panel sinks and fades
                let p = (el / CLOSE_T).min(1.0);
                let e = ease_in(p);
                self.panel.cur = (fx, self.panel.close_y0 + ((28.0 * self.s) * e) as i32, (255.0 * self.panel.close_a0 * (1.0 - e)) as u8);
                self.render_panel_anim();
                self.panel_present();
                if p >= 1.0 {
                    self.finish_hide_panel();
                }
            }
            _ => unsafe {
                KillTimer(self.panel.hwnd, ID_ANIM);
            },
        }
    }

    fn refresh_windows(&mut self) -> bool {
        let w = list_app_windows();
        if w == self.panel.wins {
            return false;
        }
        for wi in &w {
            if !wi.exe.is_empty() && !self.icons.contains_key(&wi.exe) {
                if let Some(pair) = icon_pair_for_exe(&wi.exe) {
                    self.icons.insert(wi.exe.clone(), pair);
                }
            }
        }
        self.panel.wins = w;
        let ms = max_scroll(self.panel.wins.len());
        if self.panel.scroll > ms {
            self.panel.scroll = ms;
        }
        self.panel.win_hover = None;
        self.panel.pending = None;
        self.hide_preview();
        true
    }

    fn panel_tick(&mut self) {
        let fg = unsafe { GetForegroundWindow() };
        let switched = !self.panel.fg_at_open.is_null() && !fg.is_null() && fg != self.panel.fg_at_open;
        if esc_down() || switched {
            self.close_panel();
            return;
        }
        if self.panel.state == PState::Closing {
            return;
        }
        self.panel.tick_n = self.panel.tick_n.wrapping_add(1);
        let st = self.media.state();
        // the dashboard tab has a clock; the media tab only moves while playing; workspaces are static
        let ticking = self.panel.tab == 0 || (self.panel.tab == 1 && st.playing);
        let mut redraw = ticking && local_now().s != self.panel.last_sec;

        if self.panel.tab == 1 && !st.playing && ((st.position - self.panel.last_timeline.0).abs() > 0.5 || st.duration != self.panel.last_timeline.1) {
            redraw = true;
        }
        let sig = (st.title.clone(), st.artist.clone(), st.playing, arc_key(&st.thumb));
        if sig != self.panel.media_sig {
            self.panel.media_sig = sig;
            self.panel_sync_art();
            redraw = true;
        }
        if self.panel.tab == 0 {
            weather_refresh(&self.weather);
            let wsig = self.weather.lock().map(|g| (g.ver, g.failed)).unwrap_or((0, false));
            if wsig != self.panel.weather_sig {
                self.panel.weather_sig = wsig;
                redraw = true;
            }
            if !self.panel.avatar_loaded {
                let mut take: Option<Thumb> = None;
                let mut done = false;
                if let Ok(mut g) = self.avatar.lock() {
                    done = g.done;
                    if done {
                        take = g.thumb.take();
                    }
                }
                if done {
                    self.panel.avatar_loaded = true;
                    if let Some(t) = take {
                        if let Some(pm) = thumb_to_pixmap(&t) {
                            self.panel.avatar_pm = mask_art(&pm, (80.0 * self.s).round() as u32, None);
                        }
                    }
                    redraw = true;
                }
            }
        }
        if self.panel.tab == 1 && ly_on() {
            ly_ensure(&st);
            let v = LY_VER.load(Ordering::Relaxed);
            if v != self.panel.ly_ver {
                self.panel.ly_ver = v;
                self.panel.ly_sig = None;
            }
        }
        if self.panel.tab <= 1 && self.panel.bg_t0.elapsed() < Duration::from_millis(1000) {
            redraw = true; // the background colours are still fading
        }
        if self.panel.tab == 0 {
            let v = BT_VER.load(Ordering::Relaxed);
            if v != self.panel.bt_ver {
                self.panel.bt_ver = v;
                redraw = true;
            }
            let every = Duration::from_secs(if bt_open() { 4 } else { 15 });
            if self.panel.bt_poll_at.map_or(true, |t| t.elapsed() > every) {
                self.panel.bt_poll_at = Some(Instant::now());
                bt_refresh();
            }
        }
        if self.panel.tab == 2 && self.panel.tick_n % 20 == 0 && self.refresh_windows() {
            redraw = true;
        }
        if redraw {
            self.render_panel_full();
            self.panel_present();
        }
    }

    /// Visualizer ring: only the ring square is redrawn, from a clean snapshot.
    fn panel_frame(&mut self) {
        let (target, _vu, fresh) = self.audio.read();
        let was_live = self.panel.live;
        if fresh || was_live {
            let tgt = if fresh { target } else { [0.0; NUM_BARS] };
            let (rise, fall, dt) = timed_smoothing(self.panel.rise, self.panel.fall, &mut self.panel.step_at, 1.0 / vis_fps() as f32);
            let mut mx = 0.0f32;
            for i in 0..NUM_BARS {
                let d = self.panel.display[i];
                let nd = if tgt[i] > d { d + (tgt[i] - d) * rise } else { d * fall };
                self.panel.display[i] = nd;
                let pk = self.panel.peaks[i];
                self.panel.peaks[i] = if nd >= pk { nd } else { (pk - dt * 0.9).max(nd) };
                mx = mx.max(nd).max(self.panel.peaks[i]);
            }
            self.panel.live = mx > 0.003 || (fresh && target.iter().any(|&v| v > 0.0));
            if !self.panel.live {
                self.panel.display = [0.0; NUM_BARS];
                self.panel.peaks = [0.0; NUM_BARS];
            }
            let tab = self.panel.tab;
            if let Some((x, y, size)) = ring_rect(tab).filter(|_| self.panel.state == PState::Open && self.panel.intro_done) {
                let s = self.s;
                let hue_q = if self.settings.v[S_RGB] == 1 { (self.vis_hue() * 256.0) as u16 } else { 0 };
                let steps = (ring_steps(&self.panel.display, size * s), ring_steps(&self.panel.peaks, size * s), hue_q);
                if self.panel.ring_sig != Some(steps) {
                    let (x0, y0) = (((x * s) as i32) - 2, ((y * s) as i32) - 2);
                    let (x1, y1) = ((((x + size) * s) as i32) + 2, (((y + size) * s) as i32) + 2);
                    let (paint, rc) = (self.dash_vis_paint(), self.ring_cfg());
                    if let Some(snap) = self.panel.snapshot.as_ref() {
                        copy_region(&mut self.panel.cv.pm, snap, x0, y0, x1, y1);
                        let art = ring_art(tab, self.panel.art_small.as_ref(), self.panel.art_big.as_ref());
                        draw_ring(&mut self.panel.cv, &mut self.fonts, x, y, size, &self.panel.display, &self.panel.peaks, art, &paint, &rc);
                        self.panel.surf.upload_rect(&self.panel.cv.pm, x0, y0, x1, y1);
                        let (wx, wy, a) = self.panel.cur;
                        self.panel.surf.present_dirty(self.panel.hwnd, wx, wy, self.panel.surf.w, self.panel.surf.h, a, (x0, y0, x1, y1));
                        self.panel.ring_sig = Some(steps);
                    }
                }
            }
        }
        if let Some((x0, y0, x1, y1)) = self.ly_step(false) {
            self.panel.surf.upload_rect(&self.panel.cv.pm, x0, y0, x1, y1);
            let (wx, wy, a) = self.panel.cur;
            self.panel.surf.present_dirty(self.panel.hwnd, wx, wy, self.panel.surf.w, self.panel.surf.h, a, (x0, y0, x1, y1));
        }
        let want = if self.panel.live || self.ly_animating() { 1000 / vis_fps() } else { 120 };
        if want != self.panel.frame_ms {
            self.panel.frame_ms = want;
            unsafe {
                SetTimer(self.panel.hwnd, ID_FRAME, want, None);
            }
        }
    }

    fn hit_tile(&self, x: f32, y: f32) -> Option<usize> {
        if !in_rect(VIEW, x, y) {
            return None;
        }
        for i in 0..self.panel.wins.len() {
            if in_rect(tile_rect(i, self.panel.scroll), x, y) {
                return Some(i);
            }
        }
        None
    }

    fn set_tab(&mut self, tab: usize) {
        if tab == self.panel.tab {
            return;
        }
        self.panel.tab = tab;
        BT_OPEN.store(false, Ordering::Relaxed);
        BT_PARTIAL.store(false, Ordering::Relaxed);
        self.panel.bt_menu = None;
        self.panel.win_hover = None;
        self.panel.btn_hover = 0;
        self.panel.pending = None;
        self.hide_preview();
        unsafe {
            if tab != 2 {
                self.panel.frame_ms = 1000 / vis_fps();
                SetTimer(self.panel.hwnd, ID_FRAME, self.panel.frame_ms, None);
            } else {
                KillTimer(self.panel.hwnd, ID_FRAME);
            }
        }
        if tab == 2 {
            self.panel.scroll = 0.0;
            let _ = self.refresh_windows();
        }
        // the new page's widgets slide in again
        self.panel.opened_at = Instant::now();
        self.panel.intro_done = false;
        self.render_panel_full();
        self.panel_present();
        unsafe {
            SetTimer(self.panel.hwnd, ID_ANIM, 16, None);
        }
    }

    fn preview_hover_changed(&mut self, hi: Option<usize>) {
        unsafe {
            match hi {
                Some(i) => {
                    KillTimer(self.panel.hwnd, ID_PHIDE);
                    self.panel.pending = Some(i);
                    if self.preview.visible {
                        self.show_preview(i); // already previewing: switch instantly, like the taskbar
                    } else {
                        SetTimer(self.panel.hwnd, ID_PREVIEW, PREVIEW_DELAY.as_millis() as u32, None);
                    }
                }
                None => {
                    KillTimer(self.panel.hwnd, ID_PREVIEW);
                    self.panel.pending = None;
                    SetTimer(self.panel.hwnd, ID_PHIDE, 150, None);
                }
            }
        }
    }

    fn panel_down(&mut self, x: f32, y: f32) {
        if y >= PANEL_H - 23.0 {
            self.panel.drag_y0 = Some(y); // handle bar: click or drag down to close
        } else if y < TABS_BOTTOM {
            let tab = (((x - 1.0) / ((PANEL_W - 2.0) / 4.0)) as i32).clamp(0, 3) as usize;
            self.set_tab(tab);
        } else if self.panel.tab == 0 && bt_open() {
            self.bt_down(x, y);
        } else if self.panel.tab == 0 && in_rect(bt_chip_rect(), x, y) {
            self.bt_chip_down(x, y);
        } else if self.panel.tab <= 1 {
            if in_rect(ly_btn_rect(self.panel.tab == 1), x, y) {
                self.ly_click();
                return;
            }
            let pr = dash_prog_rect(self.panel.tab == 1);
            if in_rect(pr, x, y) {
                if self.media.state().duration > 0.0 {
                    self.panel.seek_drag = true; // drag the bar, release to jump
                    self.panel.seek_frac = ((x - pr.0) / pr.2).clamp(0.0, 1.0);
                    self.render_panel_full();
                    self.panel_present();
                }
                return;
            }
            let l = media_layout(self.panel.tab == 1);
            for (i, r) in media_btn_rects(&l).iter().enumerate() {
                if in_rect(*r, x, y) {
                    let cmd = match i {
                        0 => MediaCmd::Prev,
                        1 => MediaCmd::Toggle,
                        _ => MediaCmd::Next,
                    };
                    self.media.command(cmd);
                }
            }
            if self.panel.tab == 0 && (in_rect(cal_prev_rect(), x, y) || in_rect(cal_next_rect(), x, y)) {
                let delta: i32 = if in_rect(cal_prev_rect(), x, y) { -1 } else { 1 };
                let m0 = self.panel.cal_m as i32 - 1 + delta;
                self.panel.cal_y += m0.div_euclid(12);
                self.panel.cal_m = (m0.rem_euclid(12) + 1) as u32;
                self.render_panel_full();
                self.panel_present();
            }
        } else if self.panel.tab == 3 {
            self.settings_down(x, y);
        } else if let Some(i) = self.hit_tile(x, y) {
            let hw = self.panel.wins[i].hwnd;
            self.finish_hide_panel();
            focus_window(hw);
        }
    }

    fn panel_move(&mut self, x: f32, y: f32) {
        if let Some(ci) = self.panel.drag_ctl {
            self.slider_to(ci, x);
            return;
        }
        if self.panel.seek_drag {
            let pr = dash_prog_rect(self.panel.tab == 1);
            let f = ((x - pr.0) / pr.2).clamp(0.0, 1.0);
            if (f - self.panel.seek_frac).abs() > 0.0005 {
                self.panel.seek_frac = f;
                self.render_panel_full();
                self.panel_present();
            }
            return;
        }
        if let Some(y0) = self.panel.drag_y0 {
            if y - y0 > 24.0 {
                self.panel.drag_y0 = None;
                self.close_panel();
            }
            return;
        }
        match self.panel.tab {
            0 if bt_open() => {}
            0 | 1 => {
                let l = media_layout(self.panel.tab == 1);
                let mut hv = 0;
                for (i, r) in media_btn_rects(&l).iter().enumerate() {
                    if in_rect(*r, x, y) {
                        hv = i as i32 + 1;
                    }
                }
                let ph = in_rect(dash_prog_rect(self.panel.tab == 1), x, y);
                if hv != self.panel.btn_hover || ph != self.panel.prog_hover {
                    self.panel.btn_hover = hv;
                    self.panel.prog_hover = ph;
                    self.render_panel_full();
                    self.panel_present();
                }
            }
            3 => {}
            _ => {
                let hi = self.hit_tile(x, y);
                if hi != self.panel.win_hover {
                    self.panel.win_hover = hi;
                    self.render_panel_full();
                    self.panel_present();
                    self.preview_hover_changed(hi);
                }
            }
        }
    }

    fn panel_up(&mut self) {
        if self.panel.drag_ctl.take().is_some() {
            self.settings.save();
            return;
        }
        if self.panel.seek_drag {
            self.panel.seek_drag = false;
            let st = self.media.state();
            if st.duration > 0.0 {
                self.media.seek(st.start + self.panel.seek_frac as f64 * st.duration);
            }
            if self.panel.visible {
                self.render_panel_full();
                self.panel_present();
            }
            return;
        }
        if self.panel.drag_y0.take().is_some() {
            self.close_panel(); // released without dragging = plain click on the handle
        }
    }

    fn panel_wheel(&mut self, delta: f32) {
        if self.panel.tab == 1 && ly_on() {
            let (status, lines) = ly_snapshot();
            if status == LyStatus::Plain {
                let max = lines.len().saturating_sub(1) as f32;
                self.panel.ly_manual = (self.panel.ly_manual - delta / 120.0 * 2.0).clamp(0.0, max);
            }
            return;
        }
        if self.panel.tab == 0 && bt_open() {
            let max = bt_snapshot().devs.len().saturating_sub(BT_ROWS);
            let ns = if delta > 0.0 { self.panel.bt_scroll.saturating_sub(1) } else { (self.panel.bt_scroll + 1).min(max) };
            if ns != self.panel.bt_scroll {
                self.panel.bt_scroll = ns;
                self.panel.bt_menu = None;
                self.bt_redraw();
            }
            return;
        }
        if self.panel.tab == 2 {
            let ms = max_scroll(self.panel.wins.len());
            let ns = (self.panel.scroll - delta / 120.0 * 48.0).clamp(0.0, ms);
            if ns != self.panel.scroll {
                self.panel.scroll = ns;
                self.panel.win_hover = None;
                self.hide_preview();
                self.render_panel_full();
                self.panel_present();
            }
        }
    }

    fn panel_leave(&mut self) {
        if self.panel.drag_y0.take().is_some() {
            self.close_panel(); // handle dragged out of the panel
            return;
        }
        let had = self.panel.win_hover.is_some() || self.panel.btn_hover != 0 || self.panel.prog_hover;
        self.panel.win_hover = None;
        self.panel.btn_hover = 0;
        self.panel.prog_hover = false;
        if self.panel.tab == 2 {
            self.preview_hover_changed(None);
        }
        if had && self.panel.visible {
            self.render_panel_full();
            self.panel_present();
        }
    }

    fn panel_msg(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        let s = self.s;
        match msg {
            WM_TIMER => {
                if wp == ID_ANIM {
                    self.anim_step();
                } else if wp == ID_TICK {
                    self.panel_tick();
                } else if wp == ID_FRAME {
                    self.panel_frame();
                } else if wp == ID_PREVIEW {
                    unsafe {
                        KillTimer(self.panel.hwnd, ID_PREVIEW);
                    }
                    if let Some(i) = self.panel.pending {
                        self.show_preview(i);
                    }
                } else if wp == ID_PHIDE {
                    unsafe {
                        KillTimer(self.panel.hwnd, ID_PHIDE);
                    }
                    self.hide_preview();
                }
                Some(0)
            }
            WM_LBUTTONDOWN => {
                let (px, py) = mouse_xy(lp);
                self.panel_down(px as f32 / s, py as f32 / s);
                Some(0)
            }
            WM_MOUSEMOVE => {
                let (px, py) = mouse_xy(lp);
                self.panel_move(px as f32 / s, py as f32 / s);
                Some(0)
            }
            WM_MOUSELEAVE => {
                self.panel_leave();
                Some(0)
            }
            WM_LBUTTONUP => {
                self.panel_up();
                Some(0)
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp >> 16) & 0xFFFF) as u16 as i16 as f32;
                self.panel_wheel(delta);
                Some(0)
            }
            _ => None,
        }
    }

    // ------------------------------------------------------------------------------------
    // live window preview (DWM thumbnail) shown above the dashboard
    // ------------------------------------------------------------------------------------
    fn drop_preview_thumb(&mut self) {
        if self.preview.thumb != 0 {
            unsafe {
                DwmUnregisterThumbnail(self.preview.thumb);
            }
            self.preview.thumb = 0;
        }
    }

    fn hide_preview(&mut self) {
        self.drop_preview_thumb();
        self.panel.preview_idx = None;
        if self.preview.visible {
            unsafe {
                ShowWindow(self.preview.hwnd, SW_HIDE);
            }
            self.preview.visible = false;
        }
    }

    fn show_preview(&mut self, idx: usize) {
        let w = match self.panel.wins.get(idx) {
            Some(w) => w.clone(),
            None => return,
        };
        let s = self.s;
        let (px, py) = self.panel.final_pos;
        let tile = tile_rect(idx, self.panel.scroll);
        let anchor_x = px as f32 + (tile.0 + tile.2 / 2.0) * s;
        let avail_h = py as f32 / s - 14.0 - PV_HEAD - 2.0 * PV_PAD;
        let max_h = PV_MAX_H.min(avail_h);
        if max_h < 80.0 {
            self.hide_preview();
            return; // no room above the dashboard on this screen
        }
        let old_thumb = mem::replace(&mut self.preview.thumb, 0); // unregistered once the new one is shown
        let (mut tw, mut th) = (240.0f32, 135.0f32);
        let mut note = String::new();
        unsafe {
            if IsIconic(w.hwnd as HWND) != 0 {
                note = "Minimized".to_string();
            } else {
                let mut h: isize = 0;
                if DwmRegisterThumbnail(self.preview.hwnd, w.hwnd as HWND, &mut h) == 0 && h != 0 {
                    let mut size = SIZE { cx: 0, cy: 0 };
                    if DwmQueryThumbnailSourceSize(h, &mut size) == 0 && size.cx > 0 && size.cy > 0 {
                        self.preview.thumb = h;
                        self.preview.src = (size.cx, size.cy);
                        let (lw, lh) = (size.cx as f32 / s, size.cy as f32 / s);
                        let sc = (PV_MAX_W / lw).min(max_h / lh).min(1.5);
                        tw = (lw * sc).max(120.0);
                        th = (lh * sc).max(70.0);
                    } else {
                        DwmUnregisterThumbnail(h);
                    }
                }
                if self.preview.thumb == 0 {
                    note = "Preview unavailable".to_string();
                }
            }
        }
        let (wl, hl) = (tw + 2.0 * PV_PAD, th + PV_HEAD + 2.0 * PV_PAD);
        let (wp, hp) = (((wl * s).ceil() as i32).min(self.preview.surf.w), ((hl * s).ceil() as i32).min(self.preview.surf.h));
        let x = self.screen_clamp_x((anchor_x - wp as f32 / 2.0) as i32, wp);
        let y = py - hp - (8.0 * s) as i32;
        self.preview.w = wp;
        self.preview.h = hp;
        self.preview.box_l = (PV_PAD, PV_HEAD + PV_PAD, tw, th);
        {
            let icon = self.icons.get(&w.exe).map(|p| &p.0);
            draw_preview(&mut self.preview.cv, &mut self.fonts, wl, hl, &w.title, icon, &note);
        }
        self.preview.surf.upload(&self.preview.cv.pm);
        unsafe {
            SetWindowPos(self.preview.hwnd, HWND_TOPMOST, x, y, wp, hp, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            // paint right away so the resized window never shows an unpainted (black) strip
            let hdc = GetDC(self.preview.hwnd);
            if !hdc.is_null() {
                BitBlt(hdc, 0, 0, wp, hp, self.preview.surf.dc, 0, 0, SRCCOPY);
                ReleaseDC(self.preview.hwnd, hdc);
            }
            InvalidateRect(self.preview.hwnd, null(), 0);
            UpdateWindow(self.preview.hwnd);
        }
        self.preview.visible = true;
        self.panel.preview_idx = Some(idx);
        self.apply_preview_thumb();
        if old_thumb != 0 {
            unsafe {
                DwmUnregisterThumbnail(old_thumb);
                DwmFlush();
            }
        }
    }

    fn apply_preview_thumb(&mut self) {
        if self.preview.thumb == 0 {
            return;
        }
        let k = self.s;
        let (sw, sh) = (self.preview.src.0 as f32 / k, self.preview.src.1 as f32 / k);
        let (bx, by, bw, bh) = self.preview.box_l;
        let sc = (bw / sw).min(bh / sh);
        let (dw, dh) = (sw * sc, sh * sc);
        let (dx, dy) = (bx + (bw - dw) / 2.0, by + (bh - dh) / 2.0);
        unsafe {
            let mut props: DWM_THUMBNAIL_PROPERTIES = mem::zeroed();
            props.dwFlags = DWM_TNP_RECTDESTINATION | DWM_TNP_OPACITY | DWM_TNP_VISIBLE | DWM_TNP_SOURCECLIENTAREAONLY;
            props.rcDestination = RECT { left: (dx * k) as i32, top: (dy * k) as i32, right: ((dx + dw) * k) as i32, bottom: ((dy + dh) * k) as i32 };
            props.opacity = 255;
            props.fVisible = 1;
            props.fSourceClientAreaOnly = 0;
            DwmUpdateThumbnailProperties(self.preview.thumb, &props);
        }
    }

    fn preview_msg(&mut self, msg: u32) -> Option<LRESULT> {
        match msg {
            WM_NCHITTEST => Some(HTTRANSPARENT as LRESULT), // the preview never takes the mouse
            WM_ERASEBKGND => Some(1),
            WM_PAINT => unsafe {
                let mut ps: PAINTSTRUCT = mem::zeroed();
                let hdc = BeginPaint(self.preview.hwnd, &mut ps);
                BitBlt(hdc, 0, 0, self.preview.w, self.preview.h, self.preview.surf.dc, 0, 0, SRCCOPY);
                EndPaint(self.preview.hwnd, &ps);
                Some(0)
            },
            _ => None,
        }
    }

    // ------------------------------------------------------------------------------------
    // dispatch / shutdown
    // ------------------------------------------------------------------------------------
    fn handle(&mut self, hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Option<LRESULT> {
        // with the global hook active it owns all mouse input; ignore window-level mouse messages
        let is_mouse = (0x0200..=0x020E).contains(&msg) || msg == WM_MOUSELEAVE; // WM_MOUSEFIRST..=WM_MOUSELAST
        if is_mouse && !self.mouse_hook.is_null() && hwnd != self.preview.hwnd {
            return Some(0);
        }
        if hwnd == self.pill.hwnd {
            self.pill_msg(msg, wp, lp)
        } else if hwnd == self.popup.hwnd {
            self.popup_msg(msg, lp)
        } else if hwnd == self.quit.hwnd {
            self.quit_msg(msg, lp)
        } else if hwnd == self.dock.hwnd {
            self.dock_msg(msg, wp)
        } else if hwnd == self.panel.hwnd {
            self.panel_msg(msg, wp, lp)
        } else if hwnd == self.preview.hwnd {
            self.preview_msg(msg)
        } else {
            None
        }
    }

    fn shutdown(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        log("shutting down");
        self.hide_preview();
        unsafe {
            for id in [ID_TICK, ID_TOP, ID_TOP2] {
                KillTimer(self.pill.hwnd, id);
            }
            UnregisterHotKey(self.pill.hwnd, HOTKEY_ID);
            if !self.event_hook.is_null() {
                UnhookWinEvent(self.event_hook);
                self.event_hook = null_mut();
            }
            if !self.mouse_hook.is_null() {
                PostThreadMessageW(HOOK_THREAD_ID.load(Ordering::Relaxed), WM_QUIT, 0, 0); // thread unhooks itself
                self.mouse_hook = null_mut();
            }
            for h in [self.pill.hwnd, self.popup.hwnd, self.quit.hwnd, self.dock.hwnd, self.panel.hwnd, self.preview.hwnd] {
                ShowWindow(h, SW_HIDE);
                SetWindowLongPtrW(h, GWLP_HWNDPARENT, 0);
            }
        }
        self.audio.stop();
        self.media.stop();
    }
}

// ============================================================================
// SETTINGS (live changes from the dashboard's Settings tab)
// ============================================================================
impl App {
    /// Rainbow phase 0..1 (moves with time; the speed is a setting).
    fn pill_enabled(&self) -> bool {
        self.settings.v[S_PILL_ON] == 1
    }

    /// Hide the taskbar pill (setting turned off) and reset it so it starts clean when switched on again.
    fn hide_pill(&mut self) {
        self.close_media_popup();
        self.close_quit_popup();
        if self.pill.visible {
            unsafe {
                ShowWindow(self.pill.hwnd, SW_HIDE);
            }
            self.pill.visible = false;
        }
        clear_hit_rect(T_PILL);
        self.pill.bars_visible = false;
        self.pill.peeking = false;
        self.pill.peek_until = 0.0;
        self.pill.paint_vis = false;
        self.pill.text.clear();
        self.pill.paint_text.clear();
        self.pill.animating = false;
        self.pill.w_cur = 24.0;
        self.pill.anim_from = 24.0;
        self.pill.anim_to = 24.0;
        self.pill.anim_end = 24.0;
        self.pill.base_key = None;
        self.pill.shown_geom = None;
        self.pill.live = false;
        self.pill.prev_live = false;
        self.pill.display = [0.0; NUM_BARS];
        self.pill.peaks = [0.0; NUM_BARS];
    }

    fn vis_hue(&self) -> f32 {
        ((now_s() * 0.03 * self.settings.v[S_RGB_SPEED] as f64) % 1.0) as f32
    }

    fn pill_vis_paint(&self) -> VisPaint {
        VisPaint { c1: self.accent, c2: self.accent2, rgb: self.settings.v[S_RGB] == 1, hue: self.vis_hue() }
    }

    fn dash_vis_paint(&self) -> VisPaint {
        VisPaint { c1: self.dash_accent, c2: self.dash_accent2, rgb: self.settings.v[S_RGB] == 1, hue: self.vis_hue() }
    }

    fn ring_cfg(&self) -> RingCfg {
        RingCfg::from(&self.settings)
    }

    /// Change one setting and refresh everything that shows it. `save` writes the ini file.
    fn set_setting(&mut self, id: usize, v: i32, save: bool) {
        if self.settings.v[id] == v {
            return;
        }
        self.settings.v[id] = v;
        self.settings.clamp();
        set_audio_params(&self.settings);
        let (a1, a2, d1, d2) = theme_colors(&self.settings, self.win_accent);
        self.accent = a1;
        self.accent2 = a2;
        self.dash_accent = d1;
        self.dash_accent2 = d2;
        let (r, f) = smooth_rates(self.settings.v[S_SMOOTH], vis_fps());
        self.pill.rise = r;
        self.pill.fall = f;
        let (r, f) = smooth_rates(self.settings.v[S_SMOOTH], vis_fps());
        self.panel.rise = r;
        self.panel.fall = f;
        if id == S_FPS {
            self.pill.fast_ms = (1000 / vis_fps()).max(1);
            self.panel.frame_ms = 0; // the panel retargets its timer on the next frame
        }
        if id == S_STARTUP {
            set_startup(self.settings.v[S_STARTUP] == 1);
        }
        if id == S_PILL_ON {
            if self.pill_enabled() {
                self.pill_keep_on_top(); // shows it again
            } else {
                self.hide_pill();
            }
            self.pill_update(); // starts or stops the pill's timer
            self.media_demand_sync();
        }
        if self.pill_enabled() {
            self.pill.base_key = None; // force a full pill repaint
            self.pill_paint();
        }
        if self.popup.visible {
            self.popup_draw(true);
        }
        if self.dock.visible {
            self.render_dock();
        }
        if self.panel.visible {
            self.panel.ring_sig = None;
            self.render_panel_full();
            self.panel_present();
        }
        if save {
            self.settings.save();
        }
    }

    fn slider_to(&mut self, ci: usize, x: f32) {
        let c = &CTLS[ci];
        if let Kind::Slider { min, max, step } = c.kind {
            if let Some(row) = settings_rows().into_iter().find(|r| r.ctl == Some(ci)) {
                let x0 = row.x + row.w - 190.0;
                let frac = ((x - x0) / SLIDER_LEN).clamp(0.0, 1.0);
                let raw = min as f32 + (max - min) as f32 * frac;
                let v = ((((raw - min as f32) / step as f32).round() as i32) * step + min).clamp(min, max);
                self.set_setting(c.id, v, false);
            }
        }
    }

    fn ly_animating(&self) -> bool {
        self.panel.tab == 1 && ly_on() && self.media.state().playing
    }

    /// Lyrics button: on the Dashboard tab it jumps to the Media tab with lyrics on; there it toggles them.
    fn ly_click(&mut self) {
        if self.panel.tab == 0 {
            LY_ON.store(true, Ordering::Relaxed);
            ly_reset();
            self.panel.ly_scroll = 0.0;
            self.panel.ly_manual = 0.0;
            self.panel.ly_sig = None;
            self.set_tab(1);
        } else {
            let on = !ly_on();
            LY_ON.store(on, Ordering::Relaxed);
            if on {
                ly_reset();
            }
            self.panel.ly_scroll = 0.0;
            self.panel.ly_manual = 0.0;
            self.panel.ly_sig = None;
            self.render_panel_full();
            self.panel_present();
        }
    }

    /// Draws the lyric lines when something changed (a new line, scrolling, new lyrics); returns the pixel rectangle touched.
    fn ly_step(&mut self, force: bool) -> Option<(i32, i32, i32, i32)> {
        if self.panel.tab != 1 || !ly_on() || self.panel.state != PState::Open || !self.panel.intro_done {
            return None;
        }
        let st = self.media.state();
        let (status, lines) = ly_snapshot();
        let mut pos = st.position;
        if st.playing && st.duration > 0.0 {
            pos += st.pos_at.elapsed().as_secs_f64() * st.rate;
        }
        let target = match status {
            LyStatus::Synced => (lines.partition_point(|l| l.t <= pos + 0.15) as i32 - 1).max(0) as f32,
            LyStatus::Plain => self.panel.ly_manual,
            _ => 0.0,
        };
        let now = Instant::now();
        let dt = now.duration_since(self.panel.ly_t).as_secs_f32().min(0.2);
        self.panel.ly_t = now;
        let diff = target - self.panel.ly_scroll;
        if diff.abs() > 6.0 || diff.abs() < 0.003 {
            self.panel.ly_scroll = target;
        } else {
            self.panel.ly_scroll += diff * (1.0 - (-dt * 9.0).exp());
        }
        let sig = ((self.panel.ly_scroll * 200.0) as i32, LY_VER.load(Ordering::Relaxed), status as u8);
        if !force && self.panel.ly_sig == Some(sig) {
            return None;
        }
        self.panel.ly_sig = Some(sig);
        let region = ly_region();
        let s = self.s;
        let rect = (((region.0 * s) as i32) - 2, ((region.1 * s) as i32) - 2, (((region.0 + region.2) * s) as i32) + 2, (((region.1 + region.3) * s) as i32) + 2);
        let snap = self.panel.snapshot.as_ref()?;
        copy_region(&mut self.panel.cv.pm, snap, rect.0, rect.1, rect.2, rect.3);
        draw_lyrics(&mut self.panel.cv, &mut self.fonts, region, status, &lines, self.panel.ly_scroll, self.dash_accent);
        Some(rect)
    }

    fn bt_redraw(&mut self) {
        self.render_panel_full();
        self.panel_present();
    }

    /// Opens or closes the full Bluetooth view (the widgets slide in again).
    fn bt_set_view(&mut self, open: bool) {
        BT_OPEN.store(open, Ordering::Relaxed);
        self.panel.bt_menu = None;
        self.panel.bt_scroll = 0;
        self.panel.bt_confirm = false;
        if open {
            bt_refresh();
        }
        BT_PARTIAL.store(true, Ordering::Relaxed); // the profile card stays put; only the right side slides
        self.panel.opened_at = Instant::now();
        self.panel.intro_done = false;
        self.bt_redraw();
        unsafe {
            SetTimer(self.panel.hwnd, ID_ANIM, 16, None); // drives the slide-in until it finishes
        }
    }

    fn bt_toggle_radio(&mut self) {
        let st = bt_snapshot();
        if let Some(on) = st.radio {
            if st.busy == 0 {
                bt_job(BtJob::Radio(!on));
            }
        }
        self.bt_redraw();
    }

    fn bt_chip_down(&mut self, x: f32, y: f32) {
        if in_rect(bt_chip_toggle_rect(), x, y) {
            self.bt_toggle_radio();
        } else {
            self.bt_set_view(true);
        }
    }

    fn bt_down(&mut self, x: f32, y: f32) {
        let st = bt_snapshot();
        let scroll = self.panel.bt_scroll;
        let shown = st.devs.len().saturating_sub(scroll).min(BT_ROWS);
        let was = self.panel.bt_menu;
        // the dropdown floats above the rows, so it gets the click first
        if let Some(v) = was.filter(|&v| v < shown) {
            let d = st.devs[scroll + v].clone();
            for k in 0..3 {
                if !in_rect(bt_menu_item_rect(v, k), x, y) {
                    continue;
                }
                match k {
                    0 => {
                        if st.busy == 0 {
                            bt_job(if d.connected { BtJob::Disconnect(d.addr) } else { BtJob::Connect(d.addr) });
                        }
                        self.panel.bt_menu = None;
                    }
                    1 => {
                        self.panel.bt_menu = None;
                        bt_prompt_rename(d.addr, d.name.clone());
                        self.close_panel(); // the input box opens on top of everything
                        return;
                    }
                    _ => {
                        if self.panel.bt_confirm {
                            if st.busy == 0 {
                                bt_job(BtJob::Remove(d.addr));
                            }
                            self.panel.bt_menu = None;
                            self.panel.bt_confirm = false;
                        } else {
                            self.panel.bt_confirm = true;
                        }
                    }
                }
                self.bt_redraw();
                return;
            }
            if in_rect(bt_menu_rect(v), x, y) {
                return;
            }
        }
        self.panel.bt_menu = None;
        self.panel.bt_confirm = false;
        if in_rect(bt_back_rect(), x, y) {
            self.bt_set_view(false);
            return;
        }
        if in_rect(bt_refresh_rect(), x, y) {
            bt_refresh();
        } else if in_rect(bt_gear_rect(), x, y) {
            bt_open_windows_settings();
        } else if in_rect(bt_toggle_rect(), x, y) {
            self.bt_toggle_radio();
            return;
        } else if st.radio == Some(true) {
            for v in 0..shown {
                let d = &st.devs[scroll + v];
                if in_rect(bt_act_rect(v), x, y) {
                    if st.busy == 0 {
                        bt_job(if d.connected { BtJob::Disconnect(d.addr) } else { BtJob::Connect(d.addr) });
                    }
                    break;
                }
                if in_rect(bt_more_rect(v), x, y) || in_rect(bt_row_rect(v), x, y) {
                    self.panel.bt_menu = if was == Some(v) { None } else { Some(v) };
                    break;
                }
            }
        }
        self.bt_redraw();
    }

    fn settings_down(&mut self, x: f32, y: f32) {
        if in_rect(set_reset_rect(), x, y) {
            log("settings reset to defaults");
            for id in 0..NSET {
                self.set_setting(id, S_DEFAULT[id], false);
            }
            self.settings.save();
            return;
        }
        if in_rect(set_quit_rect(), x, y) {
            log("quit requested from the settings tab");
            unsafe {
                PostQuitMessage(0);
            }
            return;
        }
        for i in 0..THEMES.len() {
            let (cx, cy, r) = swatch_pos(i);
            if (x - cx).hypot(y - cy) <= r + 4.0 {
                self.set_setting(S_THEME, i as i32, true);
                return;
            }
        }
        for row in settings_rows() {
            let ci = match row.ctl {
                Some(ci) => ci,
                None => continue,
            };
            let c = &CTLS[ci];
            if !in_rect(ctl_widget_rect(&row, c.kind), x, y) {
                continue;
            }
            match c.kind {
                Kind::Slider { .. } => {
                    self.panel.drag_ctl = Some(ci);
                    self.slider_to(ci, x);
                }
                Kind::Toggle => {
                    let v = 1 - self.settings.v[c.id];
                    self.set_setting(c.id, v, true);
                }
                Kind::Choice(opts) => {
                    let v = (self.settings.v[c.id] + 1) % opts.len() as i32;
                    self.set_setting(c.id, v, true);
                }
            }
            return;
        }
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }

    let handled = APP.with(|cell| match cell.try_borrow_mut() {
        Ok(mut g) => g.as_mut().and_then(|app| app.handle(hwnd, msg, wp, lp)),
        Err(_) => None,
    });

    match handled {
        Some(r) => r,
        None => DefWindowProcW(hwnd, msg, wp, lp),
    }
}

// ============================================================================
// STARTUP
// ============================================================================
unsafe fn create_overlay(cls: *const u16, hinst: HINSTANCE, layered: bool, w: i32, h: i32) -> HWND {
    let mut ex = WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
    if layered {
        ex |= WS_EX_LAYERED;
    }
    CreateWindowExW(ex, cls, null(), WS_POPUP, 0, 0, w, h, null_mut(), null_mut(), hinst, null())
}

fn build_app() -> Result<App, String> {
    unsafe {
        SetProcessDPIAware();
        let s = (GetDpiForSystem() as f32 / 96.0).max(1.0);
        let hinst = GetModuleHandleW(null());
        let cls = wide("TaskbarMediaRs");
        let mut wc: WNDCLASSW = mem::zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst;
        wc.lpszClassName = cls.as_ptr();
        wc.hCursor = LoadCursorW(null_mut(), IDC_ARROW);
        if RegisterClassW(&wc) == 0 {
            return Err(format!("RegisterClassW failed (error {})", GetLastError()));
        }
        let (scr_w, scr_h) = (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN));
        let fonts = Fonts::load()?;
        let logo = Logo::load(s);
        let ceil = |v: f32| (v * s).ceil() as i32;

        let (pill_w, pill_h) = (ceil(340.0), ceil(80.0));
        let (pop_w, pop_h) = (ceil(POPUP_W), ceil(POPUP_H));
        let (q_w, q_h) = (ceil(QUIT_W), ceil(QUIT_H));
        let (dock_w, dock_h) = (ceil(DASH_HOT_W), ceil(DOCK_H));
        let (pan_w, pan_h) = (ceil(PANEL_W), ceil(PANEL_H));
        let (pv_w, pv_h) = (ceil(PV_MAX_W + 2.0 * PV_PAD), ceil(PV_MAX_H + PV_HEAD + 2.0 * PV_PAD));

        let h_pill = create_overlay(cls.as_ptr(), hinst, true, pill_w, pill_h);
        let h_pop = create_overlay(cls.as_ptr(), hinst, true, pop_w, pop_h);
        let h_quit = create_overlay(cls.as_ptr(), hinst, true, q_w, q_h);
        let h_dock = create_overlay(cls.as_ptr(), hinst, true, dock_w, dock_h);
        let h_panel = create_overlay(cls.as_ptr(), hinst, true, pan_w, pan_h);
        let h_prev = create_overlay(cls.as_ptr(), hinst, false, pv_w, pv_h);
        for h in [h_pill, h_pop, h_quit, h_dock, h_panel, h_prev] {
            if h.is_null() {
                return Err(format!("CreateWindowExW failed (error {})", GetLastError()));
            }
        }

        let settings = Settings::load();
        set_audio_params(&settings);
        if settings.v[S_STARTUP] == 1 {
            set_startup(true); // keeps the Run entry pointing at the current exe
        }
        let win_accent = windows_accent();
        let (accent, accent2, dash_accent, dash_accent2) = theme_colors(&settings, win_accent);
        let k = settings.v[S_SMOOTH] as f32 / 100.0;
        let r = 60.0 / vis_fps().max(1) as f32;
        let pill_r = 60.0 / vis_fps().max(1) as f32;
        let long_ago = now_s() - 1.0e9;
        let past = Instant::now().checked_sub(Duration::from_secs(10)).unwrap_or_else(Instant::now);

        let weather = Arc::new(Mutex::new(WeatherShared { data: None, ver: 0, failed: false, busy: false, next: Instant::now() }));
        let avatar = Arc::new(Mutex::new(AvatarShared { thumb: None, done: false }));
        spawn_avatar(avatar.clone());

        Ok(App {
            s,
            scr_w,
            scr_h,
            accent,
            accent2,
            dash_accent,
            dash_accent2,
            win_accent,
            settings,
            fonts,
            logo,
            media: spawn_media(),
            audio: spawn_audio(),
            pill: PillWin {
                hwnd: h_pill,
                surf: Surface::new(pill_w, pill_h),
                cv: Canvas::new(pill_w, pill_h, s),
                visible: false,
                w_cur: 24.0,
                anim_from: 24.0,
                anim_to: 24.0,
                anim_end: -1.0,
                anim_t0: Instant::now(),
                animating: false,
                pill_h: 32.0,
                anchored: false,
                anchor_x: 0.0,
                base_y: 0.0,
                last_pos: None,
                display: [0.0; NUM_BARS],
                bars_visible: false,
                peeking: false,
                peek_until: 0.0,
                text: String::new(),
                shown_text: String::new(),
                text_w: 0.0,
                paint_text: String::new(),
                paint_vis: false,
                media_text: String::new(),
                base: Canvas::new(pill_w, pill_h, s).pm,
                base_key: None,
                bar_steps: [0; NUM_BARS],
                shown_geom: None,
                last_active: long_ago,
                vu: 0.0,
                live: false,
                prev_live: false,
                st: MediaState::empty(),
                st_t: -1.0,
                popup_t: 0.0,
                tick_ms: IDLE_TICK_MS,
                fast_ms: (1000 / vis_fps().max(1)).max(1),
                // per-tick smoothing, rescaled so vis_fps() can be lowered without slowing the bars
                rise: 1.0 - (0.7 * k).powf(pill_r),
                fall: (0.70 + 0.30 * k).powf(pill_r),
                step_at: Instant::now(),
                stall_logged: -1.0e9,
                peaks: [0.0; NUM_BARS],
                peak_steps: [0; NUM_BARS],
                hue_q: 0,
            },
            popup: PopupWin {
                hwnd: h_pop,
                surf: Surface::new(pop_w, pop_h),
                cv: Canvas::new(pop_w, pop_h, s),
                visible: false,
                closed_at: long_ago,
                hover: 0,
                tracking: false,
                sig: None,
                thumb_key: usize::MAX,
                thumb_pm: None,
                pos: (0, 0),
                w: pop_w,
                h: pop_h,
                seek_drag: false,
                seek_frac: 0.0,
                prog_hover: false,
            },
            quit: QuitWin {
                hwnd: h_quit,
                surf: Surface::new(q_w, q_h),
                cv: Canvas::new(q_w, q_h, s),
                visible: false,
                closed_at: long_ago,
                hover: false,
                tracking: false,
                pos: (0, 0),
                w: q_w,
                h: q_h,
            },
            dock: DockWin {
                hwnd: h_dock,
                surf: Surface::new(dock_w, dock_h),
                cv: Canvas::new(dock_w, dock_h, s),
                x: (scr_w - dock_w) / 2,
                y: scr_h - dock_h,
                w: dock_w,
                h: dock_h,
                visible: false,
                tracking: false,
                dwell: None,
                progress: 0.0,
                logged_move: false,
            },
            panel: PanelWin {
                hwnd: h_panel,
                surf: Surface::new(pan_w, pan_h),
                cv: Canvas::new(pan_w, pan_h, s),
                state: PState::Hidden,
                t0: Instant::now(),
                final_pos: (0, 0),
                cur: (0, 0, 0),
                visible: false,
                tab: 0,
                cal_y: 2026,
                cal_m: 1,
                last_sec: 99,
                closed_at: long_ago,
                drag_y0: None,
                tracking: false,
                fg_at_open: null_mut(),
                display: [0.0; NUM_BARS],
                peaks: [0.0; NUM_BARS],
                drag_ctl: None,
                live: false,
                frame_ms: 1000 / vis_fps().max(1),
                rise: 1.0 - (0.7 * k).powf(r),
                fall: (0.70 + 0.30 * k).powf(r),
                snapshot: None,
                layers: None,
                last_timeline: (0.0, 0.0),
                ring_sig: None,
                avatar_pm: None,
                avatar_loaded: false,
                art_small: None,
                art_big: None,
                art_key: usize::MAX,
                bg_from: [[56, 189, 248, 255], [168, 85, 247, 255]],
                bg_to: [[56, 189, 248, 255], [168, 85, 247, 255]],
                bg_t0: Instant::now(),
                bg_ready: false,
                ly_scroll: 0.0,
                ly_t: Instant::now(),
                ly_ver: 0,
                ly_sig: None,
                ly_manual: 0.0,
                wins: Vec::new(),
                win_hover: None,
                scroll: 0.0,
                btn_hover: 0,
                pending: None,
                preview_idx: None,
                media_sig: (String::new(), String::new(), false, 0),
                weather_sig: (0, false),
                bt_menu: None,
                bt_scroll: 0,
                bt_confirm: false,
                bt_ver: 0,
                bt_poll_at: None,
                tick_n: 0,
                seek_drag: false,
                seek_frac: 0.0,
                prog_hover: false,
                opened_at: Instant::now(),
                intro_done: true,
                close_y0: 0,
                close_a0: 1.0,
                step_at: Instant::now(),
            },
            preview: PreviewWin {
                hwnd: h_prev,
                surf: Surface::new(pv_w, pv_h),
                cv: Canvas::new(pv_w, pv_h, s),
                visible: false,
                thumb: 0,
                src: (0, 0),
                w: pv_w,
                h: pv_h,
                box_l: (0.0, 0.0, 0.0, 0.0),
            },
            cpu: CpuMeter::new(),
            stats: Stats { t: past, ram: (0.0, 0.0, 0.0), cpu: 0.0, uptime: String::new() },
            weather,
            avatar,
            user: std::env::var("USERNAME").unwrap_or_else(|_| "User".to_string()),
            host: std::env::var("COMPUTERNAME").unwrap_or_default(),
            icons: HashMap::new(),
            mouse_hook: null_mut(),
            event_hook: null_mut(),
            closing: false,
        })
    }
}

fn main() {
    START.get_or_init(Instant::now);
    init_log();
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("panic: {}", info);
        log(&msg);
        message_box("Taskbar Media - crashed", &msg);
    }));
    log("=== taskbar media (rust) starting ===");

    unsafe {
        // single instance
        let name = wide("Local\\TaskbarMediaRs.Single");
        let _mutex = CreateMutexW(null(), 0, name.as_ptr());
        if GetLastError() == ERROR_ALREADY_EXISTS {
            log("already running - exiting");
            return;
        }
        SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
        // ask Windows not to slow this background process down (EcoQoS); ignored where unsupported
        let throttle = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            StateMask: 0,
        };
        SetProcessInformation(
            GetCurrentProcess(),
            ProcessPowerThrottling,
            &throttle as *const PROCESS_POWER_THROTTLING_STATE as *const c_void,
            mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        );
    }

    let app = match build_app() {
        Ok(a) => a,
        Err(e) => {
            log(&format!("startup failed: {}", e));
            message_box("Taskbar Media", &e);
            return;
        }
    };
    APP.with(|c| {
        *c.borrow_mut() = Some(app);
    });
    APP.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(a) = g.as_mut() {
                a.start();
            }
        }
    });

    unsafe {
        let mut msg: MSG = mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    APP.with(|c| {
        if let Ok(mut g) = c.try_borrow_mut() {
            if let Some(a) = g.as_mut() {
                a.shutdown();
            }
        }
    });
    log("exited cleanly");
}


/// Adds or removes the Run-at-login entry for the current user (HKCU, no admin needed).
fn set_startup(on: bool) {
    use std::os::windows::process::CommandExt;
    let key = "HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run";
    let exe = std::env::current_exe().ok().map(|p| format!("{q}{}{q}", p.display(), q = '"'));
    std::thread::spawn(move || {
        let mut cmd = std::process::Command::new("reg");
        match (on, exe) {
            (true, Some(exe)) => cmd.args(["add", key, "/v", "TaskbarMedia", "/t", "REG_SZ", "/d", exe.as_str(), "/f"]),
            _ => cmd.args(["delete", key, "/v", "TaskbarMedia", "/f"]),
        };
        let _ = cmd.creation_flags(0x0800_0000).output();
    });
}
