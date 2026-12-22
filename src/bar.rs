//! Native floating desktop control bar (`--bar`) driven by `eframe` / `egui`.
//! Drives Freefall's native Rust WebRTC pipeline and desktop click-through overlay
//! directly, without requiring Chrome.
use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontId, Frame, Key, Layout, Margin, Pos2, RichText,
    ScrollArea, Sense, Stroke, StrokeKind, TextEdit, Vec2, ViewportBuilder, ViewportCommand,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::NamedTempFile;
use tokio::{runtime::Handle, sync::mpsc};
use tokio_util::sync::CancellationToken;

use crate::{
    actions::{Action, Actions},
    audio_devices::{
        AudioDevice, AudioDeviceList, enumerate_devices, normalize_device_name, selection_display,
    },
    auth::{self, AccountSummary, AuthSource, AuthStatus, SignInMethod, SignInProgress},
    backend::{
        Backend,
        capture::{Compositor, WindowsMonitorInfo, current_compositor},
    },
    brand,
    config::{
        ConfigFile, PLANNER_INTERVAL, PlannerConfig, REASONING_EFFORTS, ReviewChange,
        WakeWordSetting, WakeWordTable, default_state_dir, display_path, format_argv, parse_argv,
        resolve_load_path,
    },
    demo,
    ink::Tone,
    options::{BarTheme, IosView, Mode, Monitors, Options, PortalInputMode, Transport, WakeConfig},
    protocol::{ProbeReport, ProbeSeverity, Screen, Trace},
    renderer::Renderer,
    session::{ConfirmRequest, ConnectionState, ControlCommand, PlannerStatus, SessionEvent},
    single_instance::{self, AcquireOutcome},
    tray::{TrayCommand, TrayHandle, TrayState},
    update::{
        self, AUTO_CHECK_INITIAL_DELAY, AUTO_CHECK_INTERVAL, ApplyOutcome, CURRENT_VERSION,
        InstallKind, RELEASES_PAGE_URL, ReleaseInfo, UpdateCheckOutcome, UpdateProgress,
    },
    wake::{Chime, WakeEvent, WakeHandle, WakeKind, WakePhase, play_chime},
};

mod glass;

mod accounts;
mod planner;
#[cfg(any(windows, test))]
mod windows_drag;
#[cfg(target_os = "linux")]
mod x11;

pub const DOUBLE_ESCAPE_WINDOW: Duration = Duration::from_millis(800);
pub const BAR_STATE_FILE_NAME: &str = "bar-state.json";
const BAR_WIDTH_COLLAPSED: f32 = 480.0;
const BAR_WIDTH_COMPACT: f32 = 338.0;
const BAR_HEIGHT_INITIAL: f32 = 64.0;
const PANEL_RADIUS: u8 = 22;
const PILL_RADIUS: u8 = 26;
const SUBTAB_HEIGHT: f32 = 28.0;
const RESIZE_RETRY_DELAY: Duration = Duration::from_millis(200);
const MAX_RESIZE_RETRIES: u8 = 5;
const ROW_LABEL_WIDTH: f32 = 104.0;
const LOG_HEIGHT: f32 = 132.0;
const CONTEXT_HEIGHT: f32 = 112.0;
const SETTINGS_HEIGHT: f32 = 300.0;
const SETTINGS_DEBOUNCE: Duration = Duration::from_millis(250);
const COPY_FEEDBACK_DURATION: Duration = Duration::from_secs(2);

fn system_audio_supported(mode: Mode) -> bool {
    (cfg!(target_os = "linux") && mode == Mode::Linux) || (cfg!(windows) && mode == Mode::Windows)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextPreset {
    pub label: &'static str,
    pub instruction: &'static str,
}

pub const CONTEXT_PRESETS: &[ContextPreset] = &[
    ContextPreset {
        label: "Read-only / ink only",
        instruction: "Read-only mode: do not click, type, or press keys — only use ink annotations and text1 replies.",
    },
    ContextPreset {
        label: "Ask before submitting",
        instruction: "Ask for confirmation before submitting forms, sending messages, or making destructive changes.",
    },
    ContextPreset {
        label: "Brief replies",
        instruction: "Keep replies very brief and concise.",
    },
];

const POSITION_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// Saved outer window top-left position of the floating bar (logical points).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct BarPosition {
    pub x: f32,
    pub y: f32,
}

/// Ephemeral bar UI state stored under `$XDG_STATE_HOME/freefall/` (or `%LOCALAPPDATA%\freefall\`)
/// so window movement never churns `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BarWindowState {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<BarPosition>,
}

impl BarWindowState {
    pub fn load_from_path(path: &Path) -> Option<Self> {
        let raw = std::fs::read_to_string(path).ok()?;
        let parsed: Self = serde_json::from_str(&raw).ok()?;
        if let Some(pos) = parsed.position
            && (!pos.x.is_finite() || !pos.y.is_finite())
        {
            return Some(Self { position: None });
        }
        Some(parsed)
    }

    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let mut rendered =
            serde_json::to_string_pretty(self).context("Serializing bar window state")?;
        rendered.push('\n');
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Creating state directory {}", parent.display()))?;
        let mut temp = NamedTempFile::new_in(parent)
            .with_context(|| format!("Creating temporary state file in {}", parent.display()))?;
        temp.write_all(rendered.as_bytes())
            .with_context(|| format!("Writing {}", path.display()))?;
        temp.as_file()
            .sync_all()
            .with_context(|| format!("Syncing {}", path.display()))?;
        temp.persist(path)
            .map_err(|e| e.error)
            .with_context(|| format!("Replacing {}", path.display()))?;
        Ok(())
    }
}

pub fn bar_state_path() -> Option<PathBuf> {
    default_state_dir().map(|dir| dir.join(BAR_STATE_FILE_NAME))
}

/// Visible monitor rectangle in logical points matching egui viewport coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl MonitorRect {
    pub fn is_valid(self) -> bool {
        self.x.is_finite()
            && self.y.is_finite()
            && self.width.is_finite()
            && self.height.is_finite()
            && self.width > 0.0
            && self.height > 0.0
    }
}

/// Validate and clamp a saved floating bar position against currently visible monitors.
///
/// - Returns `None` (OS default) when coordinates are non-finite, no monitors are known,
///   or the saved bar rectangle does not intersect any currently visible monitor (e.g. a
///   secondary monitor was disconnected).
/// - When the bar intersects one or more visible monitors, selects the monitor with the
///   largest overlap and clamps the position so the entire bar fits safely inside it.
pub fn clamp_bar_position(
    saved: BarPosition,
    bar_size: Vec2,
    monitors: &[MonitorRect],
) -> Option<Pos2> {
    if !saved.x.is_finite()
        || !saved.y.is_finite()
        || !bar_size.x.is_finite()
        || !bar_size.y.is_finite()
        || bar_size.x <= 0.0
        || bar_size.y <= 0.0
    {
        return None;
    }

    let bar_left = saved.x;
    let bar_top = saved.y;
    let bar_right = saved.x + bar_size.x;
    let bar_bottom = saved.y + bar_size.y;

    let mut best_monitor: Option<MonitorRect> = None;
    let mut best_area = 0.0f32;
    for &mon in monitors {
        if !mon.is_valid() {
            continue;
        }
        let mon_right = mon.x + mon.width;
        let mon_bottom = mon.y + mon.height;
        let overlap_w = (bar_right.min(mon_right) - bar_left.max(mon.x)).max(0.0);
        let overlap_h = (bar_bottom.min(mon_bottom) - bar_top.max(mon.y)).max(0.0);
        let area = overlap_w * overlap_h;
        if area > best_area {
            best_area = area;
            best_monitor = Some(mon);
        }
    }

    let mon = best_monitor?;
    let max_x = (mon.x + mon.width - bar_size.x).max(mon.x);
    let max_y = (mon.y + mon.height - bar_size.y).max(mon.y);
    Some(Pos2::new(
        saved.x.clamp(mon.x, max_x),
        saved.y.clamp(mon.y, max_y),
    ))
}

fn initial_window_level(x11: bool) -> egui::WindowLevel {
    if x11 {
        egui::WindowLevel::Normal
    } else {
        egui::WindowLevel::AlwaysOnTop
    }
}

fn is_x11_window_session() -> bool {
    cfg!(target_os = "linux") && !is_wayland_window_session()
}

#[cfg(target_os = "linux")]
fn supports_above() -> Result<bool> {
    use x11rb::{
        connection::Connection,
        protocol::xproto::{AtomEnum, ConnectionExt},
        rust_connection::RustConnection,
    };
    let (conn, index) = RustConnection::connect(None)?;
    let Some(screen) = conn.setup().roots.get(index) else {
        return Ok(false);
    };
    let root = screen.root;
    let supported = conn.intern_atom(true, b"_NET_SUPPORTED")?.reply()?.atom;
    let above = conn
        .intern_atom(true, b"_NET_WM_STATE_ABOVE")?
        .reply()?
        .atom;
    if supported == 0 || above == 0 {
        return Ok(false);
    }
    let props = conn
        .get_property(false, root, supported, AtomEnum::ATOM, 0, 4096)?
        .reply()?;
    Ok(props
        .value32()
        .is_some_and(|mut atoms| atoms.any(|a| a == above)))
}

fn is_wayland_window_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        if let Some(backend) = std::env::var_os("WINIT_UNIX_BACKEND")
            && backend.eq_ignore_ascii_case("x11")
        {
            return false;
        }
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

fn visible_monitor_rects() -> Vec<MonitorRect> {
    if is_wayland_window_session() {
        return Vec::new();
    }
    let Ok(monitors) = xcap::Monitor::all() else {
        return Vec::new();
    };
    monitors
        .into_iter()
        .filter_map(|m| {
            let x = m.x().ok()? as f32;
            let y = m.y().ok()? as f32;
            let width = m.width().ok()? as f32;
            let height = m.height().ok()? as f32;
            let rect = if cfg!(windows) {
                let raw_scale = m.scale_factor().unwrap_or(1.0);
                let scale = if raw_scale.is_finite() && raw_scale > 0.0 {
                    raw_scale
                } else {
                    1.0
                };
                MonitorRect {
                    x: x / scale,
                    y: y / scale,
                    width: width / scale,
                    height: height / scale,
                }
            } else {
                // On Linux X11, xcap already divides monitor coordinates and dimensions by scale_factor.
                MonitorRect {
                    x,
                    y,
                    width,
                    height,
                }
            };
            rect.is_valid().then_some(rect)
        })
        .collect()
}

/// Debounced tracker for persisting the floating bar's last outer position.
/// Safely ignores `None` outer rects (such as on Wayland or when minimized).
#[derive(Debug)]
struct PositionTracker {
    path: Option<PathBuf>,
    saved: Option<BarPosition>,
    pending: Option<BarPosition>,
    dirty_since: Option<Instant>,
}

impl PositionTracker {
    fn new(path: Option<PathBuf>, initial: Option<BarPosition>) -> Self {
        Self {
            path,
            saved: initial,
            pending: None,
            dirty_since: None,
        }
    }

    fn observe(&mut self, outer_rect: Option<egui::Rect>, now: Instant) {
        let Some(rect) = outer_rect else {
            return;
        };
        let pos = BarPosition {
            x: rect.min.x.round(),
            y: rect.min.y.round(),
        };
        if !pos.x.is_finite() || !pos.y.is_finite() {
            return;
        }
        let baseline = self.pending.or(self.saved);
        let moved = baseline
            .is_none_or(|prev| (prev.x - pos.x).abs() >= 1.0 || (prev.y - pos.y).abs() >= 1.0);
        if moved {
            self.pending = Some(pos);
            self.dirty_since = Some(now);
        }
    }

    fn should_flush(&self, now: Instant) -> bool {
        self.dirty_since
            .is_some_and(|t| now.saturating_duration_since(t) >= POSITION_SAVE_DEBOUNCE)
    }

    fn flush_now(&mut self) {
        self.dirty_since = None;
        let Some(pos) = self.pending.take() else {
            return;
        };
        if self.saved == Some(pos) {
            return;
        }
        if let Some(path) = &self.path {
            let state = BarWindowState {
                position: Some(pos),
            };
            if let Err(err) = state.save_to_path(path) {
                eprintln!("[BAR] Could not save window position: {err:#}");
                return;
            }
        }
        self.saved = Some(pos);
    }
}

fn expanded_bar_width(mode: Mode) -> f32 {
    if system_audio_supported(mode) {
        752.0
    } else {
        624.0
    }
}

fn sanitize_level(level: f32) -> f32 {
    if level.is_finite() {
        level.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

/// Smoothly interpolates live microphone levels for UI rendering and stops
/// scheduling animation frames as soon as the indicator settles.
#[derive(Clone, Debug, Default)]
pub struct MicLevelSmoother {
    displayed: f32,
    last_update: Option<Instant>,
}

impl MicLevelSmoother {
    const SNAP_EPSILON: f32 = 0.01;
    const ATTACK_TAU_SECS: f32 = 0.035;
    const RELEASE_TAU_SECS: f32 = 0.11;

    pub fn value(&self) -> f32 {
        self.displayed
    }

    pub fn reset(&mut self) {
        self.displayed = 0.0;
        self.last_update = None;
    }

    /// Advance the displayed level toward `target` at `now`.
    /// Returns `true` only while further animation frames are needed.
    pub fn step(&mut self, target: f32, now: Instant) -> bool {
        let target = sanitize_level(target);
        if (target - self.displayed).abs() < Self::SNAP_EPSILON {
            self.displayed = target;
            self.last_update = None;
            return false;
        }
        let dt = self
            .last_update
            .map(|prev| now.saturating_duration_since(prev).as_secs_f32())
            .unwrap_or(0.016)
            .clamp(0.0, 0.25);
        self.last_update = Some(now);
        let tau = if target > self.displayed {
            Self::ATTACK_TAU_SECS
        } else {
            Self::RELEASE_TAU_SECS
        };
        let alpha = 1.0 - (-dt / tau).exp();
        self.displayed += (target - self.displayed) * alpha;
        if (target - self.displayed).abs() < Self::SNAP_EPSILON {
            self.displayed = target;
            self.last_update = None;
            false
        } else {
            true
        }
    }
}

/// Detects two Escape presses within a short window (`Esc Esc` emergency stop).
#[derive(Clone, Debug)]
pub struct DoubleEscape {
    last_press: Option<Instant>,
    window: Duration,
}

impl Default for DoubleEscape {
    fn default() -> Self {
        Self::new()
    }
}

impl DoubleEscape {
    pub fn new() -> Self {
        Self::with_window(DOUBLE_ESCAPE_WINDOW)
    }

    pub fn with_window(window: Duration) -> Self {
        Self {
            last_press: None,
            window,
        }
    }

    /// Record an Escape press at `now`. Returns `true` when triggered by a second
    /// press within the window, resetting the detector.
    pub fn record(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_press
            && now.saturating_duration_since(prev) <= self.window
        {
            self.last_press = None;
            return true;
        }
        self.last_press = Some(now);
        false
    }

    /// True if a first Escape was pressed and the confirmation window is still open.
    pub fn armed_at(&self, now: Instant) -> bool {
        self.last_press
            .is_some_and(|prev| now.saturating_duration_since(prev) <= self.window)
    }

    pub fn reset(&mut self) {
        self.last_press = None;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Reply,
    Status,
    Warning,
    Error,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub kind: LogKind,
    pub text: String,
}

impl LogEntry {
    pub fn format_line(&self) -> String {
        match self.kind {
            LogKind::Reply => format!("[Reply] {}", self.text),
            LogKind::User => {
                if self.text.starts_with("You: ") {
                    self.text.clone()
                } else {
                    format!("You: {}", self.text)
                }
            }
            LogKind::Status => format!("[Status] {}", self.text),
            LogKind::Warning => format!("[Warn] {}", self.text),
            LogKind::Error => format!("[Error] {}", self.text),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogCopyFeedback {
    Entry(usize),
    All,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DiagnosticsState {
    pub running: bool,
    pub report: Option<ProbeReport>,
    pub show_details: bool,
    pub copied_at: Option<Instant>,
}

impl DiagnosticsState {
    pub fn copied_recently(&self, now: Instant) -> bool {
        self.copied_at
            .is_some_and(|at| now.saturating_duration_since(at) <= COPY_FEEDBACK_DURATION)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum BarAction {
    BarInput,
    Connect {
        prompt: Option<String>,
        mic: bool,
        system_audio: bool,
        overlay: bool,
        hyprland_bindings: bool,
        monitors: Monitors,
        session_context: Option<String>,
    },
    SendText(String),
    UpdateSessionContext(Option<String>),
    SetClearContextOnDisconnect(bool),
    InjectSessionContext(String),
    ConfirmResponse {
        command_id: String,
        approved: bool,
    },
    SetMic(bool),
    SetOverlayVisible(bool),
    Disconnect,
    EmergencyStop,
    SetWakeWord(bool),
    ApplyConfig(Box<ConfigFile>),
    PlannerReview(ReviewChange),
    RefreshAudioDevices,
    UpdatePrefs {
        system_audio: bool,
        overlay: bool,
        hyprland_bindings: bool,
        monitors: Monitors,
    },
    RefreshMonitors,
    TestOverlay {
        overlay: bool,
    },
    ClearOverlay,
    RunDiagnostics,
    StartSignIn(SignInMethod),
    CancelSignIn,
    SignOut,
    EditAccount(auth::AccountEdit),
    RefreshAuth,
    CheckForUpdates {
        manual: bool,
    },
    InstallUpdate {
        release: Box<ReleaseInfo>,
        install_kind: InstallKind,
    },
    Shutdown,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SettingsTab {
    #[default]
    General,
    Account,
    Audio,
    Wake,
    Actions,
    Planner,
    Diagnostics,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SignInUiState {
    #[default]
    Idle,
    Starting,
    BrowserPending {
        auth_url: String,
    },
    DeviceCode {
        user_code: String,
        verification_url: String,
    },
    Exchanging,
    Error(String),
}

impl SignInUiState {
    pub fn is_in_progress(&self) -> bool {
        matches!(
            self,
            Self::Starting
                | Self::BrowserPending { .. }
                | Self::DeviceCode { .. }
                | Self::Exchanging
        )
    }

    pub fn is_visible(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum UpdateUiState {
    #[default]
    Idle,
    Checking {
        manual: bool,
    },
    UpToDate {
        version: String,
    },
    Available {
        release: ReleaseInfo,
        install_kind: InstallKind,
        dismissed: bool,
    },
    Downloading {
        release: ReleaseInfo,
        install_kind: InstallKind,
        downloaded: u64,
        total: Option<u64>,
    },
    Verifying {
        release: ReleaseInfo,
        install_kind: InstallKind,
    },
    Installing {
        tag: String,
    },
    Error {
        message: String,
        release: Option<ReleaseInfo>,
        install_kind: Option<InstallKind>,
    },
}

impl UpdateUiState {
    pub fn has_available_update(&self) -> bool {
        matches!(
            self,
            Self::Available { .. }
                | Self::Downloading { .. }
                | Self::Verifying { .. }
                | Self::Installing { .. }
        )
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self,
            Self::Checking { .. }
                | Self::Downloading { .. }
                | Self::Verifying { .. }
                | Self::Installing { .. }
        )
    }

    pub fn show_banner(&self) -> bool {
        matches!(
            self,
            Self::Available {
                dismissed: false,
                ..
            } | Self::Downloading { .. }
                | Self::Verifying { .. }
                | Self::Installing { .. }
                | Self::Error {
                    release: Some(_),
                    ..
                }
        )
    }

    pub fn dismiss(&mut self) {
        match self {
            Self::Available { dismissed, .. } => *dismissed = true,
            Self::Error {
                release: Some(release),
                install_kind: Some(install_kind),
                ..
            } => {
                *self = Self::Available {
                    release: release.clone(),
                    install_kind: install_kind.clone(),
                    dismissed: true,
                };
            }
            Self::Error { .. } => *self = Self::Idle,
            _ => {}
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveStatus {
    Clean,
    Pending,
    Saved,
    Error(String),
}

/// Editable projection of `ConfigFile` for the `--bar` Settings panel.
/// Always reflects persistent config file values / built-in defaults, never one-shot CLI flags.
#[derive(Clone, Debug)]
pub struct SettingsEditor {
    pub path: Option<PathBuf>,
    pub loaded_from: Option<PathBuf>,
    base_config: ConfigFile,
    pub tab: SettingsTab,
    pub bar_theme: BarTheme,
    pub close_to_tray: bool,
    pub auto_update: bool,
    pub reasoning_effort: String,
    pub fps: f64,
    pub timeout_text: String,
    pub auto_connect: bool,
    pub overlay: bool,
    pub typewriter: Option<bool>,
    pub task_memory: bool,
    pub hyprland_bindings: bool,
    pub portal_input: PortalInputMode,
    pub ios_view: IosView,
    pub monitors: Monitors,
    pub context: String,
    pub mic: bool,
    pub mic_device: Option<String>,
    pub system_audio: bool,
    pub play_audio: bool,
    pub speaker_device: Option<String>,
    pub speak_labels: bool,
    pub wake_enabled: bool,
    pub wake_chimes: bool,
    pub wake_threshold: f32,
    pub wake_start_text: String,
    pub wake_stop_text: String,
    pub wake_model_dir: String,
    pub planner: PlannerConfig,
    pub(crate) actions: Actions,
    pub editing_action: Option<String>,
    pub action_name: String,
    pub action_description: String,
    pub action_argv: String,
    pub action_error: Option<String>,
    pub dirty_since: Option<Instant>,
    pub status: SaveStatus,
}

impl SettingsEditor {
    pub fn from_options(opts: &Options) -> Self {
        Self::from_config(
            &opts.loaded_config,
            opts.loaded_config_path.clone(),
            opts.save_config_path().ok(),
            SettingsTab::General,
        )
    }

    fn from_config(
        cfg: &ConfigFile,
        source: Option<PathBuf>,
        path: Option<PathBuf>,
        tab: SettingsTab,
    ) -> Self {
        let wake = cfg.resolved_wake_config();
        Self {
            path,
            tab,
            loaded_from: source,
            base_config: cfg.clone(),
            bar_theme: cfg.bar_theme.unwrap_or_default(),
            close_to_tray: cfg.close_to_tray.unwrap_or(false),
            auto_update: cfg
                .auto_update
                .unwrap_or(crate::config::DEFAULT_AUTO_UPDATE),
            reasoning_effort: cfg
                .reasoning_effort
                .clone()
                .unwrap_or_else(|| crate::config::DEFAULT_REASONING_EFFORT.to_owned()),
            fps: cfg.fps.unwrap_or(crate::config::DEFAULT_FPS),
            timeout_text: cfg.timeout.map(format_compact_number).unwrap_or_default(),
            auto_connect: cfg.auto_connect.unwrap_or(false),
            overlay: cfg.overlay.unwrap_or(true),
            typewriter: cfg.typewriter,
            task_memory: cfg.task_memory.unwrap_or(false),
            hyprland_bindings: cfg.hyprland_bindings.unwrap_or(true),
            portal_input: cfg.portal_input.unwrap_or_default(),
            ios_view: cfg.ios_view.unwrap_or_default(),
            monitors: cfg.monitors.clone().unwrap_or_default(),
            context: cfg.context.clone().unwrap_or_default(),
            mic: cfg.mic.unwrap_or(crate::config::DEFAULT_MIC),
            mic_device: normalize_device_name(cfg.mic_device.as_deref()),
            system_audio: cfg.system_audio.unwrap_or(false),
            play_audio: cfg.play_audio.unwrap_or(false),
            speaker_device: normalize_device_name(cfg.speaker_device.as_deref()),
            speak_labels: cfg.speak_labels.unwrap_or(false),
            wake_enabled: wake.enabled,
            wake_chimes: wake.chimes,
            wake_threshold: wake.threshold,
            wake_start_text: wake.start_phrases.join("\n"),
            wake_stop_text: wake.stop_phrases.join("\n"),
            wake_model_dir: wake
                .model_dir
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            actions: cfg.actions.clone(),
            planner: cfg.planner.clone().unwrap_or_default(),
            editing_action: None,
            action_name: String::new(),
            action_description: String::new(),
            action_argv: String::new(),
            action_error: None,
            dirty_since: None,
            status: SaveStatus::Clean,
        }
    }

    pub fn load_from_config(&mut self, cfg: &ConfigFile, source: Option<PathBuf>) {
        *self = Self::from_config(cfg, source, self.path.take(), self.tab);
    }

    pub fn to_config_file(&self) -> Result<ConfigFile> {
        let base = &self.base_config;
        let timeout_trimmed = self.timeout_text.trim();
        let timeout = if timeout_trimmed.is_empty() {
            None
        } else {
            let parsed: f64 = timeout_trimmed
                .parse()
                .map_err(|_| anyhow::anyhow!("Timeout must be a positive number of seconds"))?;
            Some(parsed)
        };
        let fps = if let Some(orig) = base.fps {
            if (self.fps - orig).abs() < 1e-9 {
                Some(orig)
            } else {
                Some((self.fps * 10.0).round() / 10.0)
            }
        } else {
            let rounded = (self.fps * 10.0).round() / 10.0;
            ((rounded - crate::config::DEFAULT_FPS).abs() > 1e-9).then_some(rounded)
        };
        let context = if base.context.as_deref() == Some(self.context.as_str()) {
            base.context.clone()
        } else {
            let trimmed = self.context.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let start_phrases = split_phrases(&self.wake_start_text);
        let stop_phrases = split_phrases(&self.wake_stop_text);
        let model_dir = {
            let trimmed = self.wake_model_dir.trim();
            (!trimmed.is_empty()).then(|| PathBuf::from(trimmed))
        };
        let base_wake = base.resolved_wake_config();
        let threshold = if (self.wake_threshold - base_wake.threshold).abs() < 1e-6 {
            base_wake.threshold
        } else {
            (self.wake_threshold * 100.0).round() / 100.0
        };
        let wake = WakeConfig {
            enabled: self.wake_enabled,
            start_phrases,
            stop_phrases,
            threshold,
            chimes: self.wake_chimes,
            model_dir,
        };
        wake.validate()?;
        let wake_word = merge_wake_setting(base.wake_word.as_ref(), &base_wake, &wake);
        let base_mic_device = normalize_device_name(base.mic_device.as_deref());
        let mic_device = if self.mic_device == base_mic_device {
            base.mic_device.clone()
        } else {
            self.mic_device.clone()
        };
        let base_speaker_device = normalize_device_name(base.speaker_device.as_deref());
        let speaker_device = if self.speaker_device == base_speaker_device {
            base.speaker_device.clone()
        } else {
            self.speaker_device.clone()
        };
        let cfg = ConfigFile {
            bar_theme: merge_setting(base.bar_theme, self.bar_theme, BarTheme::default()),
            close_to_tray: merge_setting(base.close_to_tray, self.close_to_tray, false),
            auto_update: merge_setting(
                base.auto_update,
                self.auto_update,
                crate::config::DEFAULT_AUTO_UPDATE,
            ),
            mic: merge_setting(base.mic, self.mic, crate::config::DEFAULT_MIC),
            mic_device,
            system_audio: merge_setting(base.system_audio, self.system_audio, false),
            overlay: merge_setting(base.overlay, self.overlay, true),
            typewriter: self.typewriter,
            task_memory: merge_setting(base.task_memory, self.task_memory, false),
            monitors: merge_setting(
                base.monitors.clone(),
                self.monitors.clone(),
                Monitors::default(),
            ),
            hyprland_bindings: merge_setting(base.hyprland_bindings, self.hyprland_bindings, true),
            portal_input: merge_setting(
                base.portal_input,
                self.portal_input,
                PortalInputMode::default(),
            ),
            auto_connect: merge_setting(base.auto_connect, self.auto_connect, false),
            play_audio: merge_setting(base.play_audio, self.play_audio, false),
            speaker_device,
            speak_labels: merge_setting(base.speak_labels, self.speak_labels, false),
            reasoning_effort: merge_setting(
                base.reasoning_effort.clone(),
                self.reasoning_effort.clone(),
                crate::config::DEFAULT_REASONING_EFFORT.to_owned(),
            ),
            fps,
            timeout,
            context,
            wake_word,
            planner: merge_setting(
                base.planner.clone(),
                self.planner.clone(),
                PlannerConfig::default(),
            ),
            rtc_http_proxy: base.rtc_http_proxy.clone(),
            ios_wda_url: base.ios_wda_url.clone(),
            ios_mjpeg_url: base.ios_mjpeg_url.clone(),
            ios_view: merge_setting(base.ios_view, self.ios_view, IosView::default()),
            actions: self.actions.clone(),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn mark_dirty(&mut self, now: Instant) {
        self.dirty_since = Some(now);
        self.status = SaveStatus::Pending;
    }

    pub fn should_flush(&self, now: Instant) -> bool {
        self.dirty_since
            .is_some_and(|t| now.saturating_duration_since(t) >= SETTINGS_DEBOUNCE)
    }

    pub fn save_now(&mut self) -> Option<ConfigFile> {
        self.dirty_since = None;
        let Some(path) = self.path.clone() else {
            self.status = SaveStatus::Error("Could not resolve config file path".into());
            return None;
        };
        let cfg = match self.to_config_file() {
            Ok(cfg) => cfg,
            Err(err) => {
                self.status = SaveStatus::Error(err.to_string());
                return None;
            }
        };
        if let Err(err) = cfg.save_to_path(&path) {
            self.status = SaveStatus::Error(format!("{err:#}"));
            return None;
        }
        self.base_config = cfg.clone();
        self.loaded_from = Some(path);
        self.status = SaveStatus::Saved;
        Some(cfg)
    }

    pub fn reload(&mut self, explicit: Option<&std::path::Path>) -> Option<ConfigFile> {
        self.reload_from_path(resolve_load_path(explicit))
    }

    pub fn reload_from_path(&mut self, path: Option<PathBuf>) -> Option<ConfigFile> {
        let Some(path) = path else {
            let defaults = ConfigFile::default();
            self.load_from_config(&defaults, None);
            return Some(defaults);
        };
        match ConfigFile::load_from_path(&path) {
            Ok(cfg) => {
                self.load_from_config(&cfg, Some(path));
                Some(cfg)
            }
            Err(err) => {
                self.status = SaveStatus::Error(format!("{err:#}"));
                None
            }
        }
    }

    pub fn commit_action_draft(&mut self) -> Result<()> {
        let name = self.action_name.trim().to_owned();
        let description = self.action_description.trim().to_owned();
        let argv = parse_argv(&self.action_argv)?;
        let mut candidate = self.actions.clone();
        if let Some(prev) = &self.editing_action
            && prev != &name
        {
            candidate.remove(prev);
        }
        candidate.insert(name, Action { description, argv });
        candidate.validate()?;
        self.actions = candidate;
        self.editing_action = None;
        self.action_name.clear();
        self.action_description.clear();
        self.action_argv.clear();
        self.action_error = None;
        Ok(())
    }

    pub fn begin_edit_action(&mut self, name: &str) {
        if let Some(action) = self.actions.entries().get(name) {
            self.editing_action = Some(name.to_owned());
            self.action_name = name.to_owned();
            self.action_description = action.description.clone();
            self.action_argv = format_argv(&action.argv);
            self.action_error = None;
        }
    }

    pub fn cancel_edit_action(&mut self) {
        self.editing_action = None;
        self.action_name.clear();
        self.action_description.clear();
        self.action_argv.clear();
        self.action_error = None;
    }

    pub fn remove_action(&mut self, name: &str) -> bool {
        if self.editing_action.as_deref() == Some(name) {
            self.cancel_edit_action();
        }
        self.actions.remove(name).is_some()
    }

    /// Append a note to the persistent `config.toml` context without duplicating an identical block.
    /// Returns `true` if `self.context` changed.
    pub fn append_context(&mut self, note: &str) -> bool {
        let trimmed = note.trim();
        if trimmed.is_empty() {
            return false;
        }
        let existing = self.context.trim();
        if existing.is_empty() {
            self.context = trimmed.to_owned();
            return true;
        }
        if existing == trimmed || existing.split("\n\n").any(|block| block.trim() == trimmed) {
            return false;
        }
        self.context = format!("{}\n\n{trimmed}", self.context.trim_end());
        true
    }
}

fn merge_setting<T: PartialEq>(base: Option<T>, current: T, default: T) -> Option<T> {
    if base.is_some() || current != default {
        Some(current)
    } else {
        None
    }
}

fn merge_wake_setting(
    base_setting: Option<&WakeWordSetting>,
    base_wake: &WakeConfig,
    wake: &WakeConfig,
) -> Option<WakeWordSetting> {
    if wake == base_wake {
        return base_setting.cloned();
    }
    let default_wake = WakeConfig::default();
    let only_enabled_differs = wake.start_phrases == default_wake.start_phrases
        && wake.stop_phrases == default_wake.stop_phrases
        && (wake.threshold - default_wake.threshold).abs() < 1e-6
        && wake.chimes == default_wake.chimes
        && wake.model_dir.is_none();
    if matches!(base_setting, Some(WakeWordSetting::Flag(_))) && only_enabled_differs {
        return Some(WakeWordSetting::Flag(wake.enabled));
    }
    let base_table = match base_setting {
        Some(WakeWordSetting::Table(table)) => table.clone(),
        Some(WakeWordSetting::Flag(enabled)) => WakeWordTable {
            enabled: Some(*enabled),
            ..Default::default()
        },
        None => WakeWordTable::default(),
    };
    let rounded_threshold = (f64::from(wake.threshold) * 1000.0).round() / 1000.0;
    let default_threshold = (f64::from(default_wake.threshold) * 1000.0).round() / 1000.0;
    let table = WakeWordTable {
        enabled: merge_setting(base_table.enabled, wake.enabled, default_wake.enabled),
        start_phrases: merge_setting(
            base_table.start_phrases,
            wake.start_phrases.clone(),
            default_wake.start_phrases,
        ),
        stop_phrases: merge_setting(
            base_table.stop_phrases,
            wake.stop_phrases.clone(),
            default_wake.stop_phrases,
        ),
        threshold: if let Some(orig) = base_table.threshold
            && (orig - rounded_threshold).abs() < 1e-6
        {
            Some(orig)
        } else if base_table.threshold.is_some()
            || (rounded_threshold - default_threshold).abs() > 1e-6
        {
            Some(rounded_threshold)
        } else {
            None
        },
        chimes: merge_setting(base_table.chimes, wake.chimes, default_wake.chimes),
        model_dir: wake.model_dir.clone(),
    };
    if table == WakeWordTable::default() {
        None
    } else {
        Some(WakeWordSetting::Table(table))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WakeUpdate {
    Keep,
    Start,
    Restart,
    Stop,
}

fn wake_listener_changed(
    prev: &WakeConfig,
    prev_mic_device: Option<&str>,
    next: &WakeConfig,
    next_mic_device: Option<&str>,
) -> bool {
    prev.start_phrases != next.start_phrases
        || prev.stop_phrases != next.stop_phrases
        || (prev.threshold - next.threshold).abs() > 1e-6
        || prev.model_dir != next.model_dir
        || prev_mic_device != next_mic_device
}

fn plan_wake_update(
    was_running: bool,
    prev: &WakeConfig,
    prev_mic_device: Option<&str>,
    next: &WakeConfig,
    next_mic_device: Option<&str>,
) -> WakeUpdate {
    let desired = if next.enabled != prev.enabled {
        next.enabled
    } else {
        was_running
    };
    match (was_running, desired) {
        (false, false) => WakeUpdate::Keep,
        (false, true) => WakeUpdate::Start,
        (true, false) => WakeUpdate::Stop,
        (true, true) => {
            if wake_listener_changed(prev, prev_mic_device, next, next_mic_device) {
                WakeUpdate::Restart
            } else {
                WakeUpdate::Keep
            }
        }
    }
}

fn split_phrases(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn format_compact_number(value: f64) -> String {
    if value.fract() == 0.0 {
        format!("{value:.0}")
    } else {
        format!("{value}")
    }
}

fn detected_compositor(mode: Mode) -> Compositor {
    if mode == Mode::Linux {
        current_compositor()
    } else {
        Compositor::None
    }
}

fn typewriter_supported_for(mode: Mode, compositor: Compositor) -> bool {
    cfg!(target_os = "linux") && mode == Mode::Linux && compositor.uses_wayland_layer_shell()
}

fn monitor_selection_matches(monitors: &Monitors, info: &WindowsMonitorInfo) -> bool {
    matches!(
        monitors,
        Monitors::Select(sel)
            if sel.trim().eq_ignore_ascii_case(&info.device_name)
                || sel.trim().eq_ignore_ascii_case(info.short_device_name())
                || sel.trim().eq_ignore_ascii_case(&info.display_label())
                || (!info.friendly_name.trim().is_empty()
                    && sel.trim().eq_ignore_ascii_case(info.friendly_name.trim()))
                || sel.trim() == info.index.to_string()
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseBehavior {
    HideToTray,
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TrayCommandEffect {
    pub visibility: Option<bool>,
    pub focus: bool,
    pub action: Option<BarAction>,
    pub quit: bool,
}

impl TrayCommandEffect {
    fn none() -> Self {
        Self {
            visibility: None,
            focus: false,
            action: None,
            quit: false,
        }
    }
}

#[derive(Clone, Debug)]
enum BarEvent {
    Session(SessionEvent),
    WakeStatus {
        listening: bool,
        text: String,
    },
    WakeError(String),
    /// Live microphone state of the active session; `None` when it has no microphone track.
    LiveMic(Option<bool>),
    #[cfg(any(windows, test))]
    WindowsMonitors(Vec<WindowsMonitorInfo>),
    /// Live desktop overlay visibility of the active session or preview; `None` when unavailable.
    LiveOverlay(Option<bool>),
    /// Normalized standby microphone level (`0.0..=1.0`) from the wake-word listener.
    WakeMicLevel(f32),
    DiagnosticsReport(Box<ProbeReport>),
    AudioDevices(AudioDeviceList),
    AuthStatus(AuthStatus),
    AccountsChanged(Result<auth::Accounts, String>),
    SignInProgress(SignInProgress),
    SignInSucceeded(AccountSummary),
    SignInFailed(String),
    SignInCancelled,
    /// Another `freefall --bar` launch asked this instance to show and focus its window.
    Activate,
    /// Action triggered from the desktop system tray icon or menu.
    Tray(TrayCommand),
    UpdateCheckResult {
        manual: bool,
        result: Result<UpdateCheckOutcome, String>,
    },
    UpdateProgress(UpdateProgress),
    UpdateReadyToExit {
        tag: String,
    },
    UpdateInteractiveLaunched {
        tag: String,
    },
    UpdateFailed {
        message: String,
        release: Option<Box<ReleaseInfo>>,
        install_kind: Option<InstallKind>,
    },
    #[cfg(target_os = "linux")]
    LayerShellSupport(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BarPane {
    Context,
    Planner,
    Log,
    Settings,
}

/// Pure, UI-independent state machine for the floating control bar.
#[derive(Debug)]
pub struct BarState {
    pub base_opts: Options,
    compositor: Compositor,
    layer_shell_available: bool,
    pub connection: ConnectionState,
    pub auth_status: AuthStatus,
    account_editor: accounts::Editor,
    pub sign_in: SignInUiState,
    pub bar_visible: bool,
    pub close_to_tray: bool,
    pub prompt_draft: String,
    live_planner: Option<bool>,
    planner_status: Option<PlannerStatus>,
    pub mic: bool,
    pub live_mic: Option<bool>,
    pub mic_level: f32,
    pub system_audio: bool,
    pub wake_word: bool,
    pub wake_ready: bool,
    pub overlay: bool,
    pub live_overlay: Option<bool>,
    pub hyprland_bindings: bool,
    pub monitors: Monitors,
    #[cfg(target_os = "linux")]
    outputs: Vec<crate::backend::x11::Output>,
    pub windows_monitors: Vec<WindowsMonitorInfo>,
    pub status_line: String,
    pub status_tone: Tone,
    pub pane: Option<BarPane>,
    pub session_context: String,
    pub clear_context_on_disconnect: bool,
    pub applied_session_context: Option<String>,
    pub pending_confirm: Option<ConfirmRequest>,
    pub settings: SettingsEditor,
    pub diagnostics: DiagnosticsState,
    pub update: UpdateUiState,
    pub audio_devices: AudioDeviceList,
    pub audio_devices_loading: bool,
    pub expanded: bool,
    pub logs: VecDeque<LogEntry>,
    pub log_copy_feedback: Option<(LogCopyFeedback, Instant)>,
    pub double_escape: DoubleEscape,
}

impl BarState {
    pub fn new(opts: Options) -> Self {
        let compositor = detected_compositor(opts.mode);
        Self::with_compositor(opts, compositor)
    }

    fn with_compositor(opts: Options, compositor: Compositor) -> Self {
        let mic = opts.mic();
        let system_audio = opts.system_audio();
        let wake_word = opts.wake_word_enabled();
        let overlay = opts.overlay() && opts.mode != Mode::Android;
        let hyprland_bindings = opts.share_hyprland_bindings();
        let monitors = opts.monitors();
        let prompt_draft = opts.prompt().to_owned();
        let close_to_tray = opts.close_to_tray();
        let layer_shell_available = typewriter_supported_for(opts.mode, compositor);
        let settings = SettingsEditor::from_options(&opts);
        let status_line = if wake_word {
            "Starting wake-word listener…".into()
        } else {
            String::new()
        };
        Self {
            compositor,
            layer_shell_available,
            base_opts: opts,
            connection: ConnectionState::Disconnected,
            auth_status: AuthStatus::Unknown,
            account_editor: accounts::Editor::default(),
            sign_in: SignInUiState::Idle,
            bar_visible: true,
            close_to_tray,
            prompt_draft,
            live_planner: None,
            planner_status: None,
            mic,
            live_mic: None,
            mic_level: 0.0,
            system_audio,
            wake_word,
            wake_ready: false,
            overlay,
            live_overlay: None,
            hyprland_bindings,
            monitors,
            #[cfg(target_os = "linux")]
            outputs: Vec::new(),
            windows_monitors: Vec::new(),
            status_line,
            status_tone: Tone::Info,
            pane: None,
            session_context: String::new(),
            clear_context_on_disconnect: false,
            applied_session_context: None,
            pending_confirm: None,
            settings,
            diagnostics: DiagnosticsState::default(),
            update: UpdateUiState::Idle,
            audio_devices: AudioDeviceList::default(),
            audio_devices_loading: false,
            expanded: false,
            logs: VecDeque::new(),
            log_copy_feedback: None,
            double_escape: DoubleEscape::new(),
        }
    }

    /// Promote only the controls the user explicitly chose to remember.
    fn save_bar_defaults(&mut self) -> Option<ConfigFile> {
        if self.is_active() {
            return None;
        }
        let preserve_overlay = self.base_opts.mode == Mode::Android;
        let preserve_audio = self.base_opts.transport() == Transport::Chrome;
        let s = &mut self.settings;
        let previous = (s.mic, s.wake_enabled, s.overlay, s.monitors.clone());
        if !preserve_audio {
            s.mic = self.mic;
            s.wake_enabled = self.wake_word;
        }
        if !preserve_overlay {
            s.overlay = self.overlay;
        }
        s.monitors = self.monitors.clone();
        let saved = s.save_now();
        if saved.is_none() {
            (s.mic, s.wake_enabled, s.overlay, s.monitors) = previous;
        }
        saved
    }

    /// True when the active desktop backend supports Wayland layer-shell animations.
    fn typewriter_supported(&self) -> bool {
        typewriter_supported_for(self.base_opts.mode, self.compositor) && self.layer_shell_available
    }

    pub fn apply_saved_config(&mut self, cfg: &ConfigFile) -> BarAction {
        let prev_text_only = self.base_opts.planner_text_only();
        let prev_mic = self.base_opts.mic();
        let prev_system_audio = self.base_opts.system_audio();
        let prev_overlay = self.base_opts.overlay() && self.base_opts.mode != Mode::Android;
        let prev_hyprland_bindings = self.base_opts.share_hyprland_bindings();
        let prev_monitors = self.base_opts.monitors();
        let mut prev_wake = self.base_opts.wake_config();
        let prev_mic_device = self.base_opts.mic_device();

        self.base_opts.apply_config(cfg);
        self.close_to_tray = self.base_opts.close_to_tray();

        let new_mic = self.base_opts.mic();
        let new_system_audio = self.base_opts.system_audio();
        let new_overlay = self.base_opts.overlay() && self.base_opts.mode != Mode::Android;
        let new_hyprland_bindings = self.base_opts.share_hyprland_bindings();
        let new_monitors = self.base_opts.monitors();
        let new_wake = self.base_opts.wake_config();
        let new_mic_device = self.base_opts.mic_device();

        let audio_defaults_changed = prev_text_only != self.base_opts.planner_text_only();
        if audio_defaults_changed {
            prev_wake.enabled = self.wake_word;
        }
        if audio_defaults_changed || (!self.is_active() && new_mic != prev_mic) {
            self.mic = new_mic;
        }
        if audio_defaults_changed || (!self.is_active() && new_system_audio != prev_system_audio) {
            self.system_audio = new_system_audio;
        }
        if !self.is_active() {
            if new_overlay != prev_overlay {
                self.overlay = new_overlay;
            }
            if new_hyprland_bindings != prev_hyprland_bindings {
                self.hyprland_bindings = new_hyprland_bindings;
            }
            if new_monitors != prev_monitors {
                self.monitors = new_monitors;
            }
        }
        match plan_wake_update(
            self.wake_word,
            &prev_wake,
            prev_mic_device.as_deref(),
            &new_wake,
            new_mic_device.as_deref(),
        ) {
            WakeUpdate::Keep => {}
            WakeUpdate::Start => {
                self.wake_word = true;
                self.wake_ready = false;
                if !self.is_active() {
                    self.status_line = "Starting wake-word listener…".into();
                    self.status_tone = Tone::Info;
                }
            }
            WakeUpdate::Stop => {
                self.wake_word = false;
                self.wake_ready = false;
                if !self.is_active() {
                    self.mic_level = 0.0;
                    self.status_line = "Wake-word listening off".into();
                    self.status_tone = Tone::Info;
                }
            }
            WakeUpdate::Restart => {
                self.wake_ready = false;
                if !self.is_active() {
                    self.mic_level = 0.0;
                }
            }
        }
        BarAction::ApplyConfig(Box::new(cfg.clone()))
    }

    pub fn wake_standby_status(&self) -> String {
        let cfg = self.base_opts.wake_config();
        format!("Listening locally for “{}”", cfg.primary_start_phrase())
    }

    pub fn toggle_wake_word(&mut self, enabled: bool) -> BarAction {
        let enabled = enabled && self.base_opts.transport() == Transport::Rust;
        self.wake_word = enabled;
        self.wake_ready = false;
        if enabled {
            if !self.is_active() {
                self.mic_level = 0.0;
                self.status_line = "Starting wake-word listener…".into();
                self.status_tone = Tone::Info;
            }
        } else if !self.is_active() {
            self.mic_level = 0.0;
            self.status_line = "Wake-word listening off".into();
            self.status_tone = Tone::Info;
        }
        BarAction::SetWakeWord(enabled)
    }

    /// Whether the mic icon shows as on.
    pub fn mic_on(&self) -> bool {
        if self.is_active() {
            self.live_mic.unwrap_or(false)
        } else {
            self.mic
        }
    }

    /// Whether the microphone is actively being monitored right now
    /// (live unmuted session microphone or local wake-word standby).
    pub fn mic_listening(&self) -> bool {
        if self.is_active() {
            self.live_mic == Some(true)
        } else {
            self.wake_word && self.wake_ready
        }
    }

    /// Whether the mic button draws live level bars instead of a static icon.
    pub fn mic_wave_active(&self) -> bool {
        self.mic_on() && self.mic_listening()
    }

    /// Whether live overlay ink is currently visible (`true` when no live overlay is active).
    pub fn overlay_visible(&self) -> bool {
        self.live_overlay.unwrap_or(true)
    }

    /// Whether the Test overlay control can draw in the current mode and connection state.
    pub fn can_test_overlay(&self) -> bool {
        self.overlay && (self.base_opts.mode != Mode::Ios || self.live_overlay.is_some())
    }

    /// Toggle local overlay ink visibility without erasing drawings when a desktop overlay is live.
    pub fn toggle_overlay_visibility(&mut self) -> Option<BarAction> {
        let visible = self.live_overlay?;
        let next = !visible;
        self.live_overlay = Some(next);
        Some(BarAction::SetOverlayVisible(next))
    }

    pub fn toggle_mic(&mut self) -> Option<BarAction> {
        if self.base_opts.transport() == Transport::Chrome {
            return None;
        }
        if self.is_active()
            && let Some(on) = self.live_mic
        {
            let next = !on;
            if self
                .live_planner
                .is_none_or(|live| live == self.base_opts.planner_enabled())
            {
                self.mic = next;
            }
            self.live_mic = Some(next);
            if !next {
                self.mic_level = 0.0;
            }
            return Some(BarAction::SetMic(next));
        }
        self.mic = !self.mic;
        if self.is_active() && self.mic {
            self.status_line = "Microphone turns on at the next Connect".into();
            self.status_tone = Tone::Info;
        }
        None
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self.connection,
            ConnectionState::Connecting | ConnectionState::Connected
        )
    }

    pub fn push_log(&mut self, kind: LogKind, text: impl Into<String>) {
        self.logs.push_back(LogEntry {
            kind,
            text: text.into(),
        });
    }

    pub fn clear_logs(&mut self) {
        self.logs.clear();
        self.log_copy_feedback = None;
    }

    pub fn format_logs_for_copy(&self) -> String {
        self.logs
            .iter()
            .map(LogEntry::format_line)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn copy_log_entry(&mut self, index: usize, now: Instant) -> Option<String> {
        let text = self.logs.get(index)?.text.clone();
        self.log_copy_feedback = Some((LogCopyFeedback::Entry(index), now));
        Some(text)
    }

    pub fn copy_all_logs(&mut self, now: Instant) -> Option<String> {
        if self.logs.is_empty() {
            return None;
        }
        self.log_copy_feedback = Some((LogCopyFeedback::All, now));
        Some(self.format_logs_for_copy())
    }

    pub fn active_log_copy_feedback(&self, now: Instant) -> Option<LogCopyFeedback> {
        self.log_copy_feedback.and_then(|(kind, at)| {
            (now.saturating_duration_since(at) <= COPY_FEEDBACK_DURATION).then_some(kind)
        })
    }

    pub fn request_diagnostics(&mut self) -> Option<BarAction> {
        if self.diagnostics.running {
            return None;
        }
        self.diagnostics.running = true;
        Some(BarAction::RunDiagnostics)
    }

    pub fn diagnostics_copy_text(&self) -> Option<String> {
        self.diagnostics
            .report
            .as_ref()
            .map(ProbeReport::format_text)
    }

    pub fn mark_diagnostics_copied(&mut self, now: Instant) {
        self.diagnostics.copied_at = Some(now);
    }

    /// Build session `Options` reflecting the bar's current toggles, transient context, and optional prompt.
    pub fn session_options(&self, prompt: Option<String>) -> Options {
        let mut opts = self.base_opts.clone();
        opts.set_mic(self.mic);
        opts.set_system_audio(self.system_audio);
        opts.set_overlay(self.overlay);
        opts.set_share_hyprland_bindings(self.hyprland_bindings);
        opts.set_monitors(self.monitors.clone());
        opts.set_prompt(prompt);
        opts.set_session_context(self.normalized_session_context());
        opts
    }

    pub fn windows_monitor_matches(&self, info: &WindowsMonitorInfo) -> bool {
        monitor_selection_matches(&self.monitors, info)
    }

    /// Cycle through Windows monitor targets: Primary -> each discovered display -> All.
    pub fn cycle_windows_monitor(&mut self) -> BarAction {
        let mut choices = vec![Monitors::Primary];
        if self.windows_monitors.len() >= 2 {
            for info in &self.windows_monitors {
                choices.push(Monitors::Select(info.selector_value()));
            }
            choices.push(Monitors::All);
        } else if self.windows_monitors.is_empty() {
            choices.push(Monitors::All);
        }
        let current_idx = if self.monitors.is_primary_or_focused() {
            Some(0)
        } else if self.monitors == Monitors::All {
            choices.iter().position(|c| *c == Monitors::All)
        } else {
            self.windows_monitors
                .iter()
                .position(|info| self.windows_monitor_matches(info))
                .map(|i| i + 1)
        };
        let next = match current_idx {
            Some(idx) => choices[(idx + 1) % choices.len()].clone(),
            None => Monitors::Primary,
        };
        self.monitors = next;
        BarAction::UpdatePrefs {
            system_audio: self.system_audio,
            overlay: self.overlay,
            hyprland_bindings: self.hyprland_bindings,
            monitors: self.monitors.clone(),
        }
    }

    pub fn windows_monitor_chip_label(&self) -> String {
        match &self.monitors {
            Monitors::Focused | Monitors::Primary => "Monitor: Primary".to_owned(),
            Monitors::All => {
                if self.windows_monitors.len() >= 2 {
                    format!("Monitors: All ({})", self.windows_monitors.len())
                } else {
                    "Monitors: All".to_owned()
                }
            }
            Monitors::Select(sel) => {
                if let Some(info) = self
                    .windows_monitors
                    .iter()
                    .find(|info| self.windows_monitor_matches(info))
                {
                    format!("Monitor: #{} {}", info.index, info.short_device_name())
                } else {
                    format!("Monitor: {sel}")
                }
            }
        }
    }

    pub fn windows_monitor_hint(&self) -> String {
        if self.windows_monitors.is_empty() {
            "Click to switch between Primary and All monitors for the next Connect (configure specific displays in Settings)".to_owned()
        } else {
            let list = self
                .windows_monitors
                .iter()
                .map(WindowsMonitorInfo::summary)
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "Click to cycle Windows display target for the next Connect.\nAvailable displays:\n{list}"
            )
        }
    }

    pub fn has_session_context(&self) -> bool {
        !self.session_context.trim().is_empty()
    }

    pub fn normalized_session_context(&self) -> Option<String> {
        let trimmed = self.session_context.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    }

    pub fn session_context_dirty(&self) -> bool {
        self.is_active()
            && self
                .applied_session_context
                .as_deref()
                .is_some_and(|applied| applied != self.session_context.trim())
    }

    pub fn has_context_preset(&self, preset: &ContextPreset) -> bool {
        self.session_context
            .lines()
            .any(|line| line.trim() == preset.instruction)
    }

    /// Toggle a quick preset instruction line inside the transient session context.
    /// Returns `true` if the preset is now active.
    pub fn toggle_context_preset(&mut self, preset: &ContextPreset) -> bool {
        if self.has_context_preset(preset) {
            let remaining: Vec<&str> = self
                .session_context
                .lines()
                .filter(|line| line.trim() != preset.instruction)
                .collect();
            let joined = remaining.join("\n");
            let cleaned = joined.trim_matches(['\r', '\n']);
            if cleaned.trim().is_empty() {
                self.session_context.clear();
            } else {
                self.session_context = cleaned.to_owned();
            }
            false
        } else {
            if self.session_context.trim().is_empty() {
                self.session_context = preset.instruction.to_owned();
            } else {
                let prefix = self.session_context.trim_end_matches(['\r', '\n']);
                self.session_context = format!("{prefix}\n{}", preset.instruction);
            }
            true
        }
    }

    pub fn clear_session_context(&mut self) -> bool {
        if self.session_context.is_empty() {
            return false;
        }
        self.session_context.clear();
        true
    }

    /// Send the edited transient session context into an active session and mark it applied.
    pub fn inject_session_context(&mut self) -> Option<BarAction> {
        if !self.session_context_dirty() {
            return None;
        }
        let normalized = self.session_context.trim().to_owned();
        self.applied_session_context = Some(normalized.clone());
        self.status_line = if normalized.is_empty() {
            "Cleared session context for active session".into()
        } else {
            "Injected session context update".into()
        };
        self.status_tone = Tone::Info;
        Some(BarAction::InjectSessionContext(normalized))
    }

    /// Append the current transient session context into persistent `config.toml` defaults and save.
    pub fn promote_session_context_to_defaults(&mut self) -> Option<ConfigFile> {
        let trimmed = self.session_context.trim().to_owned();
        if trimmed.is_empty() {
            return None;
        }
        let prev_context = self.settings.context.clone();
        let appended = self.settings.append_context(&trimmed);
        if !appended
            && self.settings.dirty_since.is_none()
            && self.settings.path.as_ref().is_some_and(|p| p.is_file())
        {
            self.status_line = "Already in config.toml defaults".into();
            self.status_tone = Tone::Info;
            return None;
        }
        match self.settings.save_now() {
            Some(cfg) => {
                let msg = "Saved session context to config.toml defaults";
                self.status_line = msg.into();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Status, msg);
                Some(cfg)
            }
            None => {
                self.settings.context = prev_context;
                if let SaveStatus::Error(err) = &self.settings.status {
                    let msg = format!("Could not save defaults: {err}");
                    self.status_line = msg.clone();
                    self.status_tone = Tone::Error;
                    self.push_log(LogKind::Error, msg);
                }
                None
            }
        }
    }

    fn on_session_disconnected(&mut self, was_active: bool) {
        self.live_planner = None;
        self.planner_status = None;
        self.applied_session_context = None;
        if was_active && self.clear_context_on_disconnect && !self.session_context.is_empty() {
            self.session_context.clear();
            self.push_log(
                LogKind::Status,
                "Cleared transient session context on disconnect",
            );
        }
    }

    pub fn needs_sign_in(&self) -> bool {
        self.auth_status.is_signed_out() || self.auth_status.summary().is_some_and(|s| s.expired)
    }

    pub fn start_sign_in(&mut self, method: SignInMethod) -> BarAction {
        self.sign_in = SignInUiState::Starting;
        self.status_line = "Starting ChatGPT sign-in…".into();
        self.status_tone = Tone::Info;
        BarAction::StartSignIn(method)
    }

    pub fn cancel_sign_in(&mut self) -> Option<BarAction> {
        if self.sign_in.is_in_progress() {
            self.sign_in = SignInUiState::Idle;
            if !self.is_active() {
                self.status_line = "Sign-in canceled".into();
                self.status_tone = Tone::Info;
            }
            Some(BarAction::CancelSignIn)
        } else {
            self.sign_in = SignInUiState::Idle;
            None
        }
    }

    pub fn sign_out(&mut self) -> BarAction {
        self.sign_in = SignInUiState::Idle;
        if !self.is_active() {
            self.status_line = "Signing out…".into();
            self.status_tone = Tone::Info;
        }
        BarAction::SignOut
    }

    /// Handle submitting the prompt input box.
    /// Starts a session if disconnected, or sends mid-session text if already active.
    pub fn submit_prompt(&mut self) -> Option<BarAction> {
        if self.prompt_draft.trim().is_empty() {
            return None;
        }
        if !self.is_active() {
            if self.needs_sign_in() {
                if self.sign_in.is_in_progress() {
                    return None;
                }
                return Some(self.start_sign_in(SignInMethod::Auto));
            }
            return self.connect_action();
        }
        let text = self.prompt_draft.trim().to_owned();
        self.prompt_draft.clear();
        self.push_log(LogKind::User, format!("You: {text}"));
        Some(BarAction::SendText(text))
    }

    fn session_action(&mut self) -> Option<BarAction> {
        let reason = match self.connection {
            ConnectionState::Disconnected => {
                if self.sign_in.is_in_progress() {
                    return self.cancel_sign_in();
                }
                if self.needs_sign_in() {
                    return Some(self.start_sign_in(SignInMethod::Auto));
                }
                return self.connect_action();
            }
            ConnectionState::Connecting => "Connection canceled",
            ConnectionState::Connected => "Stopped — input released and overlay cleared",
            ConnectionState::Demo => "Overlay preview stopped",
        };
        self.mark_stopped(reason, Tone::Info);
        Some(BarAction::Disconnect)
    }

    /// Action to dispatch immediately when the bar opens (for `--auto-connect`).
    pub fn initial_action(&mut self) -> Option<BarAction> {
        if self.base_opts.auto_connect() {
            self.connect_action()
        } else {
            None
        }
    }

    pub fn connect_action(&mut self) -> Option<BarAction> {
        if self.is_active() {
            return None;
        }
        let draft = self.prompt_draft.trim().to_owned();
        let prompt = if draft.is_empty() {
            None
        } else {
            self.prompt_draft.clear();
            self.push_log(LogKind::User, format!("You: {draft}"));
            Some(draft)
        };
        let session_context = self.normalized_session_context();
        self.connection = ConnectionState::Connecting;
        self.live_planner = Some(self.base_opts.planner_enabled());
        self.applied_session_context = Some(session_context.clone().unwrap_or_default());
        self.live_overlay = None;
        self.mic_level = 0.0;
        self.status_line = "Connecting to Skydive…".into();
        self.status_tone = Tone::Info;
        Some(BarAction::Connect {
            prompt,
            mic: self.mic,
            system_audio: self.system_audio,
            overlay: self.overlay,
            hyprland_bindings: self.hyprland_bindings,
            monitors: self.monitors.clone(),
            session_context,
        })
    }

    fn mark_stopped(&mut self, reason: &str, tone: Tone) {
        let was_active = self.is_active();
        self.double_escape.reset();
        self.pending_confirm = None;
        self.connection = ConnectionState::Disconnected;
        self.live_mic = None;
        self.live_overlay = None;
        self.mic_level = 0.0;
        self.on_session_disconnected(was_active);
        self.apply_event(SessionEvent::Status {
            text: reason.to_owned(),
            tone,
        });
    }

    pub fn respond_confirm(&mut self, approved: bool) -> Option<BarAction> {
        let req = self.pending_confirm.take()?;
        let (tone, kind, status) = if approved {
            (
                Tone::Info,
                LogKind::Status,
                format!("Allowed: {}", req.title),
            )
        } else {
            (
                Tone::Warning,
                LogKind::Warning,
                format!("Denied: {}", req.title),
            )
        };
        self.status_line = status.clone();
        self.status_tone = tone;
        self.push_log(kind, status);
        Some(BarAction::ConfirmResponse {
            command_id: req.command_id,
            approved,
        })
    }

    /// Handle confirmation keyboard shortcuts while a prompt is active.
    /// `Alt+A` / `Alt+Y` allow and `Alt+D` / `Alt+N` deny anywhere in the bar;
    /// bare `Y` / `N` apply only when no text field holds keyboard focus.
    /// `Escape` is never intercepted so `Esc Esc` emergency stop remains active.
    pub fn handle_confirm_key(
        &mut self,
        key: Key,
        alt: bool,
        typing_in_text_field: bool,
    ) -> Option<BarAction> {
        self.pending_confirm.as_ref()?;
        if alt {
            match key {
                Key::A | Key::Y => self.respond_confirm(true),
                Key::D | Key::N => self.respond_confirm(false),
                _ => None,
            }
        } else if !typing_in_text_field {
            match key {
                Key::Y => self.respond_confirm(true),
                Key::N => self.respond_confirm(false),
                _ => None,
            }
        } else {
            None
        }
    }

    pub fn trigger_emergency_stop(&mut self, reason: &str) -> BarAction {
        self.mark_stopped(reason, Tone::Warning);
        BarAction::EmergencyStop
    }

    pub fn handle_escape(&mut self, now: Instant) -> Option<BarAction> {
        if self.double_escape.record(now) {
            Some(self.trigger_emergency_stop(
                "Emergency stop (Esc Esc) — session stopped, input released, overlay cleared",
            ))
        } else {
            None
        }
    }

    pub fn apply_event(&mut self, event: SessionEvent) {
        match event {
            SessionEvent::State(state) => {
                let was_active = self.is_active();
                self.connection = state;
                match state {
                    ConnectionState::Connecting => {
                        self.live_planner
                            .get_or_insert(self.base_opts.planner_enabled());
                        if self.applied_session_context.is_none() {
                            self.applied_session_context =
                                Some(self.session_context.trim().to_owned());
                        }
                        self.live_overlay = None;
                        self.mic_level = 0.0;
                        self.status_line = "Connecting to Skydive…".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Connected => {
                        if self.applied_session_context.is_none() {
                            self.applied_session_context =
                                Some(self.session_context.trim().to_owned());
                        }
                        self.status_line = "Connected to Skydive".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Demo => {
                        self.status_line = "Overlay preview active".into();
                        self.status_tone = Tone::Info;
                    }
                    ConnectionState::Disconnected => {
                        self.live_mic = None;
                        self.live_overlay = None;
                        self.mic_level = 0.0;
                        self.pending_confirm = None;
                        self.on_session_disconnected(was_active);
                        if self.status_line == "Connecting to Skydive…"
                            || self.status_line == "Connected to Skydive"
                        {
                            self.status_line = if self.wake_word && self.wake_ready {
                                self.wake_standby_status()
                            } else {
                                "Disconnected".into()
                            };
                            self.status_tone = Tone::Info;
                        }
                    }
                }
            }
            SessionEvent::Status { text, tone } => {
                self.status_tone = tone;
                if text.trim().is_empty() {
                    if self.connection == ConnectionState::Connected {
                        self.status_line = "Connected to Skydive".into();
                    }
                } else {
                    self.status_line = text.clone();
                    let kind = match tone {
                        Tone::Info => LogKind::Status,
                        Tone::Warning => LogKind::Warning,
                        Tone::Error => LogKind::Error,
                    };
                    self.push_log(kind, text);
                }
            }
            SessionEvent::ConfirmPrompt(prompt) => match prompt {
                Some(req) => {
                    let log_msg = match &req.detail {
                        Some(detail) => format!("Confirmation requested: {} — {detail}", req.title),
                        None => format!("Confirmation requested: {}", req.title),
                    };
                    self.status_line = format!("Confirm: {}", req.title);
                    self.status_tone = Tone::Warning;
                    self.pending_confirm = Some(req);
                    self.push_log(LogKind::Warning, log_msg);
                }
                None => {
                    self.pending_confirm = None;
                    if self.status_line.starts_with("Confirm: ")
                        && self.connection == ConnectionState::Connected
                    {
                        self.status_line = "Connected to Skydive".into();
                        self.status_tone = Tone::Info;
                    }
                }
            },
            SessionEvent::Reply(text) => {
                self.status_line = text.clone();
                self.status_tone = Tone::Info;
                self.push_log(LogKind::Reply, text);
            }
            SessionEvent::Planner(status) => {
                self.push_log(LogKind::Reply, format!("[PLANNER] {}", status.text));
                self.planner_status = Some(status);
            }
            SessionEvent::PlannerActivity(activity) => {
                if let Some(status) = &mut self.planner_status {
                    status.activity = Some(activity);
                }
            }
            SessionEvent::PlannerReview(change) => {
                if let Some(status) = &mut self.planner_status {
                    match change {
                        ReviewChange::IntervalSeconds(seconds) => status.interval_seconds = seconds,
                        ReviewChange::ReviewOnReport(enabled) => status.review_on_report = enabled,
                    }
                }
            }
            SessionEvent::Log(line) => {
                let is_error = line.contains("error")
                    || line.contains("failed")
                    || line.starts_with("[FATAL]")
                    || line.starts_with("[JS ERR]")
                    || line.starts_with("[JS REJECT]");
                let kind = if is_error {
                    self.status_line = line.clone();
                    self.status_tone = Tone::Error;
                    LogKind::Error
                } else {
                    LogKind::Status
                };
                self.push_log(kind, line);
            }
            SessionEvent::OverlayVisible(visible) => {
                if self.connection != ConnectionState::Disconnected {
                    self.live_overlay = Some(visible);
                }
            }
            SessionEvent::MicLevel(level) => {
                if self.is_active() {
                    self.mic_level = if self.live_mic == Some(true) {
                        sanitize_level(level)
                    } else {
                        0.0
                    };
                }
            }
            SessionEvent::Cleared => {
                self.push_log(LogKind::Status, "Overlay cleared");
                if self.connection == ConnectionState::Demo {
                    self.connection = ConnectionState::Disconnected;
                    self.live_overlay = None;
                }
                self.status_line = "Overlay cleared".into();
                self.status_tone = Tone::Info;
            }
        }
    }

    pub fn close_behavior(&self, tray_available: bool) -> CloseBehavior {
        if self.close_to_tray && tray_available {
            CloseBehavior::HideToTray
        } else {
            CloseBehavior::Quit
        }
    }

    pub fn tray_state(&self) -> TrayState {
        TrayState {
            bar_visible: self.bar_visible,
            connection: self.connection,
            wake_word: self.wake_word,
            wake_ready: self.wake_ready,
            wake_available: self.base_opts.transport() == Transport::Rust,
            update_available: self.update.has_available_update(),
        }
    }

    pub fn request_update_check(&mut self, manual: bool) -> Option<BarAction> {
        if self.update.is_busy() {
            return None;
        }
        self.update = UpdateUiState::Checking { manual };
        Some(BarAction::CheckForUpdates { manual })
    }

    pub fn start_update_install(&mut self) -> Option<BarAction> {
        if self.is_active() || self.update.is_busy() {
            return None;
        }
        let (release, install_kind) = match &self.update {
            UpdateUiState::Available {
                release,
                install_kind,
                ..
            } => (release.clone(), install_kind.clone()),
            UpdateUiState::Error {
                release: Some(release),
                install_kind: Some(install_kind),
                ..
            } => (release.clone(), install_kind.clone()),
            _ => return None,
        };
        if !install_kind.can_self_update() || !release.has_verifiable_asset() {
            return None;
        }
        self.update = UpdateUiState::Downloading {
            release: release.clone(),
            install_kind: install_kind.clone(),
            downloaded: 0,
            total: release.asset.as_ref().and_then(|a| a.size),
        };
        Some(BarAction::InstallUpdate {
            release: Box::new(release),
            install_kind,
        })
    }

    pub fn handle_activate(&mut self) -> TrayCommandEffect {
        self.bar_visible = true;
        TrayCommandEffect {
            visibility: Some(true),
            focus: true,
            action: None,
            quit: false,
        }
    }

    pub fn handle_tray_command(&mut self, cmd: TrayCommand) -> TrayCommandEffect {
        match cmd {
            TrayCommand::ToggleVisible => {
                if self.bar_visible {
                    self.bar_visible = false;
                    TrayCommandEffect {
                        visibility: Some(false),
                        ..TrayCommandEffect::none()
                    }
                } else {
                    self.handle_activate()
                }
            }
            TrayCommand::ShowBar => self.handle_activate(),
            TrayCommand::HideBar => {
                self.bar_visible = false;
                TrayCommandEffect {
                    visibility: Some(false),
                    ..TrayCommandEffect::none()
                }
            }
            TrayCommand::ToggleSession => TrayCommandEffect {
                action: self.session_action(),
                ..TrayCommandEffect::none()
            },
            TrayCommand::ToggleWakeWord => {
                if self.base_opts.transport() == Transport::Chrome {
                    return TrayCommandEffect::none();
                }
                let next = !self.wake_word;
                TrayCommandEffect {
                    action: Some(self.toggle_wake_word(next)),
                    ..TrayCommandEffect::none()
                }
            }
            TrayCommand::CheckForUpdates => {
                self.bar_visible = true;
                self.expanded = true;
                let action = match &mut self.update {
                    UpdateUiState::Available { dismissed, .. } => {
                        *dismissed = false;
                        None
                    }
                    UpdateUiState::Downloading { .. }
                    | UpdateUiState::Verifying { .. }
                    | UpdateUiState::Installing { .. } => None,
                    _ => {
                        self.settings.tab = SettingsTab::General;
                        self.pane = Some(BarPane::Settings);
                        self.request_update_check(true)
                    }
                };
                TrayCommandEffect {
                    visibility: Some(true),
                    focus: true,
                    action,
                    quit: false,
                }
            }
            TrayCommand::Quit => TrayCommandEffect {
                action: Some(BarAction::Shutdown),
                quit: true,
                ..TrayCommandEffect::none()
            },
        }
    }

    fn apply_bar_event(&mut self, event: BarEvent) -> Option<TrayCommandEffect> {
        match event {
            BarEvent::Session(ev) => self.apply_event(ev),
            BarEvent::WakeStatus { listening, text } => {
                self.wake_ready = listening;
                if !listening && !self.is_active() {
                    self.mic_level = 0.0;
                }
                if !self.is_active() {
                    self.status_line = text.clone();
                    self.status_tone = Tone::Info;
                }
                self.push_log(LogKind::Status, text);
            }
            BarEvent::LiveMic(mic) => {
                self.live_mic = mic;
                if mic != Some(true) {
                    self.mic_level = 0.0;
                }
            }
            #[cfg(any(windows, test))]
            BarEvent::WindowsMonitors(monitors) => {
                self.windows_monitors = monitors;
            }
            BarEvent::LiveOverlay(visible) => {
                self.live_overlay = if self.connection == ConnectionState::Disconnected {
                    None
                } else {
                    visible
                };
            }
            BarEvent::WakeMicLevel(level) => {
                if !self.is_active() {
                    self.mic_level = if self.wake_word && self.wake_ready {
                        sanitize_level(level)
                    } else {
                        0.0
                    };
                }
            }
            BarEvent::DiagnosticsReport(report) => {
                self.diagnostics.running = false;
                self.diagnostics.report = Some(*report);
            }
            BarEvent::AudioDevices(list) => {
                self.audio_devices = list;
                self.audio_devices_loading = false;
            }
            BarEvent::WakeError(err) => {
                self.wake_word = false;
                self.wake_ready = false;
                if !self.is_active() {
                    self.mic_level = 0.0;
                }
                let msg = format!("Wake-word error: {err}");
                self.status_line = msg.clone();
                self.status_tone = Tone::Error;
                self.push_log(LogKind::Error, msg);
            }
            BarEvent::AccountsChanged(result) => self.accounts_changed(result),
            BarEvent::AuthStatus(status) => {
                let signed_out = status.is_signed_out();
                let expired = status.summary().is_some_and(|s| s.expired);
                self.auth_status = status;
                if !self.is_active() && !self.sign_in.is_in_progress() {
                    if signed_out
                        && (self.status_line.is_empty()
                            || self.status_line == "Signing out…"
                            || self.status_line == "Disconnected")
                    {
                        self.status_line = "Sign in with ChatGPT to connect".into();
                        self.status_tone = Tone::Info;
                    } else if expired && self.status_line.is_empty() {
                        self.status_line = "ChatGPT sign-in expired — sign in again".into();
                        self.status_tone = Tone::Warning;
                    } else if !signed_out
                        && !expired
                        && (self.status_line == "Sign in with ChatGPT to connect"
                            || self.status_line == "Signing out…")
                    {
                        self.status_line = if self.wake_word && self.wake_ready {
                            self.wake_standby_status()
                        } else {
                            String::new()
                        };
                        self.status_tone = Tone::Info;
                    }
                }
            }
            BarEvent::SignInProgress(progress) => match progress {
                SignInProgress::Starting => {
                    self.sign_in = SignInUiState::Starting;
                    if !self.is_active() {
                        self.status_line = "Starting ChatGPT sign-in…".into();
                        self.status_tone = Tone::Info;
                    }
                }
                SignInProgress::BrowserPending { auth_url } => {
                    self.sign_in = SignInUiState::BrowserPending { auth_url };
                    if !self.is_active() {
                        self.status_line = "Complete sign-in in your browser…".into();
                        self.status_tone = Tone::Info;
                    }
                }
                SignInProgress::DeviceCode {
                    user_code,
                    verification_url,
                } => {
                    if !self.is_active() {
                        self.status_line = format!("Enter code {user_code} in your browser…");
                        self.status_tone = Tone::Info;
                    }
                    self.sign_in = SignInUiState::DeviceCode {
                        user_code,
                        verification_url,
                    };
                }
                SignInProgress::Exchanging => {
                    self.sign_in = SignInUiState::Exchanging;
                    if !self.is_active() {
                        self.status_line = "Completing ChatGPT sign-in…".into();
                        self.status_tone = Tone::Info;
                    }
                }
            },
            BarEvent::SignInSucceeded(summary) => {
                let label = summary.display_label();
                self.auth_status = AuthStatus::SignedIn(summary);
                self.sign_in = SignInUiState::Idle;
                let msg = format!("Signed in as {label}");
                if !self.is_active() {
                    self.status_line = msg.clone();
                    self.status_tone = Tone::Info;
                }
                self.push_log(LogKind::Status, msg);
            }
            BarEvent::SignInFailed(err) => {
                self.sign_in = SignInUiState::Error(err.clone());
                let msg = format!("Sign-in failed: {err}");
                self.status_line = msg.clone();
                self.status_tone = Tone::Error;
                self.push_log(LogKind::Error, msg);
            }
            BarEvent::SignInCancelled => {
                self.sign_in = SignInUiState::Idle;
                if !self.is_active() {
                    self.status_line = "Sign-in canceled".into();
                    self.status_tone = Tone::Info;
                }
            }
            BarEvent::Activate => return Some(self.handle_activate()),
            BarEvent::Tray(cmd) => return Some(self.handle_tray_command(cmd)),
            BarEvent::UpdateCheckResult { manual, result } => match result {
                Ok(UpdateCheckOutcome::UpToDate { current, .. }) => {
                    self.update = UpdateUiState::UpToDate {
                        version: current.to_string(),
                    };
                    if manual && !self.is_active() {
                        self.status_line = format!("Freefall v{current} is up to date");
                        self.status_tone = Tone::Info;
                    }
                }
                Ok(UpdateCheckOutcome::Available {
                    release,
                    install_kind,
                    ..
                }) => {
                    let prev_dismissed = matches!(
                        &self.update,
                        UpdateUiState::Available {
                            release: prev,
                            dismissed: true,
                            ..
                        } if prev.tag == release.tag
                    );
                    let dismissed = !manual && prev_dismissed;
                    let msg = format!("Update available: Freefall {}", release.tag);
                    self.push_log(LogKind::Status, msg);
                    self.update = UpdateUiState::Available {
                        release,
                        install_kind,
                        dismissed,
                    };
                }
                Err(err) => {
                    if manual {
                        let msg = format!("Update check failed: {err}");
                        self.push_log(LogKind::Error, msg.clone());
                        if !self.is_active() {
                            self.status_line = msg;
                            self.status_tone = Tone::Warning;
                        }
                        self.update = UpdateUiState::Error {
                            message: err,
                            release: None,
                            install_kind: None,
                        };
                    } else if matches!(self.update, UpdateUiState::Checking { .. }) {
                        self.update = UpdateUiState::Idle;
                    }
                }
            },
            BarEvent::UpdateProgress(progress) => match progress {
                UpdateProgress::FetchingChecksums => {}
                UpdateProgress::Downloading { downloaded, total } => {
                    if let UpdateUiState::Downloading {
                        downloaded: cur,
                        total: cur_total,
                        ..
                    } = &mut self.update
                    {
                        *cur = downloaded;
                        *cur_total = total;
                    }
                }
                UpdateProgress::Verifying => {
                    if let UpdateUiState::Downloading {
                        release,
                        install_kind,
                        ..
                    } = &self.update
                    {
                        self.update = UpdateUiState::Verifying {
                            release: release.clone(),
                            install_kind: install_kind.clone(),
                        };
                    }
                }
                UpdateProgress::Launching => {
                    let tag = match &self.update {
                        UpdateUiState::Downloading { release, .. }
                        | UpdateUiState::Verifying { release, .. }
                        | UpdateUiState::Available { release, .. } => release.tag.clone(),
                        _ => String::new(),
                    };
                    self.update = UpdateUiState::Installing { tag };
                }
            },
            BarEvent::UpdateReadyToExit { tag } => {
                self.push_log(
                    LogKind::Status,
                    format!("Launching Freefall {tag} updater and restarting…"),
                );
                self.update = UpdateUiState::Installing { tag };
                return Some(TrayCommandEffect {
                    action: Some(BarAction::Shutdown),
                    quit: true,
                    ..TrayCommandEffect::none()
                });
            }
            BarEvent::UpdateInteractiveLaunched { tag } => {
                let msg = format!("Launched Freefall {tag} Windows installer");
                self.push_log(LogKind::Status, msg.clone());
                if !self.is_active() {
                    self.status_line = msg;
                    self.status_tone = Tone::Info;
                }
                self.update = UpdateUiState::Idle;
            }
            BarEvent::UpdateFailed {
                message,
                release,
                install_kind,
            } => {
                let msg = format!("Update failed: {message}");
                self.push_log(LogKind::Error, msg.clone());
                if !self.is_active() {
                    self.status_line = msg;
                    self.status_tone = Tone::Error;
                }
                self.update = UpdateUiState::Error {
                    message,
                    release: release.map(|r| *r),
                    install_kind,
                };
            }
            #[cfg(target_os = "linux")]
            BarEvent::LayerShellSupport(available) => {
                self.layer_shell_available = available;
            }
        }
        None
    }
}

struct ActiveSession {
    control: mpsc::Sender<ControlCommand>,
    has_mic: bool,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

struct PreviewOverlay {
    renderer: Renderer,
    screen: Screen,
}

async fn clear_preview(preview: &mut Option<PreviewOverlay>) {
    if let Some(p) = preview.as_ref() {
        let _ = p
            .renderer
            .apply(&json!({"type": "annotations.clear"}))
            .await;
        let _ = p.renderer.status("", Tone::Info).await;
        let _ = p.renderer.set_visible(true).await;
    }
}

async fn drop_preview(preview: &mut Option<PreviewOverlay>) {
    if let Some(p) = preview.take() {
        let _ = p.renderer.reset().await;
    }
}

fn emit(
    tx: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    event: BarEvent,
) {
    let _ = tx.send(event);
    if let Some(ctx) = repaint.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

fn emit_session(
    tx: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    event: SessionEvent,
) {
    emit(tx, repaint, BarEvent::Session(event));
}

async fn stop_active(active: &mut Option<ActiveSession>) {
    if let Some(session) = active.take() {
        session.cancel.cancel();
        let _ = session.control.try_send(ControlCommand::Disconnect);
        let _ = tokio::time::timeout(Duration::from_secs(4), session.task).await;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DriverPrefs {
    system_audio: bool,
    overlay: bool,
    hyprland_bindings: bool,
    monitors: Monitors,
    session_context: Option<String>,
    clear_context_on_disconnect: bool,
}

impl DriverPrefs {
    fn from_options(opts: &Options) -> Self {
        Self {
            system_audio: opts.system_audio(),
            overlay: opts.overlay() && opts.mode != Mode::Android,
            hyprland_bindings: opts.share_hyprland_bindings(),
            monitors: opts.monitors(),
            session_context: opts.session_context().map(ToOwned::to_owned),
            clear_context_on_disconnect: false,
        }
    }

    fn set_session_context(&mut self, context: Option<String>) {
        self.session_context = context
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    fn on_session_disconnected(&mut self) {
        if self.clear_context_on_disconnect {
            self.session_context = None;
        }
    }

    fn session_options(&self, base_opts: &Options, prompt: Option<String>, mic: bool) -> Options {
        let mut session_opts = base_opts.clone();
        session_opts.set_mic(mic);
        session_opts.set_system_audio(self.system_audio);
        session_opts.set_overlay(self.overlay);
        session_opts.set_share_hyprland_bindings(self.hyprland_bindings);
        session_opts.set_monitors(self.monitors.clone());
        session_opts.set_prompt(prompt);
        session_opts.set_session_context(self.session_context.clone());
        session_opts
    }

    fn wake_session_options(&self, base_opts: &Options) -> Options {
        self.session_options(base_opts, None, true)
    }
}

fn start_session(
    session_opts: Options,
    trace: &Trace,
    events: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
    state_notify: &mpsc::UnboundedSender<ConnectionState>,
) -> Option<ActiveSession> {
    #[cfg(not(windows))]
    if (session_opts.mic() || session_opts.system_audio())
        && crate::options::executable("pacat").is_none()
    {
        emit_session(
            events,
            repaint,
            SessionEvent::Log("Install pacat for microphone or system audio capture".into()),
        );
        emit_session(
            events,
            repaint,
            SessionEvent::State(ConnectionState::Disconnected),
        );
        let _ = state_notify.send(ConnectionState::Disconnected);
        return None;
    }

    let has_mic = session_opts.mic();
    let (ctrl_tx, ctrl_rx) = mpsc::channel(32);
    let cancel = CancellationToken::new();
    let cancel_child = cancel.clone();
    let trace_clone = trace.clone();
    let events_clone = events.clone();
    let repaint_clone = repaint.clone();
    let state_notify_open = state_notify.clone();

    // Forward SessionEvents while waking the egui viewport immediately.
    let (inner_tx, mut inner_rx) = mpsc::unbounded_channel();
    let forward_events = events.clone();
    let forward_repaint = repaint.clone();
    let state_notify_fwd = state_notify.clone();
    tokio::spawn(async move {
        while let Some(ev) = inner_rx.recv().await {
            if let SessionEvent::State(state) = ev {
                let _ = state_notify_fwd.send(state);
            }
            emit_session(&forward_events, &forward_repaint, ev);
        }
    });

    let task = tokio::spawn(async move {
        emit_session(
            &events_clone,
            &repaint_clone,
            SessionEvent::State(ConnectionState::Connecting),
        );
        let opened = tokio::select! {
            biased;
            _ = cancel_child.cancelled() => return,
            opened = Backend::open(&session_opts) => opened,
        };
        let backend = match opened {
            Ok(backend) => backend,
            Err(e) => {
                emit_session(
                    &events_clone,
                    &repaint_clone,
                    SessionEvent::Log(format!("Backend error: {e:#}")),
                );
                emit_session(
                    &events_clone,
                    &repaint_clone,
                    SessionEvent::State(ConnectionState::Disconnected),
                );
                let _ = state_notify_open.send(ConnectionState::Disconnected);
                return;
            }
        };
        let has_desktop_overlay = backend.renderer.is_some()
            && !matches!(session_opts.mode, Mode::Sandbox | Mode::Android)
            && !session_opts.ios_text_only();
        emit(
            &events_clone,
            &repaint_clone,
            BarEvent::LiveOverlay(has_desktop_overlay.then_some(true)),
        );
        let result = match session_opts.transport() {
            Transport::Rust => {
                crate::native::run_controlled(
                    &session_opts,
                    backend,
                    trace_clone,
                    ctrl_rx,
                    inner_tx,
                    cancel_child,
                )
                .await
            }
            Transport::Chrome => {
                crate::browser::run_controlled(
                    &session_opts,
                    backend,
                    trace_clone,
                    ctrl_rx,
                    inner_tx,
                    cancel_child,
                )
                .await
            }
        };
        if let Err(e) = result {
            eprintln!("[BAR] Session ended with error: {e:#}");
        }
    });

    emit(events, repaint, BarEvent::LiveMic(has_mic.then_some(true)));
    Some(ActiveSession {
        control: ctrl_tx,
        has_mic,
        cancel,
        task,
    })
}

struct ActiveSignIn {
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

async fn stop_sign_in(active: &mut Option<ActiveSignIn>) {
    if let Some(sign_in) = active.take() {
        sign_in.cancel.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(2), sign_in.task).await;
    }
}

async fn cancel_auth_probe(probe: &mut Option<tokio::task::JoinHandle<()>>) {
    if let Some(task) = probe.take() {
        task.abort();
        // Drain the previous probe before emitting a change of account.
        let _ = task.await;
    }
}

fn reload_accounts_with(
    requested: &mut Option<String>,
    load: impl Fn(Option<&str>) -> Result<auth::Accounts>,
) -> (Option<auth::Accounts>, Option<String>) {
    match load(requested.as_deref()) {
        Ok(accounts) => (Some(accounts), None),
        Err(err) if requested.is_some() => match load(None) {
            Ok(fallback) => {
                *requested = None;
                (Some(fallback), Some(format!("{err:#}")))
            }
            Err(_) => (None, Some(format!("{err:#}"))),
        },
        Err(err) => (None, Some(format!("{err:#}"))),
    }
}

fn spawn_auth_probe(
    accounts: &auth::Accounts,
    events: &mpsc::UnboundedSender<BarEvent>,
    repaint: &Arc<Mutex<Option<egui::Context>>>,
) -> tokio::task::JoinHandle<()> {
    let accounts = accounts.clone();
    let events = events.clone();
    let repaint = repaint.clone();
    tokio::spawn(async move {
        let status = auth::inspect_status_for(&accounts).await;
        emit(&events, &repaint, BarEvent::AuthStatus(status));
    })
}

fn spawn_driver(
    runtime: &Handle,
    mut base_opts: Options,
    trace: Trace,
    mut actions: mpsc::UnboundedReceiver<BarAction>,
    events: mpsc::UnboundedSender<BarEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    relaunch_after_exit: Arc<Mutex<Option<PathBuf>>>,
) -> tokio::task::JoinHandle<()> {
    runtime.spawn(async move {
        let mut active: Option<ActiveSession> = None;
        let mut active_sign_in: Option<ActiveSignIn> = None;
        let mut auth_probe: Option<tokio::task::JoinHandle<()>> =
            Some(spawn_auth_probe(&base_opts.accounts, &events, &repaint));
        let mut preview: Option<PreviewOverlay> = None;
        let mut wake_cfg = base_opts.wake_config();
        let mut wake: Option<WakeHandle> = None;
        let (wake_tx, mut wake_rx) = mpsc::unbounded_channel::<WakeEvent>();
        let (state_tx, mut state_rx) = mpsc::unbounded_channel::<ConnectionState>();
        let mut prefs = DriverPrefs::from_options(&base_opts);
        let mut auto_update_enabled = !cfg!(test) && base_opts.auto_update();
        let update_timer = tokio::time::sleep(AUTO_CHECK_INITIAL_DELAY);
        tokio::pin!(update_timer);
        let mut update_task: Option<tokio::task::JoinHandle<()>> = None;

        if base_opts.wake_word_enabled() {
            wake = Some(WakeHandle::start(
                wake_cfg.clone(),
                base_opts.mic_device(),
                WakePhase::Standby,
                wake_tx.clone(),
            ));
        }

        #[cfg(windows)]
        if base_opts.mode == Mode::Windows {
            let (tx, wake_ui) = (events.clone(), repaint.clone());
            tokio::spawn(async move {
                if let Ok(list) = crate::backend::capture::Monitor::list_windows().await {
                    emit(&tx, &wake_ui, BarEvent::WindowsMonitors(list));
                }
            });
        }

        #[cfg(target_os = "linux")]
        if matches!(detected_compositor(base_opts.mode), Compositor::KdeWayland | Compositor::GenericWayland) {
            let (tx, wake_ui) = (events.clone(), repaint.clone());
            std::thread::spawn(move || {
                let available = crate::overlay::layer_shell_version().is_ok();
                emit(&tx, &wake_ui, BarEvent::LayerShellSupport(available));
            });
        }

        loop {
            if active.as_ref().is_some_and(|s| s.task.is_finished()) {
                active = None;
                prefs.on_session_disconnected();
                if let Some(w) = &wake {
                    w.set_phase(WakePhase::Standby);
                }
            }

            tokio::select! {
                () = &mut update_timer, if auto_update_enabled => {
                    update_timer
                        .as_mut()
                        .reset(tokio::time::Instant::now() + AUTO_CHECK_INTERVAL);
                    if update_task
                        .as_ref()
                        .is_none_or(tokio::task::JoinHandle::is_finished)
                    {
                        let events_bg = events.clone();
                        let repaint_bg = repaint.clone();
                        update_task = Some(tokio::spawn(async move {
                            let result = update::check_for_update()
                                .await
                                .map_err(|e| format!("{e:#}"));
                            emit(
                                &events_bg,
                                &repaint_bg,
                                BarEvent::UpdateCheckResult {
                                    manual: false,
                                    result,
                                },
                            );
                        }));
                    }
                }
                state = state_rx.recv() => {
                    if let Some(state) = state {
                        match state {
                            ConnectionState::Connected => {
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Active);
                                    if wake_cfg.chimes {
                                        play_chime(Chime::Ready, base_opts.speaker_device());
                                    }
                                }
                            }
                            ConnectionState::Disconnected => {
                                if let Some(session) = active.take() {
                                    let _ =
                                        tokio::time::timeout(Duration::from_secs(2), session.task)
                                            .await;
                                    prefs.on_session_disconnected();
                                }
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Standby);
                                }
                                cancel_auth_probe(&mut auth_probe).await;
                                auth_probe = Some(spawn_auth_probe(&base_opts.accounts, &events, &repaint));
                            }
                            ConnectionState::Connecting => {
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Active);
                                }
                            }
                            ConnectionState::Demo => {}
                        }
                    }
                }
                wake_ev = wake_rx.recv() => {
                    let Some(wake_ev) = wake_ev else {
                        continue;
                    };
                    if wake.is_none() {
                        continue;
                    }
                    match wake_ev {
                        WakeEvent::Status(text) => {
                            emit(&events, &repaint, BarEvent::WakeStatus { listening: false, text });
                        }
                        WakeEvent::Listening => {
                            let text = format!(
                                "Listening locally for “{}”",
                                wake_cfg.primary_start_phrase()
                            );
                            emit(&events, &repaint, BarEvent::WakeStatus { listening: true, text });
                        }
                        WakeEvent::MicLevel(level) => {
                            if active.is_none() {
                                emit(&events, &repaint, BarEvent::WakeMicLevel(level));
                            }
                        }
                        WakeEvent::Error(err) => {
                            if let Some(w) = wake.take() {
                                w.stop().await;
                            }
                            emit(&events, &repaint, BarEvent::WakeError(err));
                        }
                        WakeEvent::Triggered(det) => match det.kind {
                            WakeKind::Start if active.is_none() => {
                                drop_preview(&mut preview).await;
                                if wake_cfg.chimes {
                                    play_chime(Chime::Wake, base_opts.speaker_device());
                                }
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Active);
                                }
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Status {
                                        text: format!("Heard “{}” — connecting…", det.phrase),
                                        tone: Tone::Info,
                                    },
                                );
                                let session_opts = prefs.wake_session_options(&base_opts);
                                active = start_session(
                                    session_opts,
                                    &trace,
                                    &events,
                                    &repaint,
                                    &state_tx,
                                );
                                if active.is_none()
                                    && let Some(w) = &wake
                                {
                                    w.set_phase(WakePhase::Standby);
                                }
                            }
                            WakeKind::Stop if active.is_some() => {
                                if wake_cfg.chimes {
                                    play_chime(Chime::Stop, base_opts.speaker_device());
                                }
                                stop_active(&mut active).await;
                                prefs.on_session_disconnected();
                                drop_preview(&mut preview).await;
                                if let Some(w) = &wake {
                                    w.set_phase(WakePhase::Standby);
                                }
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::State(ConnectionState::Disconnected),
                                );
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Status {
                                        text: format!(
                                            "Heard “{}” — session stopped, input released, overlay cleared",
                                            det.phrase
                                        ),
                                        tone: Tone::Warning,
                                    },
                                );
                            }
                            _ => {}
                        },
                    }
                }
                action = actions.recv() => {
                    let Some(action) = action else {
                        break;
                    };
                    match action {
                        BarAction::Connect {
                            prompt,
                            mic,
                            system_audio,
                            overlay,
                            hyprland_bindings,
                            monitors,
                            session_context,
                        } => {
                            prefs.system_audio = system_audio;
                            prefs.overlay = overlay;
                            prefs.hyprland_bindings = hyprland_bindings;
                            prefs.monitors = monitors;
                            prefs.set_session_context(session_context);
                            stop_active(&mut active).await;
                            drop_preview(&mut preview).await;
                            if let Some(w) = &wake {
                                w.set_phase(WakePhase::Active);
                            }
                            let session_opts = prefs.session_options(&base_opts, prompt, mic);
                            active = start_session(
                                session_opts,
                                &trace,
                                &events,
                                &repaint,
                                &state_tx,
                            );
                            if active.is_none()
                                && let Some(w) = &wake
                            {
                                w.set_phase(WakePhase::Standby);
                            }
                        }
                        BarAction::BarInput => {
                            if let Some(session) = &active {
                                let _ = session.control.try_send(ControlCommand::BarInput);
                            }
                        }
                        BarAction::SendText(text) => {
                            if let Some(session) = &active
                                && session
                                    .control
                                    .send(ControlCommand::SubmitText(text))
                                    .await
                                    .is_err()
                            {
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Session is no longer accepting input".into()),
                                );
                            }
                        }
                        BarAction::UpdateSessionContext(context) => {
                            prefs.set_session_context(context);
                        }
                        BarAction::SetClearContextOnDisconnect(clear) => {
                            prefs.clear_context_on_disconnect = clear;
                        }
                        BarAction::InjectSessionContext(context) => {
                            prefs.set_session_context(Some(context.clone()));
                            if let Some(session) = &active
                                && session
                                    .control
                                    .send(ControlCommand::UpdateSessionContext(context))
                                    .await
                                    .is_err()
                            {
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log(
                                        "Session is no longer accepting context updates".into(),
                                    ),
                                );
                            }
                        }
                        BarAction::ConfirmResponse {
                            command_id,
                            approved,
                        } => {
                            if let Some(session) = &active
                                && session
                                    .control
                                    .send(ControlCommand::ConfirmResponse {
                                        command_id,
                                        approved,
                                    })
                                    .await
                                    .is_err()
                            {
                                emit_session(&events, &repaint, SessionEvent::ConfirmPrompt(None));
                            }
                        }
                        BarAction::SetMic(enabled) => {
                            if let Some(session) = &active
                                && session.has_mic
                            {
                                let live = session.control.send(ControlCommand::Mic(enabled)).await.is_ok();
                                emit(&events, &repaint, BarEvent::LiveMic(live.then_some(enabled)));
                            }
                        }
                        BarAction::SetOverlayVisible(visible) => {
                            if let Some(session) = &active {
                                if session
                                    .control
                                    .send(ControlCommand::SetOverlayVisible(visible))
                                    .await
                                    .is_err()
                                {
                                    emit(&events, &repaint, BarEvent::LiveOverlay(None));
                                }
                            } else if let Some(p) = &preview {
                                match p.renderer.set_visible(visible).await {
                                    Ok(()) => {
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::OverlayVisible(visible),
                                        );
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Status {
                                                text: if visible {
                                                    "Overlay ink shown".into()
                                                } else {
                                                    "Overlay ink hidden".into()
                                                },
                                                tone: Tone::Info,
                                            },
                                        );
                                    }
                                    Err(e) => {
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::OverlayVisible(!visible),
                                        );
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Log(format!(
                                                "Overlay visibility failed: {e:#}"
                                            )),
                                        );
                                    }
                                }
                            } else {
                                emit(&events, &repaint, BarEvent::LiveOverlay(None));
                            }
                        }
                        BarAction::Disconnect | BarAction::EmergencyStop => {
                            let had_active = active.is_some();
                            stop_active(&mut active).await;
                            if had_active {
                                prefs.on_session_disconnected();
                            }
                            drop_preview(&mut preview).await;
                            if let Some(w) = &wake {
                                w.set_phase(WakePhase::Standby);
                            }
                            emit_session(
                                &events,
                                &repaint,
                                SessionEvent::State(ConnectionState::Disconnected),
                            );
                        }
                        BarAction::SetWakeWord(enabled) => {
                            if enabled {
                                if wake.is_none() {
                                    let phase = if active.is_some() {
                                        WakePhase::Active
                                    } else {
                                        WakePhase::Standby
                                    };
                                    wake = Some(WakeHandle::start(
                                        wake_cfg.clone(),
                                        base_opts.mic_device(),
                                        phase,
                                        wake_tx.clone(),
                                    ));
                                }
                            } else if let Some(w) = wake.take() {
                                w.stop().await;
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Wake-word listener stopped".into()),
                                );
                            }
                        }
                        BarAction::PlannerReview(change) => {
                            if let Some(session) = &active {
                                let _ = session.control.send(ControlCommand::PlannerReview(change)).await;
                            }
                        }
                        BarAction::ApplyConfig(cfg) => {
                            let prev_text_only = base_opts.planner_text_only();
                            let prev_overlay =
                                base_opts.overlay() && base_opts.mode != Mode::Android;
                            let prev_system_audio = base_opts.system_audio();
                            let prev_hyprland_bindings = base_opts.share_hyprland_bindings();
                            let prev_monitors = base_opts.monitors();
                            let mut prev_wake = wake_cfg.clone();
                            let prev_mic_device = base_opts.mic_device();
                            #[cfg(target_os = "linux")]
                            let old_typewriter = base_opts.typewriter_enabled();
                            if let Some(session) = &active
                                && base_opts.loaded_config.planner != cfg.planner
                            {
                                let defaults = PlannerConfig::default();
                                let previous = base_opts.loaded_config.planner.as_ref().unwrap_or(&defaults);
                                let next = cfg.planner.as_ref().unwrap_or(&defaults);
                                if previous.interval_seconds != next.interval_seconds {
                                    let _ = session.control.send(ControlCommand::PlannerReview(
                                        ReviewChange::IntervalSeconds(next.interval_seconds)
                                    )).await;
                                }
                                if previous.review_on_report != next.review_on_report {
                                    let _ = session.control.send(ControlCommand::PlannerReview(
                                        ReviewChange::ReviewOnReport(next.review_on_report)
                                    )).await;
                                }
                            }
                            base_opts.apply_config(&cfg);
                            let next_auto_update = !cfg!(test) && base_opts.auto_update();
                            if next_auto_update && !auto_update_enabled {
                                update_timer
                                    .as_mut()
                                    .reset(tokio::time::Instant::now() + AUTO_CHECK_INITIAL_DELAY);
                            }
                            auto_update_enabled = next_auto_update;
                            #[cfg(target_os = "linux")]
                            if old_typewriter != base_opts.typewriter_enabled()
                                && detected_compositor(base_opts.mode).uses_wayland_layer_shell()
                            {
                                let enabled = base_opts.typewriter_enabled();
                                if let Some(session) = &active {
                                    let _ = session.control.send(ControlCommand::Typewriter(enabled)).await;
                                }
                                if let Some(p) = &preview
                                    && p.renderer.set_typewriter(enabled).await.is_err()
                                {
                                    drop_preview(&mut preview).await;
                                }
                            }

                            let new_overlay =
                                base_opts.overlay() && base_opts.mode != Mode::Android;
                            let new_system_audio = base_opts.system_audio();
                            let new_hyprland_bindings = base_opts.share_hyprland_bindings();
                            let new_monitors = base_opts.monitors();
                            let new_mic_device = base_opts.mic_device();
                            wake_cfg = base_opts.wake_config();

                            let audio_defaults_changed = prev_text_only != base_opts.planner_text_only();
                            if audio_defaults_changed {
                                prev_wake.enabled = wake.is_some();
                            }
                            if audio_defaults_changed || (active.is_none() && new_system_audio != prev_system_audio) {
                                prefs.system_audio = new_system_audio;
                            }
                            if active.is_none() {
                                if new_overlay != prev_overlay {
                                    prefs.overlay = new_overlay;
                                }
                                if new_hyprland_bindings != prev_hyprland_bindings {
                                    prefs.hyprland_bindings = new_hyprland_bindings;
                                }
                                if new_monitors != prev_monitors {
                                    prefs.monitors = new_monitors;
                                    drop_preview(&mut preview).await;
                                }
                            }
                            match plan_wake_update(
                                wake.is_some(),
                                &prev_wake,
                                prev_mic_device.as_deref(),
                                &wake_cfg,
                                new_mic_device.as_deref(),
                            ) {
                                WakeUpdate::Keep => {}
                                WakeUpdate::Start | WakeUpdate::Restart => {
                                    if let Some(old) = wake.take() {
                                        old.stop().await;
                                    }
                                    let phase = if active.is_some() {
                                        WakePhase::Active
                                    } else {
                                        WakePhase::Standby
                                    };
                                    wake = Some(WakeHandle::start(
                                        wake_cfg.clone(),
                                        new_mic_device,
                                        phase,
                                        wake_tx.clone(),
                                    ));
                                }
                                WakeUpdate::Stop => {
                                    if let Some(old) = wake.take() {
                                        old.stop().await;
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Log("Wake-word listener stopped".into()),
                                        );
                                    }
                                }
                            }
                        }
                        BarAction::RefreshAudioDevices => {
                            let tx = events.clone();
                            let wake_ui = repaint.clone();
                            tokio::task::spawn_blocking(move || {
                                let list = enumerate_devices();
                                emit(&tx, &wake_ui, BarEvent::AudioDevices(list));
                            });
                        }
                        BarAction::UpdatePrefs {
                            system_audio,
                            overlay,
                            hyprland_bindings,
                            monitors,
                        } => {
                            prefs.system_audio = system_audio;
                            prefs.overlay = overlay;
                            prefs.hyprland_bindings = hyprland_bindings;
                            if prefs.monitors != monitors {
                                prefs.monitors = monitors;
                                drop_preview(&mut preview).await;
                            }
                        }
                        BarAction::RefreshMonitors => {
                            #[cfg(windows)]
                            {
                                let (tx, wake_ui) = (events.clone(), repaint.clone());
                                tokio::spawn(async move {
                                    match crate::backend::capture::Monitor::list_windows().await {
                                        Ok(list) => emit(&tx, &wake_ui, BarEvent::WindowsMonitors(list)),
                                        Err(e) => emit_session(
                                            &tx,
                                            &wake_ui,
                                            SessionEvent::Log(format!("Monitor refresh failed: {e:#}")),
                                        ),
                                    }
                                });
                            }
                        }
                        BarAction::TestOverlay { overlay } => {
                            if !overlay {
                                emit_session(
                                    &events,
                                    &repaint,
                                    SessionEvent::Log("Enable Overlay toggle to test ink".into()),
                                );
                                continue;
                            }
                            if let Some(session) = &active {
                                if session.control.send(ControlCommand::TestOverlay).await.is_err() {
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::Log("Overlay test failed: session ended".into()),
                                    );
                                }
                                continue;
                            }
                            if preview.is_none() {
                                let mut preview_opts = base_opts.clone();
                                preview_opts.set_overlay(overlay);
                                preview_opts.set_monitors(prefs.monitors.clone());
                                match demo::open_preview_renderer(&preview_opts).await {
                                    Ok((renderer, screen, true)) => {
                                        emit_session(&events, &repaint, SessionEvent::Log("Desktop overlay ready".into()));
                                        preview = Some(PreviewOverlay {
                                            renderer,
                                            screen,
                                        });
                                    }
                                    Ok((_, _, false)) => {
                                        emit_session(&events, &repaint, SessionEvent::Log(
                                            "Overlay test failed: no desktop overlay available".into(),
                                        ));
                                        continue;
                                    }
                                    Err(e) => {
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Log(format!("Overlay error: {e:#}")),
                                        );
                                        continue;
                                    }
                                }
                            }
                            if let Some(p) = preview.as_ref() {
                                let _ = p.renderer.set_visible(true).await;
                                let _ = p
                                    .renderer
                                    .status("freefall Overlay Test — click right through", Tone::Info)
                                    .await;
                                if let Err(e) = demo::draw_sample_overlay(&p.renderer, p.screen).await {
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::Log(format!("Overlay test failed: {e:#}")),
                                    );
                                    drop_preview(&mut preview).await;
                                } else {
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::State(ConnectionState::Demo),
                                    );
                                    emit(&events, &repaint, BarEvent::LiveOverlay(Some(true)));
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::Log(
                                            "Rendered sample click-through ink overlay".into(),
                                        ),
                                    );
                                }
                            }
                        }
                        BarAction::ClearOverlay => {
                            if let Some(session) = &active {
                                let _ = session.control.send(ControlCommand::ClearOverlay).await;
                            }
                            clear_preview(&mut preview).await;
                            emit_session(&events, &repaint, SessionEvent::Cleared);
                        }
                        BarAction::RunDiagnostics => {
                            let accounts = base_opts.accounts.clone();
                            let wake_model_dir = base_opts.wake_config().model_dir;
                            let events = events.clone();
                            let repaint = repaint.clone();
                            tokio::spawn(async move {
                                let report = crate::protocol::probe_report_for(
                                    wake_model_dir.as_deref(), Some(&accounts),
                                )
                                .await;
                                emit(
                                    &events,
                                    &repaint,
                                    BarEvent::DiagnosticsReport(Box::new(report)),
                                );
                            });
                        }
                        BarAction::StartSignIn(method) => {
                            cancel_auth_probe(&mut auth_probe).await;
                            let accounts = base_opts.accounts.clone();
                            stop_sign_in(&mut active_sign_in).await;
                            let cancel = CancellationToken::new();
                            let cancel_child = cancel.clone();
                            let events_bg = events.clone();
                            let repaint_bg = repaint.clone();
                            let task = tokio::spawn(async move {
                                let progress_events = events_bg.clone();
                                let progress_repaint = repaint_bg.clone();
                                let outcome = auth::sign_in_for(
                                    &accounts, method,
                                    cancel_child.clone(),
                                    move |progress| {
                                        emit(
                                            &progress_events,
                                            &progress_repaint,
                                            BarEvent::SignInProgress(progress),
                                        );
                                    },
                                )
                                .await;
                                match outcome {
                                    Ok(summary) => {
                                        emit(
                                            &events_bg,
                                            &repaint_bg,
                                            BarEvent::SignInSucceeded(summary),
                                        );
                                    }
                                    Err(_) if cancel_child.is_cancelled() => {
                                        emit(&events_bg, &repaint_bg, BarEvent::SignInCancelled);
                                    }
                                    Err(e) => {
                                        emit(
                                            &events_bg,
                                            &repaint_bg,
                                            BarEvent::SignInFailed(format!("{e:#}")),
                                        );
                                        let status = auth::inspect_status_for(&accounts).await;
                                        emit(&events_bg, &repaint_bg, BarEvent::AuthStatus(status));
                                    }
                                }
                            });
                            active_sign_in = Some(ActiveSignIn { cancel, task });
                        }
                        BarAction::CancelSignIn => {
                            stop_sign_in(&mut active_sign_in).await;
                            emit(&events, &repaint, BarEvent::SignInCancelled);
                        }
                        BarAction::SignOut => {
                            stop_sign_in(&mut active_sign_in).await;
                            match auth::sign_out_for(&base_opts.accounts) {
                                Ok(removed) => {
                                    if removed {
                                        emit_session(
                                            &events,
                                            &repaint,
                                            SessionEvent::Log("Signed out of Freefall".into()),
                                        );
                                    }
                                }
                                Err(e) => {
                                    emit_session(
                                        &events,
                                        &repaint,
                                        SessionEvent::Status {
                                            text: format!("Sign-out failed: {e:#}"),
                                            tone: Tone::Error,
                                        },
                                    );
                                }
                            }
                            cancel_auth_probe(&mut auth_probe).await;
                            auth_probe = Some(spawn_auth_probe(&base_opts.accounts, &events, &repaint));
                        }
                        action @ (BarAction::RefreshAuth | BarAction::EditAccount(_)) => {
                            let busy = active.is_some()
                                || active_sign_in
                                    .as_ref()
                                    .is_some_and(|s| !s.task.is_finished());
                            let (next, error) = match action {
                                BarAction::EditAccount(_) if busy => (
                                    None,
                                    Some(
                                        "Disconnect or finish signing in before switching accounts."
                                            .into(),
                                    ),
                                ),
                                BarAction::EditAccount(edit) => {
                                    match base_opts.accounts.edit(edit) {
                                        Ok(accounts) => {
                                            base_opts.account = None;
                                            (Some(accounts), None)
                                        }
                                        Err(e) => (None, Some(format!("{e:#}"))),
                                    }
                                }
                                _ if busy => (Some(base_opts.accounts.clone()), None),
                                _ => reload_accounts_with(&mut base_opts.account, |name| {
                                    auth::Accounts::load(name, false)
                                }),
                            };
                            if let Some(accounts) = next {
                                cancel_auth_probe(&mut auth_probe).await;
                                base_opts.accounts = accounts.clone();
                                emit(&events, &repaint, BarEvent::AccountsChanged(Ok(accounts)));
                                auth_probe =
                                    Some(spawn_auth_probe(&base_opts.accounts, &events, &repaint));
                            }
                            if let Some(err) = error {
                                emit(&events, &repaint, BarEvent::AccountsChanged(Err(err)));
                            }
                        }
                        BarAction::CheckForUpdates { manual } => {
                            if update_task
                                .as_ref()
                                .is_none_or(tokio::task::JoinHandle::is_finished)
                            {
                                let events_bg = events.clone();
                                let repaint_bg = repaint.clone();
                                update_task = Some(tokio::spawn(async move {
                                    let result = update::check_for_update()
                                        .await
                                        .map_err(|e| format!("{e:#}"));
                                    emit(
                                        &events_bg,
                                        &repaint_bg,
                                        BarEvent::UpdateCheckResult { manual, result },
                                    );
                                }));
                            }
                        }
                        BarAction::InstallUpdate {
                            release,
                            install_kind,
                        } => {
                            if active.is_some() {
                                emit(
                                    &events,
                                    &repaint,
                                    BarEvent::UpdateFailed {
                                        message: "Stop the active session before installing an update."
                                            .into(),
                                        release: Some(release),
                                        install_kind: Some(install_kind),
                                    },
                                );
                            } else if update_task
                                .as_ref()
                                .is_none_or(tokio::task::JoinHandle::is_finished)
                            {
                                let events_bg = events.clone();
                                let repaint_bg = repaint.clone();
                                let relaunch_slot = relaunch_after_exit.clone();
                                update_task = Some(tokio::spawn(async move {
                                    let progress_events = events_bg.clone();
                                    let progress_repaint = repaint_bg.clone();
                                    let staged = match update::download_and_verify_update(
                                        &release,
                                        move |progress| {
                                            emit(
                                                &progress_events,
                                                &progress_repaint,
                                                BarEvent::UpdateProgress(progress),
                                            );
                                        },
                                    )
                                    .await
                                    {
                                        Ok(path) => path,
                                        Err(e) => {
                                            emit(
                                                &events_bg,
                                                &repaint_bg,
                                                BarEvent::UpdateFailed {
                                                    message: format!("{e:#}"),
                                                    release: Some(release),
                                                    install_kind: Some(install_kind),
                                                },
                                            );
                                            return;
                                        }
                                    };
                                    emit(
                                        &events_bg,
                                        &repaint_bg,
                                        BarEvent::UpdateProgress(UpdateProgress::Launching),
                                    );
                                    let apply_res = match &install_kind {
                                        InstallKind::LinuxAppImage { path } => {
                                            update::replace_appimage_file(&staged, path).map(|()| {
                                                *relaunch_slot.lock().unwrap() = Some(path.clone());
                                                ApplyOutcome::ExitForInstaller
                                            })
                                        }
                                        _ => update::apply_staged_update(
                                            &staged,
                                            &install_kind,
                                            true,
                                        ),
                                    };
                                    match apply_res {
                                        Ok(ApplyOutcome::ExitForInstaller) => {
                                            emit(
                                                &events_bg,
                                                &repaint_bg,
                                                BarEvent::UpdateReadyToExit {
                                                    tag: release.tag.clone(),
                                                },
                                            );
                                        }
                                        Ok(ApplyOutcome::LaunchedInteractiveInstaller) => {
                                            emit(
                                                &events_bg,
                                                &repaint_bg,
                                                BarEvent::UpdateInteractiveLaunched {
                                                    tag: release.tag.clone(),
                                                },
                                            );
                                        }
                                        Err(e) => {
                                            emit(
                                                &events_bg,
                                                &repaint_bg,
                                                BarEvent::UpdateFailed {
                                                    message: format!("{e:#}"),
                                                    release: Some(release),
                                                    install_kind: Some(install_kind),
                                                },
                                            );
                                        }
                                    }
                                }));
                            }
                        }
                        BarAction::Shutdown => {
                            if let Some(task) = update_task.take() {
                                task.abort();
                            }
                            if let Some(probe) = auth_probe.take() {
                                probe.abort();
                            }
                            stop_sign_in(&mut active_sign_in).await;
                            if let Some(w) = wake.take() {
                                w.stop().await;
                            }
                            stop_active(&mut active).await;
                            drop_preview(&mut preview).await;
                            break;
                        }
                    }
                }
            }
        }
        if let Some(task) = update_task.take() {
            task.abort();
        }
        if let Some(probe) = auth_probe.take() {
            probe.abort();
        }
        stop_sign_in(&mut active_sign_in).await;
        if let Some(w) = wake.take() {
            w.stop().await;
        }
        stop_active(&mut active).await;
        drop_preview(&mut preview).await;
    })
}

const BAR_INPUT_THROTTLE: Duration = Duration::from_millis(250);

fn should_emit_bar_input(
    connection: ConnectionState,
    idle_timeout: Option<u32>,
    last: &mut Option<Instant>,
    now: Instant,
) -> bool {
    if idle_timeout.is_none() || connection != ConnectionState::Connected {
        return false;
    }
    if last.is_some_and(|prev| now.saturating_duration_since(prev) < BAR_INPUT_THROTTLE) {
        return false;
    }
    *last = Some(now);
    true
}

struct BarApp {
    state: BarState,
    palette: Palette,
    wordmark_light: egui::TextureHandle,
    wordmark_dark: egui::TextureHandle,
    mark: egui::TextureHandle,
    actions: mpsc::UnboundedSender<BarAction>,
    events: mpsc::UnboundedReceiver<BarEvent>,
    repaint: Arc<Mutex<Option<egui::Context>>>,
    position_tracker: PositionTracker,
    tray: TrayHandle,
    last_tray_state: Option<TrayState>,
    keep_on_top: Option<bool>,
    quitting: bool,
    requested_size: Vec2,
    requested_at: Instant,
    resize_retries: u8,
    prompt_open: bool,
    mic_smoother: MicLevelSmoother,
    last_confirm_id: Option<String>,
    copied_until: Option<(&'static str, Instant)>,
    last_bar_input: Option<Instant>,
    #[cfg(windows)]
    windows_drag: windows_drag::WindowsDragController,
}

impl BarApp {
    #[allow(clippy::too_many_arguments)]
    fn new(
        opts: Options,
        wordmark_light: egui::TextureHandle,
        wordmark_dark: egui::TextureHandle,
        mark: egui::TextureHandle,
        actions: mpsc::UnboundedSender<BarAction>,
        events: mpsc::UnboundedReceiver<BarEvent>,
        repaint: Arc<Mutex<Option<egui::Context>>>,
        state_path: Option<PathBuf>,
        initial_position: Option<BarPosition>,
        tray: TrayHandle,
    ) -> Self {
        let palette = Palette::for_theme(opts.bar_theme());
        let mut state = BarState::new(opts);
        #[cfg(target_os = "linux")]
        if state.compositor == Compositor::X11 {
            state.refresh_x11();
        }
        state.audio_devices_loading = true;
        let _ = actions.send(BarAction::RefreshAudioDevices);
        if let Some(action) = state.initial_action() {
            let _ = actions.send(action);
        }
        #[cfg(target_os = "linux")]
        let keep_on_top =
            (is_x11_window_session() && supports_above().unwrap_or(false)).then_some(false);
        #[cfg(not(target_os = "linux"))]
        let keep_on_top = None;
        let initial_tray = state.tray_state();
        tray.update(initial_tray);
        Self {
            palette,
            keep_on_top,
            state,
            wordmark_light,
            wordmark_dark,
            mark,
            actions,
            events,
            repaint,
            position_tracker: PositionTracker::new(state_path, initial_position),
            tray,
            last_tray_state: Some(initial_tray),
            quitting: false,
            requested_size: Vec2::new(BAR_WIDTH_COMPACT, BAR_HEIGHT_INITIAL),
            requested_at: Instant::now(),
            resize_retries: 0,
            prompt_open: false,
            mic_smoother: MicLevelSmoother::default(),
            last_confirm_id: None,
            copied_until: None,
            last_bar_input: None,
            #[cfg(windows)]
            windows_drag: windows_drag::WindowsDragController::default(),
        }
    }

    fn active_wordmark(&self) -> &egui::TextureHandle {
        if self.palette.dark {
            &self.wordmark_dark
        } else {
            &self.wordmark_light
        }
    }

    fn start_bar_drag(&mut self, handle: &egui::Response) {
        #[cfg(windows)]
        let start_native = || self.windows_drag.start_caption_drag();
        #[cfg(not(windows))]
        let start_native = || NativeDragOutcome::Fallback;
        dispatch_bar_drag(handle, start_native);
    }

    fn apply_saved_config(&mut self, ctx: &egui::Context, cfg: &ConfigFile) {
        let action = self.state.apply_saved_config(cfg);
        let new_palette = Palette::for_theme(self.state.base_opts.bar_theme());
        if new_palette.dark != self.palette.dark {
            self.palette = new_palette;
            configure_visuals(ctx, &self.palette);
        }
        self.dispatch(action);
        ctx.request_repaint();
    }

    fn save_settings_now(&mut self, ctx: &egui::Context) {
        if let Some(cfg) = self.state.settings.save_now() {
            self.apply_saved_config(ctx, &cfg);
        }
    }

    fn flush_settings(&mut self, ctx: &egui::Context) {
        if self.state.settings.dirty_since.is_some() {
            self.save_settings_now(ctx);
        }
    }

    fn dispatch(&self, action: BarAction) {
        let _ = self.actions.send(action);
    }

    fn quit_app(&mut self, ctx: &egui::Context) {
        self.quitting = true;
        self.flush_settings(ctx);
        self.position_tracker.flush_now();
        self.dispatch(BarAction::Shutdown);
        ctx.send_viewport_cmd(ViewportCommand::Close);
        // Ensure a hidden window runs one more logic pass to process ViewportCommand::Close.
        ctx.request_repaint();
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        self.flush_settings(ctx);
        self.state.bar_visible = false;
        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
        self.sync_tray();
    }

    fn apply_effect(&mut self, ctx: &egui::Context, effect: TrayCommandEffect) {
        if effect.quit {
            self.quit_app(ctx);
            return;
        }
        if let Some(action) = effect.action {
            self.dispatch(action);
        }
        if let Some(visible) = effect.visibility {
            if !visible {
                self.flush_settings(ctx);
            }
            ctx.send_viewport_cmd(ViewportCommand::Visible(visible));
            if visible {
                ctx.send_viewport_cmd(ViewportCommand::Minimized(false));
                if self.keep_on_top == Some(true) {
                    ctx.send_viewport_cmd(ViewportCommand::WindowLevel(
                        egui::WindowLevel::AlwaysOnTop,
                    ));
                }
            }
        }
        if effect.focus {
            ctx.send_viewport_cmd(ViewportCommand::Focus);
        }
        ctx.request_repaint();
    }

    fn sync_tray(&mut self) {
        let current = self.state.tray_state();
        if self.last_tray_state != Some(current) {
            self.tray.update(current);
            self.last_tray_state = Some(current);
        }
    }

    fn drain_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.events.try_recv() {
            if let Some(effect) = self.state.apply_bar_event(event) {
                self.apply_effect(ctx, effect);
            }
        }
    }

    fn status_text(&self, now: Instant) -> Option<RichText> {
        let p = self.palette;
        if self.state.double_escape.armed_at(now) {
            return Some(
                RichText::new("Press Esc again for emergency stop!")
                    .size(12.0)
                    .color(p.amber),
            );
        }
        if self.state.status_line.is_empty() {
            return None;
        }
        let color = match self.state.status_tone {
            Tone::Info => p.muted,
            Tone::Warning => p.amber,
            Tone::Error => p.red_text,
        };
        Some(
            RichText::new(&self.state.status_line)
                .size(12.0)
                .color(color),
        )
    }

    /// The pill stays one row high for ordinary replies and shows only warnings and errors.
    fn status_needs_attention(&self, now: Instant) -> bool {
        self.state.double_escape.armed_at(now)
            || (!self.state.status_line.is_empty()
                && matches!(self.state.status_tone, Tone::Warning | Tone::Error))
    }

    /// Header controls are laid out from the trailing edge inwards.
    fn window_controls(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) -> f32 {
        let p = self.palette;
        ui.spacing_mut().item_spacing.x = 6.0;
        let hide_on_close =
            self.state.close_behavior(self.tray.is_available()) == CloseBehavior::HideToTray;
        let close = round_button(ui, p.ghost_tint(), Lead::Cross, "Close");
        if close
            .on_hover_text(if hide_on_close {
                "Hide to system tray"
            } else {
                "Close control bar"
            })
            .clicked()
        {
            if hide_on_close {
                self.hide_to_tray(ctx);
            } else {
                self.quit_app(ctx);
            }
        }

        self.disclosure_ui(ui, ctx);
        let (divider, _) = ui.allocate_exact_size(Vec2::new(1.0, 18.0), Sense::hover());
        ui.painter().rect_filled(divider, 0.0, p.border);
        self.session_ui(ui);
        self.microphone_ui(ui)
    }

    fn disclosure_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let expanded = self.state.expanded;
        let toggle = round_button(
            ui,
            p.ghost_tint(),
            if expanded { Lead::Collapse } else { Lead::More },
            if expanded {
                "Hide controls"
            } else {
                "Show controls"
            },
        )
        .on_hover_text(if expanded {
            "Hide controls"
        } else {
            "Show controls and log"
        });
        if toggle.clicked() {
            if expanded {
                self.flush_settings(ctx);
            }
            self.state.expanded = !expanded;
            self.prompt_open = !self.state.prompt_draft.is_empty();
            ctx.request_repaint();
        }
    }

    fn session_ui(&mut self, ui: &mut egui::Ui) {
        let session = primary_session_button(ui, &self.palette, &self.state);
        // A double-click on Stop must not start a new session.
        let repeated_start = self.state.connection == ConnectionState::Disconnected
            && (session.double_clicked() || session.triple_clicked());
        if session.clicked()
            && !repeated_start
            && let Some(action) = self.state.session_action()
        {
            self.dispatch(action);
        }
    }

    fn microphone_ui(&mut self, ui: &mut egui::Ui) -> f32 {
        let p = self.palette;
        if self.state.base_opts.transport() == Transport::Chrome {
            return ui
                .label(RichText::new("Chromium").size(12.0).color(p.muted))
                .on_hover_text("Text only · microphone, system audio and wake word off")
                .rect
                .left();
        }
        let mic = mic_button(ui, &p, &self.state, self.mic_smoother.value());
        if mic.clicked()
            && let Some(action) = self.state.toggle_mic()
        {
            self.dispatch(action);
        }
        mic.rect.left()
    }

    fn prompt_field(
        &mut self,
        ui: &mut egui::Ui,
        hint: &str,
        send_clicked: bool,
    ) -> egui::Response {
        let p = self.palette;
        let hint = if self
            .state
            .planner_status
            .as_ref()
            .is_some_and(|s| s.awaiting_reply)
        {
            "Answer the planner…"
        } else if self
            .state
            .live_planner
            .unwrap_or_else(|| self.state.base_opts.planner_enabled())
        {
            if self.state.expanded {
                "Goal or correction for the planner… (uses additional Codex quota)"
            } else {
                "Tell the planner…"
            }
        } else {
            hint
        };
        let expanded = self.state.expanded;
        let hint_color = if expanded { p.faint } else { p.text };
        let draft = &mut self.state.prompt_draft;
        let input = ui.add_sized(
            Vec2::new(ui.available_width(), ButtonSpec::CLOSE.height),
            TextEdit::singleline(draft)
                .id(egui::Id::unique(glass::PROMPT))
                .font(FontId::proportional(15.))
                .align(egui::Align2::LEFT_CENTER)
                .hint_text(
                    RichText::new(hint)
                        .size(15.)
                        .variation("wght", if expanded { 450. } else { 580. })
                        .color(hint_color),
                )
                .frame(
                    Frame::new().inner_margin(Margin::symmetric(if expanded { 9 } else { 6 }, 5)),
                ),
        );
        let enter_pressed = input.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if (enter_pressed || send_clicked)
            && let Some(action) = self.state.submit_prompt()
        {
            self.dispatch(action);
            if self.state.compositor == Compositor::X11 {
                input.surrender_focus();
            } else {
                input.request_focus();
            }
        }
        input
    }

    fn set_pane(&mut self, ctx: &egui::Context, pane: Option<BarPane>) {
        if self.state.pane != pane {
            self.flush_settings(ctx);
            self.state.pane = pane;
        }
        ctx.request_repaint();
    }

    fn toggle_pane(&mut self, ctx: &egui::Context, pane: BarPane) {
        self.set_pane(ctx, (self.state.pane != Some(pane)).then_some(pane));
    }

    fn context_badge_tooltip(&self) -> String {
        let preview = self
            .state
            .session_context
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| {
                if line.chars().count() > 80 {
                    let short: String = line.chars().take(80).collect();
                    format!("{short}…")
                } else {
                    line.to_owned()
                }
            });
        if self.state.session_context_dirty() {
            match preview {
                Some(line) => {
                    format!("Unapplied session context edits — click to inject\n{line}")
                }
                None => "Session context cleared — click to inject update".to_owned(),
            }
        } else if let Some(line) = preview {
            format!("Transient session context active — click to edit\n{line}")
        } else {
            "Transient session context — click to edit".to_owned()
        }
    }

    fn confirm_banner_ui(&mut self, ui: &mut egui::Ui) {
        let Some(req) = self.state.pending_confirm.clone() else {
            return;
        };
        let p = self.palette;
        let mut decision: Option<bool> = None;
        Frame::new()
            .fill(p.warn_bg)
            .stroke(Stroke::new(1.5, p.amber))
            .corner_radius(CornerRadius::same(10))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.spacing_mut().item_spacing = Vec2::new(8.0, 5.0);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("CONFIRMATION REQUIRED")
                            .size(10.5)
                            .strong()
                            .color(p.amber),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.label(
                            RichText::new("Y Allow · N Deny · Esc×2 Stop")
                                .size(10.5)
                                .color(p.muted),
                        );
                    });
                });
                ui.add(
                    egui::Label::new(RichText::new(&req.title).size(13.0).strong().color(p.text))
                        .wrap(),
                );
                if let Some(detail) = &req.detail {
                    ui.add(
                        egui::Label::new(RichText::new(detail).size(12.0).color(p.muted)).wrap(),
                    );
                }
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let allow = action_button(
                            ui,
                            &p,
                            "Allow",
                            p.primary_tint(),
                            true,
                            ButtonSpec::ACTION,
                        )
                        .on_hover_text("Allow this action (Y or Alt+A)");
                        if allow.clicked() {
                            decision = Some(true);
                        }
                        let deny = action_button(
                            ui,
                            &p,
                            "Deny",
                            p.danger_tint(),
                            true,
                            ButtonSpec::ACTION,
                        )
                        .on_hover_text("Deny this action (N or Alt+D)");
                        if deny.clicked() {
                            decision = Some(false);
                        }
                    });
                });
            });
        if let Some(approved) = decision
            && let Some(action) = self.state.respond_confirm(approved)
        {
            self.dispatch(action);
        }
    }

    fn collapsed_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        if self.voice_capsule() {
            self.listening_ui(ui, ctx);
            return;
        }
        let p = self.palette;
        ui.horizontal(|ui| {
            ui.set_min_height(ButtonSpec::CLOSE.height);
            ui.spacing_mut().item_spacing.x = 2.0;
            ui.add_space(4.0);
            let mark = ui
                .add(
                    egui::Image::new(&self.mark)
                        .fit_to_exact_size(Vec2::splat(22.0))
                        .alt_text("Freefall")
                        .sense(Sense::drag()),
                )
                .on_hover_cursor(egui::CursorIcon::Grab)
                .on_hover_text("Drag to move");
            self.start_bar_drag(&mark);
            if self.state.has_session_context() || self.state.session_context_dirty() {
                let tint = if self.state.session_context_dirty() {
                    p.warning_tint()
                } else {
                    p.accent_tint()
                };
                let badge = button(
                    ui,
                    "",
                    tint,
                    Lead::Dot { filled: true },
                    true,
                    ButtonSpec::BADGE,
                )
                .on_hover_text(self.context_badge_tooltip());
                if badge.clicked() {
                    self.state.expanded = true;
                    self.set_pane(ctx, Some(BarPane::Context));
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                let draft = !self.state.prompt_draft.trim().is_empty();
                let mut send_clicked = false;
                // Never replace Stop when a session is active.
                if draft
                    && self.state.connection == ConnectionState::Disconnected
                    && !self.state.needs_sign_in()
                    && !self.state.sign_in.is_in_progress()
                {
                    send_clicked = round_button(ui, p.primary_tint(), Lead::Send, "Send")
                        .on_hover_text("Connect and send")
                        .clicked();
                } else {
                    self.session_ui(ui);
                    if draft && self.state.is_active() {
                        send_clicked = round_button(ui, p.primary_tint(), Lead::Send, "Send")
                            .on_hover_text("Send")
                            .clicked();
                    }
                }
                self.microphone_ui(ui);
                self.disclosure_ui(ui, ctx);
                if let Some(visible) = self.state.live_overlay {
                    let eye = overlay_eye_button(ui, &self.palette, visible);
                    if eye.clicked()
                        && let Some(action) = self.state.toggle_overlay_visibility()
                    {
                        self.dispatch(action);
                    }
                }
                ui.spacing_mut().item_spacing.x = 2.0;
                let hint = match self.state.connection {
                    ConnectionState::Connected
                        if self.state.mic_wave_active() && self.prompt_open =>
                    {
                        "Talk or type"
                    }
                    ConnectionState::Connecting => "Connecting…",
                    ConnectionState::Demo => "Overlay preview",
                    _ => "Ask Skydive…",
                };
                let input = self.prompt_field(ui, hint, send_clicked);
                // egui keeps widget focus after the window loses it.
                let window_focused = ui.input(|i| i.focused);
                self.prompt_open =
                    !self.state.prompt_draft.is_empty() || (input.has_focus() && window_focused);
            });
        });
        if self.state.pending_confirm.is_some() {
            self.confirm_banner_ui(ui);
            if self.state.double_escape.armed_at(now)
                && let Some(status) = self.status_text(now)
            {
                ui.add(egui::Label::new(status).truncate());
            }
        } else if self.status_needs_attention(now)
            && let Some(status) = self.status_text(now)
        {
            ui.add(egui::Label::new(status).truncate());
        }
        self.planner_controls(ui);
        if self.state.sign_in.is_visible() {
            self.sign_in_panel_ui(ui, ctx, now);
        }
        if self.state.update.show_banner() {
            self.update_banner_ui(ui);
        }
    }

    fn update_banner_ui(&mut self, ui: &mut egui::Ui) {
        let p = self.palette;
        let update_state = self.state.update.clone();
        let session_active = self.state.is_active();
        Frame::new()
            .fill(p.log_bg)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                match update_state {
                    UpdateUiState::Available {
                        release,
                        install_kind,
                        ..
                    } => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new(format!("Freefall {} available", release.tag))
                                    .size(12.0)
                                    .strong()
                                    .color(p.text),
                            );
                            if install_kind.can_self_update() && release.has_verifiable_asset() {
                                let enabled = !session_active;
                                let tint = if enabled {
                                    p.primary_tint()
                                } else {
                                    p.disabled(p.primary_tint())
                                };
                                let hint = if enabled {
                                    if install_kind.is_silent_auto_install() {
                                        "Download, verify SHA-256, install silently, and restart Freefall"
                                    } else {
                                        "Download, verify SHA-256, and launch the Windows installer"
                                    }
                                } else {
                                    "Stop the active session before updating"
                                };
                                if action_button(
                                    ui,
                                    &p,
                                    install_kind.action_label(),
                                    tint,
                                    enabled,
                                    ButtonSpec::CHIP,
                                )
                                .on_hover_text(hint)
                                .clicked()
                                    && let Some(action) = self.state.start_update_install()
                                {
                                    self.dispatch(action);
                                }
                            }
                            if action_button(
                                ui,
                                &p,
                                "Notes",
                                p.secondary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .on_hover_text("Open GitHub Release notes in your browser")
                            .clicked()
                                && let Err(e) = auth::open_browser_url(&release.html_url)
                            {
                                self.state.status_line = format!("Could not open browser: {e:#}");
                                self.state.status_tone = Tone::Warning;
                            }
                            if button(
                                ui,
                                "Dismiss",
                                p.ghost_tint(),
                                Lead::None,
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                self.state.update.dismiss();
                            }
                        });
                        if let Some(hint) = install_kind.management_hint() {
                            ui.label(RichText::new(hint).size(11.5).color(p.muted));
                        }
                    }
                    UpdateUiState::Downloading {
                        release,
                        downloaded,
                        total,
                        ..
                    } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            let detail = if let Some(total) = total.filter(|t| *t > 0) {
                                let pct = downloaded.saturating_mul(100) / total;
                                format!("Downloading Freefall {}… {pct}%", release.tag)
                            } else if downloaded > 0 {
                                let mb = downloaded as f64 / (1024.0 * 1024.0);
                                format!("Downloading Freefall {}… {mb:.1} MB", release.tag)
                            } else {
                                format!("Downloading Freefall {}…", release.tag)
                            };
                            ui.label(RichText::new(detail).size(12.0).color(p.text));
                        });
                    }
                    UpdateUiState::Verifying { release, .. } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(format!(
                                    "Verifying SHA-256 for Freefall {}…",
                                    release.tag
                                ))
                                .size(12.0)
                                .color(p.text),
                            );
                        });
                    }
                    UpdateUiState::Installing { tag } => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new(format!(
                                    "Launching Freefall {tag} updater and restarting…"
                                ))
                                .size(12.0)
                                .color(p.text),
                            );
                        });
                    }
                    UpdateUiState::Error {
                        message,
                        release,
                        install_kind,
                    } => {
                        ui.label(
                            RichText::new(format!("Update failed: {message}"))
                                .size(12.0)
                                .color(p.red_text),
                        );
                        ui.horizontal_wrapped(|ui| {
                            if let (Some(rel), Some(kind)) = (&release, &install_kind)
                                && kind.can_self_update()
                                && rel.has_verifiable_asset()
                            {
                                let enabled = !session_active;
                                let tint = if enabled {
                                    p.primary_tint()
                                } else {
                                    p.disabled(p.primary_tint())
                                };
                                if action_button(
                                    ui,
                                    &p,
                                    "Retry",
                                    tint,
                                    enabled,
                                    ButtonSpec::CHIP,
                                )
                                .clicked()
                                    && let Some(action) = self.state.start_update_install()
                                {
                                    self.dispatch(action);
                                }
                            }
                            let url = release
                                .as_ref()
                                .map(|r| r.html_url.as_str())
                                .unwrap_or(RELEASES_PAGE_URL);
                            if action_button(
                                ui,
                                &p,
                                "Release notes",
                                p.secondary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                                && let Err(e) = auth::open_browser_url(url)
                            {
                                self.state.status_line = format!("Could not open browser: {e:#}");
                                self.state.status_tone = Tone::Warning;
                            }
                            if button(
                                ui,
                                "Dismiss",
                                p.ghost_tint(),
                                Lead::None,
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                self.state.update.dismiss();
                            }
                        });
                    }
                    UpdateUiState::Idle
                    | UpdateUiState::Checking { .. }
                    | UpdateUiState::UpToDate { .. } => {}
                }
            });
    }

    fn auth_badge_ui(&mut self, ui: &mut egui::Ui) -> Option<f32> {
        let p = self.palette;
        let (label, tint, lead, hint) = match &self.state.auth_status {
            AuthStatus::SignedIn(summary) if summary.expired => (
                "Sign-in expired".to_owned(),
                p.warning_tint(),
                Lead::Dot { filled: true },
                format!(
                    "{} ({}) — expired, click to sign in again",
                    summary.display_label(),
                    summary.source_detail()
                ),
            ),
            AuthStatus::SignedIn(summary) => (
                summary.short_label(),
                p.ghost_tint(),
                Lead::None,
                format!(
                    "{} ({}) — click for Account settings",
                    summary.display_label(),
                    summary.source_detail()
                ),
            ),
            AuthStatus::SignedOut { .. } => (
                "Not signed in".to_owned(),
                p.warning_tint(),
                Lead::Dot { filled: false },
                "Click to sign in with ChatGPT".to_owned(),
            ),
            AuthStatus::Unknown => return None,
        };
        let hint = if let Some(profile) = &self.state.base_opts.accounts.current {
            format!("{} · {hint}", profile.name)
        } else {
            hint
        };
        let resp = button(ui, &label, tint, lead, true, ButtonSpec::GHOST).on_hover_text(hint);
        if resp.clicked() {
            self.state.settings.tab = SettingsTab::Account;
            self.set_pane(ui.ctx(), Some(BarPane::Settings));
        }
        Some(resp.rect.left())
    }

    fn copy_with_feedback(
        &mut self,
        ctx: &egui::Context,
        tag: &'static str,
        text: String,
        now: Instant,
    ) {
        ctx.copy_text(text);
        self.copied_until = Some((tag, now + Duration::from_millis(1800)));
        ctx.request_repaint_after(Duration::from_millis(1800));
    }

    fn is_copied(&self, tag: &'static str, now: Instant) -> bool {
        self.copied_until
            .is_some_and(|(active, until)| active == tag && now < until)
    }

    fn sign_in_panel_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let sign_in = self.state.sign_in.clone();
        Frame::new()
            .fill(p.log_bg)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);
                match sign_in {
                    SignInUiState::Idle => {}
                    SignInUiState::Starting => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Starting ChatGPT sign-in…")
                                    .size(12.0)
                                    .color(p.text),
                            );
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if button(
                                    ui,
                                    "Cancel",
                                    p.ghost_tint(),
                                    Lead::None,
                                    true,
                                    ButtonSpec::CHIP,
                                )
                                .clicked()
                                    && let Some(action) = self.state.cancel_sign_in()
                                {
                                    self.dispatch(action);
                                }
                            });
                        });
                    }
                    SignInUiState::BrowserPending { auth_url } => {
                        ui.label(
                            RichText::new(
                                "Complete ChatGPT sign-in in your browser to connect Freefall.",
                            )
                            .size(12.0)
                            .color(p.text),
                        );
                        ui.horizontal_wrapped(|ui| {
                            if action_button(
                                ui,
                                &p,
                                "Open browser",
                                p.primary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                                && let Err(e) = auth::open_browser_url(&auth_url)
                            {
                                self.state.status_line = format!("Could not open browser: {e:#}");
                                self.state.status_tone = Tone::Warning;
                            }
                            let copy_label = if self.is_copied("auth_url", now) {
                                "Copied!"
                            } else {
                                "Copy link"
                            };
                            if action_button(
                                ui,
                                &p,
                                copy_label,
                                p.secondary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                self.copy_with_feedback(ctx, "auth_url", auth_url.clone(), now);
                            }
                            if action_button(
                                ui,
                                &p,
                                "Use code",
                                p.secondary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .on_hover_text("Switch to one-time device-code sign-in")
                            .clicked()
                            {
                                let action = self.state.start_sign_in(SignInMethod::DeviceCode);
                                self.dispatch(action);
                            }
                            if button(
                                ui,
                                "Cancel",
                                p.ghost_tint(),
                                Lead::None,
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                                && let Some(action) = self.state.cancel_sign_in()
                            {
                                self.dispatch(action);
                            }
                        });
                    }
                    SignInUiState::DeviceCode {
                        user_code,
                        verification_url,
                    } => {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Enter code").size(12.0).color(p.muted));
                            ui.label(
                                RichText::new(&user_code)
                                    .size(14.0)
                                    .monospace()
                                    .strong()
                                    .color(p.accent),
                            );
                            ui.label(
                                RichText::new("at auth.openai.com/codex/device")
                                    .size(12.0)
                                    .color(p.muted),
                            );
                        });
                        ui.horizontal_wrapped(|ui| {
                            let copy_label = if self.is_copied("device_code", now) {
                                "Copied!"
                            } else {
                                "Copy code"
                            };
                            if action_button(
                                ui,
                                &p,
                                copy_label,
                                p.primary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                self.copy_with_feedback(ctx, "device_code", user_code.clone(), now);
                            }
                            if action_button(
                                ui,
                                &p,
                                "Open browser",
                                p.secondary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                                && let Err(e) = auth::open_browser_url(&verification_url)
                            {
                                self.state.status_line = format!("Could not open browser: {e:#}");
                                self.state.status_tone = Tone::Warning;
                            }
                            if button(
                                ui,
                                "Cancel",
                                p.ghost_tint(),
                                Lead::None,
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                                && let Some(action) = self.state.cancel_sign_in()
                            {
                                self.dispatch(action);
                            }
                        });
                    }
                    SignInUiState::Exchanging => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Completing ChatGPT sign-in…")
                                    .size(12.0)
                                    .color(p.text),
                            );
                        });
                    }
                    SignInUiState::Error(err) => {
                        ui.label(RichText::new(err).size(12.0).color(p.red_text));
                        ui.horizontal_wrapped(|ui| {
                            if action_button(
                                ui,
                                &p,
                                "Try again",
                                p.primary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                let action = self.state.start_sign_in(SignInMethod::Auto);
                                self.dispatch(action);
                            }
                            if action_button(
                                ui,
                                &p,
                                "Use code",
                                p.secondary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                let action = self.state.start_sign_in(SignInMethod::DeviceCode);
                                self.dispatch(action);
                            }
                            if button(
                                ui,
                                "Dismiss",
                                p.ghost_tint(),
                                Lead::None,
                                true,
                                ButtonSpec::CHIP,
                            )
                            .clicked()
                            {
                                let _ = self.state.cancel_sign_in();
                            }
                        });
                    }
                }
            });
    }

    fn expanded_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let header = ui.horizontal(|ui| {
            ui.set_min_height(ButtonSpec::ACTION.height);
            let wordmark = ui
                .add(
                    egui::Image::new(self.active_wordmark())
                        .max_height(25.0)
                        .alt_text("Freefall")
                        .sense(Sense::drag()),
                )
                .on_hover_cursor(egui::CursorIcon::Grab)
                .on_hover_text("Drag to move");
            self.start_bar_drag(&wordmark);
            let (status, color) = match self.state.connection {
                ConnectionState::Connected if self.state.mic_wave_active() => ("Listening", p.ok),
                ConnectionState::Connected => ("Connected", p.ok),
                ConnectionState::Connecting => ("Connecting", p.amber),
                ConnectionState::Demo => ("Preview", p.accent),
                ConnectionState::Disconnected if self.state.wake_ready && self.state.wake_word => {
                    ("Wake word on", p.ok)
                }
                ConnectionState::Disconnected => (self.mode_badge(), p.muted),
            };
            let (dot, _) = ui.allocate_exact_size(Vec2::splat(6.), Sense::hover());
            ui.painter().circle_filled(dot.center(), 3., color);
            let drag_left = ui
                .label(RichText::new(status).size(12.5).color(color))
                .on_hover_text(self.mode_badge())
                .rect
                .right();
            let drag_right = ui
                .with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let controls_left = self.window_controls(ui, ctx);
                    self.auth_badge_ui(ui).unwrap_or(controls_left)
                })
                .inner;
            (drag_left, drag_right)
        });
        let (drag_left, drag_right) = header.inner;
        let mut drag_rect = header.response.rect;
        drag_rect.min.x = drag_left + ui.spacing().item_spacing.x;
        drag_rect.max.x = drag_right - ui.spacing().item_spacing.x;
        if drag_rect.width() > 0.0 {
            let drag_handle =
                ui.interact(drag_rect, ui.scope_id().with("drag_handle"), Sense::drag());
            self.start_bar_drag(&drag_handle);
        }

        if self.state.pending_confirm.is_some() {
            self.confirm_banner_ui(ui);
        }

        let focused = ctx.memory(|m| m.has_focus(egui::Id::unique(glass::PROMPT)));
        Frame::new()
            .fill(p.input)
            .corner_radius(CornerRadius::same(22))
            .inner_margin(Margin::same(5))
            .stroke(Stroke::new(1., if focused { p.accent } else { p.border }))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let can_send = !self.state.prompt_draft.trim().is_empty();
                        let tint = if can_send {
                            p.primary_tint()
                        } else {
                            Tint::solid(p.border, p.muted)
                        };
                        let send = round_button_enabled(ui, tint, Lead::Send, can_send, "Send")
                            .on_hover_text("Send · Enter");
                        let hint = if self.state.mic_wave_active() {
                            "Talk or type"
                        } else {
                            "Ask Skydive…"
                        };
                        self.prompt_field(ui, hint, send.clicked());
                    });
                });
            });

        #[cfg(target_os = "linux")]
        if self.state.compositor == Compositor::X11 {
            self.display_row(ui);
        }
        if self.state.pane != Some(BarPane::Planner) {
            self.planner_controls(ui);
        }
        let session_running = self.state.is_active();
        let native_audio = self.state.base_opts.transport() == Transport::Rust;
        let wake_cfg = self.state.base_opts.wake_config();
        let wake_hint = if native_audio {
            format!(
                "Listen locally for “{}” to start and “{}” to stop (configurable in Settings / config.toml)",
                wake_cfg.primary_start_phrase(),
                wake_cfg.primary_stop_phrase()
            )
        } else {
            "Wake-word listening is unavailable with Chromium transport (--transport chrome)"
                .to_owned()
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;

            let mut prefs_changed = false;
            if native_audio && system_audio_supported(self.state.base_opts.mode) {
                prefs_changed = toggle_chip(
                    ui,
                    &p,
                    &mut self.state.system_audio,
                    "System audio",
                    !session_running && self.state.base_opts.audio_input.is_none(),
                    false,
                )
                .on_hover_text("Share all playback, including calls and notifications, on the next Connect or Wake. Wake always includes the microphone. On one track, speech replaces playback.")
                .clicked();
            }

            let mut wake_selected = self.state.wake_word;
            let wake_btn = toggle_chip(
                ui,
                &p,
                &mut wake_selected,
                "Wake",
                native_audio,
                self.state.wake_word && !self.state.wake_ready,
            )
            .on_hover_text(&wake_hint);
            if native_audio && wake_btn.clicked() {
                let action = self.state.toggle_wake_word(wake_selected);
                self.dispatch(action);
            }

            let overlay_supported = self.state.base_opts.mode != Mode::Android;
            let actions = self.state.base_opts.has_local_actions() && self.state.overlay;
            let overlay_btn = toggle_chip(
                ui,
                &p,
                &mut self.state.overlay,
                if actions { "Overlay + @ff" } else { "Overlay" },
                !session_running && overlay_supported,
                false,
            )
            .on_hover_text(if self.state.base_opts.mode == Mode::Ios {
                "Show Skydive's drawings and replies on this computer"
            } else if actions {
                "Click-through desktop ink overlay and configured @ff actions"
            } else {
                "Click-through desktop ink overlay"
            });
            prefs_changed |= overlay_btn.clicked();

            if self.state.base_opts.mode == Mode::Linux
                && self.state.compositor == Compositor::Hyprland
            {
                let shortcuts_btn = toggle_chip(
                    ui,
                    &p,
                    &mut self.state.hyprland_bindings,
                    "Shortcuts",
                    !session_running,
                    false,
                )
                .on_hover_text(
                    "Share described Hyprland Super shortcuts in session context (applies on next Connect)",
                );
                prefs_changed |= shortcuts_btn.clicked();
            }
            if self.state.base_opts.mode == Mode::Windows {
                let label = self.state.windows_monitor_chip_label();
                let hint = self.state.windows_monitor_hint();
                let tint = if self.state.monitors.is_primary_or_focused() {
                    p.off_tint()
                } else {
                    p.segment_on()
                };
                if button(ui, &label, tint, Lead::None, !session_running, ButtonSpec::CHIP)
                    .on_hover_text(hint)
                    .clicked()
                {
                    let action = self.state.cycle_windows_monitor();
                    self.dispatch(action);
                }
            }
            if prefs_changed {
                self.dispatch(BarAction::UpdatePrefs {
                    system_audio: self.state.system_audio,
                    overlay: self.state.overlay,
                    hyprland_bindings: self.state.hyprland_bindings,
                    monitors: self.state.monitors.clone(),
                });
            }

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                if round_button(ui,p.ghost_tint(),Lead::Erase,"Clear overlay")
                    .on_hover_text("Clear overlay").clicked() {
                    self.dispatch(BarAction::ClearOverlay);
                }
                let can_test = self.state.can_test_overlay();
                let tint = if can_test { p.ghost_tint() } else { p.disabled(p.ghost_tint()) };
                let test = round_button_enabled(ui,tint,Lead::Preview,can_test,"Test overlay");
                let test_hint = if self.state.base_opts.mode == Mode::Ios {
                    if can_test {
                        "Draw a sample box and label on the active phone mirror window"
                    } else {
                        "Connect with Phone replies set to window to test drawings"
                    }
                } else {
                    "Test overlay with a sample drawing"
                };
                if test.on_hover_text(test_hint).clicked() {
                    self.dispatch(BarAction::TestOverlay {
                        overlay: self.state.overlay,
                    });
                }

                if let Some(visible) = self.state.live_overlay {
                    let vis_btn = overlay_eye_button(ui, &p, visible);
                    if vis_btn.clicked()
                        && let Some(action) = self.state.toggle_overlay_visibility()
                    {
                        self.dispatch(action);
                    }
                }
            });
        });

        let (line, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
        ui.painter().rect_filled(line, 0.0, p.border);

        if self.state.sign_in.is_visible() {
            self.sign_in_panel_ui(ui, ctx, now);
        }
        if self.state.update.show_banner() {
            self.update_banner_ui(ui);
        }

        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 2.0;
            let log_label = if self.state.logs.is_empty() {
                "Log".to_owned()
            } else {
                format!("Log ({})", self.state.logs.len())
            };
            let context_hint = self.context_badge_tooltip();
            for (pane, label, hint) in [
                (BarPane::Context, "Context", context_hint.as_str()),
                (
                    BarPane::Planner,
                    "Planner",
                    "Direct Skydive and review reports",
                ),
                (BarPane::Log, log_label.as_str(), "Open the session log"),
                (BarPane::Settings, "Settings", "Edit Freefall preferences"),
            ] {
                let tint = if self.state.pane == Some(pane) {
                    p.accent_tint()
                } else {
                    p.ghost_tint()
                };
                let tab = button(ui, label, tint, Lead::Pane(pane), true, ButtonSpec::TAB)
                    .on_hover_text(hint);
                if (pane == BarPane::Context
                    && (self.state.has_session_context() || self.state.session_context_dirty()))
                    || (pane == BarPane::Planner && self.state.planner_status.is_some())
                {
                    let dirty = pane == BarPane::Context && self.state.session_context_dirty();
                    ui.painter().circle_filled(
                        tab.rect.right_top() + Vec2::new(-4., 5.),
                        3.,
                        if dirty { p.amber } else { p.accent },
                    );
                }
                if tab.clicked() {
                    self.toggle_pane(ctx, pane);
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 4.;
                if self.state.is_active() || self.state.connection == ConnectionState::Demo {
                    ui.label(RichText::new("to stop").size(11.5).color(p.muted))
                        .on_hover_text(format!(
                            "Stop with Escape twice or the wake phrase “{}” when enabled",
                            wake_cfg.primary_stop_phrase()
                        ));
                    keycap(ui, &p, "Esc");
                    keycap(ui, &p, "Esc");
                }
                if let Some(status) = self.status_text(now) {
                    ui.add(egui::Label::new(status.clone()).truncate())
                        .on_hover_text(status);
                }
            });
        });

        match self.state.pane {
            Some(BarPane::Context) => self.context_ui(ui, ctx),
            Some(BarPane::Planner) => self.planner_pane_ui(ui, ctx, now),
            Some(BarPane::Log) => self.log_drawer_ui(ui, ctx, now),
            Some(BarPane::Settings) => self.settings_ui(ui, ctx, now),
            None => {}
        }
    }

    fn context_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let p = self.palette;
        let mut context_changed = false;
        let mut clear_on_disconnect_changed = false;
        let mut inject_clicked = false;
        let mut promote_clicked = false;
        let mut save_task_memory = None;

        Frame::new()
            .fill(p.log_bg)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Temporary notes")
                            .size(12.0)
                            .strong()
                            .color(p.text),
                    );
                    if !self.state.base_opts.mode.is_mobile() {
                        let cli_override = self.state.base_opts.task_memory_cli_override();
                        let editable = !self.state.is_active() && cli_override.is_none();
                        let mut enabled = self.state.base_opts.task_memory_enabled();
                        let disabled_hint = match cli_override {
                            Some(flag) => format!(
                                "Overridden for this run by {flag}. Edit the saved default in Settings → General."
                            ),
                            None => "Disconnect before changing task memory.".to_owned(),
                        };
                        let memory = toggle_chip(
                            ui,
                            &p,
                            &mut enabled,
                            "Task memory (beta)",
                            editable,
                            false,
                        )
                        .on_hover_text(
                            "Save tasks locally and send them to Skydive on reconnect. \
                             Saved to config.toml; requests can be read on this computer. \
                             Turning this off keeps the archive. The notes below are separate.",
                        )
                        .on_disabled_hover_text(disabled_hint);
                        if memory.clicked() && editable {
                            let previous = self.state.settings.task_memory;
                            self.state.settings.task_memory = enabled;
                            save_task_memory = Some(previous);
                        }
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let (state_text, state_color) = if self.state.session_context_dirty() {
                            ("Unapplied edits", p.amber)
                        } else if self.state.is_active() && self.state.has_session_context() {
                            ("Active in session", p.accent)
                        } else if self.state.has_session_context() {
                            ("Ready for next connect", p.accent)
                        } else {
                            ("Empty", p.faint)
                        };
                        ui.label(RichText::new(state_text).size(11.0).color(state_color));
                    });
                });

                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                    for preset in CONTEXT_PRESETS {
                        let mut active = self.state.has_context_preset(preset);
                        let chip = toggle_chip(ui, &p, &mut active, preset.label, true, false)
                            .on_hover_text(preset.instruction);
                        if chip.clicked() {
                            self.state.toggle_context_preset(preset);
                            context_changed = true;
                        }
                    }
                });

                ScrollArea::vertical()
                    .id_salt("session_context_scroll")
                    .max_height(CONTEXT_HEIGHT)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        let resp = ui.add(
                            TextEdit::multiline(&mut self.state.session_context)
                                .font(FontId::proportional(12.5))
                                .desired_rows(4)
                                .desired_width(f32::INFINITY)
                                .hint_text(
                                    RichText::new(
                                        "Temporary task background, pasted notes, or guardrails for this session…",
                                    )
                                    .color(p.faint),
                                ),
                        );
                        if resp.changed() {
                            context_changed = true;
                        }
                    });

                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let clear_toggle = toggle_chip(
                        ui,
                        &p,
                        &mut self.state.clear_context_on_disconnect,
                        "Clear on disconnect",
                        true,
                        false,
                    )
                    .on_hover_text(
                        "Clear these notes on disconnect. Saved task memory is unaffected.",
                    );
                    if clear_toggle.clicked() {
                        clear_on_disconnect_changed = true;
                    }

                    let clear_btn = action_button(
                        ui,
                        &p,
                        "Clear",
                        p.secondary_tint(),
                        !self.state.session_context.is_empty(),
                        ButtonSpec::CHIP,
                    )
                    .on_hover_text("Clear transient session context");
                    if clear_btn.clicked() && self.state.clear_session_context() {
                        context_changed = true;
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.state.session_context_dirty() {
                            let inject_btn = action_button(
                                ui,
                                &p,
                                "Inject update",
                                p.primary_tint(),
                                true,
                                ButtonSpec::CHIP,
                            )
                            .on_hover_text(
                                "Apply these notes now. In planner mode they go to the parent.",
                            );
                            if inject_btn.clicked() {
                                inject_clicked = true;
                            }
                        }

                        let promote_btn = action_button(
                            ui,
                            &p,
                            "Save to defaults",
                            p.accent_tint(),
                            self.state.has_session_context(),
                            ButtonSpec::CHIP,
                        )
                        .on_hover_text(
                            "Append these transient notes to your persistent config.toml default context",
                        );
                        if promote_btn.clicked() {
                            promote_clicked = true;
                        }
                    });
                });
                if let SaveStatus::Error(err) = &self.state.settings.status {
                    ui.label(RichText::new(err).size(11.5).color(p.red_text));
                }
            });

        if let Some(previous) = save_task_memory {
            if let Some(cfg) = self.state.settings.save_now() {
                self.apply_saved_config(ctx, &cfg);
            } else {
                self.state.settings.task_memory = previous;
            }
        }
        if clear_on_disconnect_changed {
            self.dispatch(BarAction::SetClearContextOnDisconnect(
                self.state.clear_context_on_disconnect,
            ));
        }
        if context_changed {
            self.dispatch(BarAction::UpdateSessionContext(
                self.state.normalized_session_context(),
            ));
        }
        if inject_clicked && let Some(action) = self.state.inject_session_context() {
            self.dispatch(action);
        }
        if promote_clicked && let Some(cfg) = self.state.promote_session_context_to_defaults() {
            self.apply_saved_config(ctx, &cfg);
        }
    }

    fn log_drawer_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let has_logs = !self.state.logs.is_empty();
        let copy_feedback = self.state.active_log_copy_feedback(now);
        let mut copy_entry: Option<usize> = None;
        let mut copy_all = false;
        let mut clear_all = false;

        Frame::new()
            .fill(p.log_bg)
            .corner_radius(CornerRadius::same(8))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 5.0;

                // Log drawer header bar
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Session log").size(11.5).color(p.muted));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 4.0;
                        let clear_tint = if has_logs {
                            p.ghost_tint()
                        } else {
                            p.disabled(p.ghost_tint())
                        };
                        if button(
                            ui,
                            "Clear log",
                            clear_tint,
                            Lead::None,
                            has_logs,
                            ButtonSpec::TINY,
                        )
                        .on_hover_text("Clear all entries in the session log")
                        .clicked()
                        {
                            clear_all = true;
                        }
                        let copied_all = copy_feedback == Some(LogCopyFeedback::All);
                        let copy_all_label = if copied_all { "Copied all" } else { "Copy all" };
                        let copy_all_tint = if copied_all {
                            p.ok_tint()
                        } else if has_logs {
                            p.ghost_tint()
                        } else {
                            p.disabled(p.ghost_tint())
                        };
                        if button(
                            ui,
                            copy_all_label,
                            copy_all_tint,
                            Lead::None,
                            has_logs,
                            ButtonSpec::TINY,
                        )
                        .on_hover_text("Copy all log entries to clipboard")
                        .clicked()
                        {
                            copy_all = true;
                        }
                    });
                });

                let (sep, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 1.0), Sense::hover());
                ui.painter().rect_filled(sep, 0.0, p.border);

                ScrollArea::vertical()
                    .id_salt("log_scroll")
                    .max_height(LOG_HEIGHT)
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 4.0;
                        if self.state.logs.is_empty() {
                            ui.label(
                                RichText::new("No Skydive replies or events yet.")
                                    .size(12.0)
                                    .color(p.muted),
                            );
                        }
                        for (idx, entry) in self.state.logs.iter().enumerate() {
                            let color = match entry.kind {
                                LogKind::Reply => p.accent,
                                LogKind::User => p.text,
                                LogKind::Status => p.muted,
                                LogKind::Warning => p.amber,
                                LogKind::Error => p.red_text,
                            };
                            let is_copied = copy_feedback == Some(LogCopyFeedback::Entry(idx));
                            ui.with_layout(Layout::right_to_left(Align::Min), |ui| {
                                let btn_label = if is_copied { "Copied" } else { "Copy" };
                                let btn_tint = if is_copied {
                                    p.ok_tint()
                                } else {
                                    p.ghost_tint()
                                };
                                if button(
                                    ui,
                                    btn_label,
                                    btn_tint,
                                    Lead::None,
                                    true,
                                    ButtonSpec::TINY,
                                )
                                .on_hover_text("Copy this log entry")
                                .clicked()
                                {
                                    copy_entry = Some(idx);
                                }
                                ui.with_layout(Layout::top_down(Align::Min), |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&entry.text).size(12.0).color(color),
                                        )
                                        .selectable(true)
                                        .wrap(),
                                    );
                                });
                            });
                        }
                    });
            });

        if clear_all {
            self.state.clear_logs();
        } else if copy_all && let Some(text) = self.state.copy_all_logs(now) {
            ctx.copy_text(text);
        } else if let Some(idx) = copy_entry
            && let Some(text) = self.state.copy_log_entry(idx, now)
        {
            ctx.copy_text(text);
        }
    }

    fn settings_ui(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, now: Instant) {
        let p = self.palette;
        let mut save_immediate = false;
        let mut mark_debounced = false;
        let mut trigger_reload = false;
        let mut trigger_refresh_monitors = false;
        let mut refresh_audio = false;

        Frame::new()
            .inner_margin(Margin::symmetric(2, 4))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 6.0);

                // Tab bar + Reload + Save status
                let tab_line = ui.cursor().top() + SUBTAB_HEIGHT - 0.5;
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    tab_line,
                    Stroke::new(1.0, p.border),
                );
                ui.horizontal(|ui| {
                    ui.set_height(SUBTAB_HEIGHT);
                    ui.spacing_mut().item_spacing.x = if ui.available_width() < 640.0 {
                        12.0
                    } else {
                        18.0
                    };
                    let actions_label = format!("Actions ({})", self.state.settings.actions.len());
                    let tabs = [
                        (SettingsTab::General, "General"),
                        (SettingsTab::Account, "Account"),
                        (SettingsTab::Audio, "Audio"),
                        (SettingsTab::Wake, "Wake"),
                        (SettingsTab::Actions, actions_label.as_str()),
                        (SettingsTab::Planner, "Planner"),
                        (SettingsTab::Diagnostics, "Diagnostics"),
                    ];
                    for (tab, label) in tabs {
                        let active = self.state.settings.tab == tab;
                        if underline_tab(ui, &p, label, active).clicked() {
                            self.state.settings.tab = tab;
                        }
                    }

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if self.state.settings.tab == SettingsTab::Diagnostics {
                            if self.state.diagnostics.running {
                                ui.label(RichText::new("Checking…").size(11.0).color(p.amber));
                            } else if let Some(report) = &self.state.diagnostics.report {
                                let counts = report.counts();
                                let (summary, color) = if counts.error > 0 {
                                    (
                                        format!(
                                            "{} error{}",
                                            counts.error,
                                            if counts.error == 1 { "" } else { "s" }
                                        ),
                                        p.red_text,
                                    )
                                } else if counts.warn > 0 {
                                    (
                                        format!(
                                            "{} warning{}",
                                            counts.warn,
                                            if counts.warn == 1 { "" } else { "s" }
                                        ),
                                        p.amber,
                                    )
                                } else {
                                    ("All checks OK".into(), p.ok)
                                };
                                ui.label(RichText::new(summary).size(11.0).color(color));
                            }
                        } else {
                            let reload = button(
                                ui,
                                "Reload",
                                p.ghost_tint(),
                                Lead::None,
                                true,
                                ButtonSpec::GHOST,
                            )
                            .on_hover_text("Reload settings from disk");
                            if reload.clicked() {
                                trigger_reload = true;
                            }

                            let (status_text, status_color) = match &self.state.settings.status {
                                SaveStatus::Clean => ("Auto-save on", p.faint),
                                SaveStatus::Pending => ("Saving…", p.amber),
                                SaveStatus::Saved => ("Saved", p.accent),
                                SaveStatus::Error(_) => ("Not saved", p.red_text),
                            };
                            ui.label(RichText::new(status_text).size(11.0).color(status_color));
                        }
                    });
                });

                // Config file path & inline error banner (shown for config tabs)
                if self.state.settings.tab != SettingsTab::Diagnostics {
                    if let Some(path) = &self.state.settings.path {
                        let short = display_path(path);
                        let note = match &self.state.settings.loaded_from {
                            Some(loaded) if loaded != path => {
                                format!(
                                    "Loaded from {} — edits save to {short}",
                                    display_path(loaded)
                                )
                            }
                            _ => short,
                        };
                        ui.label(RichText::new(note).size(11.0).color(p.muted))
                            .on_hover_text(path.display().to_string());
                    }
                    let cli_overrides = self.state.base_opts.cli_config_override_flags();
                    if !cli_overrides.is_empty() {
                        let list = cli_overrides.join(", ");
                        ui.label(
                            RichText::new(format!(
                                "This run uses command-line overrides ({list})."
                            ))
                            .size(11.0)
                            .color(p.amber),
                        );
                    }
                    if let SaveStatus::Error(err) = &self.state.settings.status {
                        ui.label(RichText::new(err).size(11.5).color(p.red_text));
                    }
                }

                ScrollArea::vertical()
                    .id_salt("settings_scroll")
                    .max_height(SETTINGS_HEIGHT)
                    .min_scrolled_height(SETTINGS_HEIGHT)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
                        match self.state.settings.tab {
                            SettingsTab::General => {
                                #[cfg(target_os = "linux")]
                                if self.state.compositor == Compositor::X11 {
                                    self.reply_settings(ui);
                                }
                                self.settings_general_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                    &mut trigger_refresh_monitors,
                                );
                            }
                            SettingsTab::Account => {
                                self.settings_account_tab(ui, &p);
                            }
                            SettingsTab::Audio => {
                                self.settings_audio_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut refresh_audio,
                                );
                            }
                            SettingsTab::Wake => {
                                self.settings_wake_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                );
                            }
                            SettingsTab::Actions => {
                                self.settings_actions_tab(ui, &p, &mut save_immediate);
                            }
                            SettingsTab::Planner => {
                                self.settings_planner_tab(
                                    ui,
                                    &p,
                                    &mut save_immediate,
                                    &mut mark_debounced,
                                );
                            }
                            SettingsTab::Diagnostics => {
                                self.settings_diagnostics_tab(ui, ctx, &p, now);
                            }
                        }
                    });
            });

        if trigger_refresh_monitors {
            self.dispatch(BarAction::RefreshMonitors);
        }
        if refresh_audio {
            self.state.audio_devices_loading = true;
            self.dispatch(BarAction::RefreshAudioDevices);
        }
        if trigger_reload {
            let reload_path = self.state.base_opts.resolve_reload_path();
            if let Some(cfg) = self.state.settings.reload_from_path(reload_path) {
                self.apply_saved_config(ctx, &cfg);
            }
        } else if save_immediate {
            self.save_settings_now(ctx);
        } else if mark_debounced {
            self.state.settings.mark_dirty(now);
            ctx.request_repaint_after(SETTINGS_DEBOUNCE);
        }
    }

    fn settings_general_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        save_immediate: &mut bool,
        mark_debounced: &mut bool,
        trigger_refresh_monitors: &mut bool,
    ) {
        let typewriter_supported = self.state.typewriter_supported();
        let is_windows_mode = self.state.base_opts.mode == Mode::Windows;
        let show_task_memory = !self.state.base_opts.mode.is_mobile();
        let windows_monitors = self.state.windows_monitors.clone();
        ui.horizontal_wrapped(|ui| {
            row_label(ui, p, "Bar");
            if let Some(on_top) = &mut self.keep_on_top
                && toggle_chip(ui, p, on_top, "Keep on top", true, false)
                    .on_hover_text("Keep the bar above other windows until you quit")
                    .clicked()
            {
                let level = if *on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                };
                ui.ctx()
                    .send_viewport_cmd(ViewportCommand::WindowLevel(level));
            }
            let can_save = !self.state.is_active();
            let save_tint = if can_save {
                p.off_tint()
            } else {
                p.disabled(p.off_tint())
            };
            let save_hint = if !can_save {
                "Disconnect before saving the current bar controls"
            } else if self.state.base_opts.transport() == Transport::Chrome {
                "Remember the current monitor selection and Overlay for future runs (saved Mic and Wake defaults are preserved)"
            } else {
                "Remember the current monitor selection, Mic, Wake and Overlay for future runs"
            };
            if button(
                ui,
                "Save bar defaults",
                save_tint,
                Lead::None,
                can_save,
                ButtonSpec::CHIP,
            )
            .on_hover_text(save_hint)
            .clicked()
                && let Some(cfg) = self.state.save_bar_defaults()
            {
                self.apply_saved_config(ui.ctx(), &cfg);
            }
        });
        let s = &mut self.state.settings;

        // Theme + Reasoning effort
        let draw_reasoning = |ui: &mut egui::Ui,
                              effort_value: &mut String,
                              save_immediate: &mut bool,
                              aligned: bool| {
            if aligned {
                row_label(ui, p, "Reasoning");
            } else {
                ui.label(RichText::new("Reasoning").size(12.0).color(p.muted));
            }
            segmented(ui, p, |ui| {
                for &effort in REASONING_EFFORTS {
                    let tint = if *effort_value == effort {
                        p.segment_on()
                    } else {
                        p.segment_off()
                    };
                    if button(ui, effort, tint, Lead::None, true, ButtonSpec::SEGMENT).clicked()
                        && *effort_value != effort
                    {
                        *effort_value = effort.to_owned();
                        *save_immediate = true;
                    }
                }
            });
        };
        let wide_general = ui.available_width() >= 620.0;
        ui.horizontal(|ui| {
            row_label(ui, p, "Theme");
            segmented(ui, p, |ui| {
                for (theme, label) in [(BarTheme::Light, "Light"), (BarTheme::Dark, "Dark")] {
                    let tint = if s.bar_theme == theme {
                        p.segment_on()
                    } else {
                        p.segment_off()
                    };
                    if button(ui, label, tint, Lead::None, true, ButtonSpec::SEGMENT).clicked()
                        && s.bar_theme != theme
                    {
                        s.bar_theme = theme;
                        *save_immediate = true;
                    }
                }
            });

            if wide_general {
                ui.add_space(10.0);
                draw_reasoning(ui, &mut s.reasoning_effort, save_immediate, false);
            }
        });
        if !wide_general {
            ui.horizontal(|ui| {
                draw_reasoning(ui, &mut s.reasoning_effort, save_immediate, true);
            });
        }

        // FPS + Timeout
        ui.horizontal(|ui| {
            row_label(ui, p, "Capture FPS");
            let fps_resp = ui.add(
                egui::Slider::new(&mut s.fps, 1.0..=30.0)
                    .step_by(0.5)
                    .clamping(egui::SliderClamping::Edits)
                    .suffix(" fps"),
            );
            if fps_resp.drag_stopped() || (fps_resp.changed() && !fps_resp.dragged()) {
                *save_immediate = true;
            } else if fps_resp.changed() {
                *mark_debounced = true;
            }

            ui.add_space(10.0);
            ui.label(RichText::new("Timeout (s)").size(12.0).color(p.muted));
            let timeout_resp = ui
                .add_sized(
                    Vec2::new(86.0, 24.0),
                    TextEdit::singleline(&mut s.timeout_text)
                        .font(FontId::proportional(12.5))
                        .hint_text(RichText::new("Unlimited").color(p.faint)),
                )
                .on_hover_text("Optional session limit in seconds; leave blank for unlimited");
            if timeout_resp.changed() {
                *mark_debounced = true;
            }
            if timeout_resp.lost_focus() && s.dirty_since.is_some() {
                *save_immediate = true;
            }
        });

        // Defaults row
        ui.horizontal_wrapped(|ui| {
            row_label(ui, p, "Defaults");
            if toggle_chip(ui, p, &mut s.auto_connect, "Auto-connect", true, false)
                .on_hover_text("Connect immediately when the control bar opens")
                .clicked()
            {
                *save_immediate = true;
            }
            if toggle_chip(ui, p, &mut s.overlay, "Overlay", true, false)
                .on_hover_text("Enable click-through desktop ink overlay by default")
                .clicked()
            {
                *save_immediate = true;
            }
            if toggle_chip(ui, p, &mut s.close_to_tray, "Close to tray", true, false)
                .on_hover_text(
                    "Hide the bar to the system tray instead of quitting when closing (useful with wake-word listening)",
                )
                .clicked()
            {
                *save_immediate = true;
            }
            if toggle_chip(
                ui,
                p,
                &mut s.auto_update,
                "Auto-check updates",
                true,
                false,
            )
            .on_hover_text("Automatically check GitHub Releases for newer Freefall versions")
            .clicked()
            {
                *save_immediate = true;
            }
            if show_task_memory
                && toggle_chip(
                    ui,
                    p,
                    &mut s.task_memory,
                    "Task memory (beta)",
                    true,
                    false,
                )
                .on_hover_text(
                    "Save Skydive tasks locally and send them on reconnect. \
                     Saved requests can be read on this computer. Turning this off keeps the archive.",
                )
                .clicked()
            {
                *save_immediate = true;
            }
            if cfg!(target_os = "linux")
                && toggle_chip(
                    ui,
                    p,
                    &mut s.hyprland_bindings,
                    "Hyprland shortcuts",
                    true,
                    false,
                )
                .on_hover_text("Share described Hyprland Super shortcuts in session context")
                .clicked()
            {
                *save_immediate = true;
            }
        });

        if typewriter_supported {
            ui.horizontal_wrapped(|ui| {
                let mut enabled = s.typewriter.unwrap_or(false);
                if toggle_chip(ui, p, &mut enabled, "Typewriter animation", true, false)
                    .on_hover_text(
                        "Reveal reply text progressively on Wayland layer-shell overlays",
                    )
                    .clicked()
                {
                    s.typewriter = Some(enabled);
                    *save_immediate = true;
                }
                let (hint, color) = if !s.overlay {
                    ("Enable Overlay to see replies.", p.amber)
                } else {
                    ("Show reply text one character at a time.", p.muted)
                };
                ui.label(RichText::new(hint).size(11.5).color(color));
            });
        }

        if self.state.base_opts.mode == Mode::Ios {
            ui.horizontal(|ui| {
                row_label(ui, p, "Phone replies");
                segmented(ui, p, |ui| {
                    for (view, label, hint) in [
                        (
                            IosView::Window,
                            "window",
                            "Draw over a live view of the phone",
                        ),
                        (
                            IosView::Text,
                            "text",
                            "Show written replies in this bar, without drawings",
                        ),
                    ] {
                        let tint = if s.ios_view == view {
                            p.segment_on()
                        } else {
                            p.segment_off()
                        };
                        if button(ui, label, tint, Lead::None, true, ButtonSpec::SEGMENT)
                            .on_hover_text(hint)
                            .clicked()
                            && s.ios_view != view
                        {
                            s.ios_view = view;
                            *save_immediate = true;
                        }
                    }
                });
            });
        }

        #[cfg(target_os = "linux")]
        ui.horizontal(|ui| {
            row_label(ui, p, "Portal input");
            segmented(ui, p, |ui| {
                for (mode, label, hint) in [
                    (
                        PortalInputMode::Auto,
                        "auto",
                        "Prefer EIS (libei) and reopen for D-Bus if EIS is unusable",
                    ),
                    (
                        PortalInputMode::Eis,
                        "eis",
                        "Require EIS (libei) on GNOME/KDE",
                    ),
                    (
                        PortalInputMode::Dbus,
                        "dbus",
                        "Use RemoteDesktop D-Bus input directly without EIS",
                    ),
                ] {
                    let tint = if s.portal_input == mode {
                        p.segment_on()
                    } else {
                        p.segment_off()
                    };
                    if button(ui, label, tint, Lead::None, true, ButtonSpec::SEGMENT)
                        .on_hover_text(hint)
                        .clicked()
                        && s.portal_input != mode
                    {
                        s.portal_input = mode;
                        *save_immediate = true;
                    }
                }
            });
        });

        #[cfg(target_os = "linux")]
        if self.state.compositor == Compositor::X11 {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Default X11 display")
                        .size(12.)
                        .color(p.muted),
                );
                *save_immediate |= x11::selector(
                    ui,
                    "x11_default_target",
                    &self.state.outputs,
                    &mut s.monitors,
                );
            });
        } else if !is_windows_mode {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Hyprland/Umbriel monitors")
                        .size(12.0)
                        .color(p.muted),
                );
                segmented(ui, p, |ui| {
                    for (mode, label, hint) in [
                        (
                            Monitors::Focused,
                            "focused",
                            "Share the monitor focused when the session starts",
                        ),
                        (
                            Monitors::All,
                            "all",
                            "Share every active monitor as one image in its layout",
                        ),
                    ] {
                        let tint = if s.monitors == mode {
                            p.segment_on()
                        } else {
                            p.segment_off()
                        };
                        if button(ui, label, tint, Lead::None, true, ButtonSpec::SEGMENT)
                            .on_hover_text(hint)
                            .clicked()
                            && s.monitors != mode
                        {
                            s.monitors = mode;
                            *save_immediate = true;
                        }
                    }
                });
            });
        }

        if cfg!(windows) || is_windows_mode {
            ui.horizontal_wrapped(|ui| {
                row_label(ui, p, "Windows monitors");
                let primary_active = s.monitors.is_primary_or_focused();
                let primary_tint = if primary_active {
                    p.segment_on()
                } else {
                    p.off_tint()
                };
                if button(
                    ui,
                    "primary",
                    primary_tint,
                    Lead::None,
                    true,
                    ButtonSpec::CHIP,
                )
                .on_hover_text("Share the primary Windows monitor")
                .clicked()
                    && !primary_active
                {
                    s.monitors = Monitors::Primary;
                    *save_immediate = true;
                }

                let all_active = s.monitors == Monitors::All;
                let all_tint = if all_active {
                    p.segment_on()
                } else {
                    p.off_tint()
                };
                if button(ui, "all", all_tint, Lead::None, true, ButtonSpec::CHIP)
                    .on_hover_text(
                        "Share every active Windows monitor as one image in its physical layout",
                    )
                    .clicked()
                    && !all_active
                {
                    s.monitors = Monitors::All;
                    *save_immediate = true;
                }

                let mut matched_selected = false;
                for info in &windows_monitors {
                    let sel = Monitors::Select(info.selector_value());
                    let active = monitor_selection_matches(&s.monitors, info);
                    matched_selected |= active;
                    let tint = if active { p.segment_on() } else { p.off_tint() };
                    let chip_label = format!("#{} {}", info.index, info.short_device_name());
                    if button(ui, &chip_label, tint, Lead::None, true, ButtonSpec::CHIP)
                        .on_hover_text(info.summary())
                        .clicked()
                        && !active
                    {
                        s.monitors = sel;
                        *save_immediate = true;
                    }
                }

                if let Monitors::Select(custom) = &s.monitors
                    && !matched_selected
                {
                    let _ = button(
                        ui,
                        custom,
                        p.segment_on(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .on_hover_text("Configured monitor selector (not currently connected)");
                }

                if button(
                    ui,
                    "Refresh",
                    p.ghost_tint(),
                    Lead::None,
                    true,
                    ButtonSpec::GHOST,
                )
                .on_hover_text("Re-enumerate connected Windows displays")
                .clicked()
                {
                    *trigger_refresh_monitors = true;
                }
            });
        } else {
            let _ = (&windows_monitors, &trigger_refresh_monitors);
        }

        // Default session context
        ui.label(
            RichText::new("Default session context")
                .size(12.0)
                .color(p.muted),
        );
        let ctx_resp = ui.add(
            TextEdit::multiline(&mut s.context)
                .font(FontId::proportional(12.5))
                .desired_rows(3)
                .desired_width(f32::INFINITY)
                .hint_text(
                    RichText::new("Extra instructions sent with every session…").color(p.faint),
                ),
        );
        if ctx_resp.changed() {
            *mark_debounced = true;
        }
        if ctx_resp.lost_focus() && s.dirty_since.is_some() {
            *save_immediate = true;
        }

        // Updates row
        let update_state = self.state.update.clone();
        let session_active = self.state.is_active();
        ui.horizontal_wrapped(|ui| {
            ui.label(
                RichText::new(format!("Updates (v{CURRENT_VERSION})"))
                    .size(12.0)
                    .color(p.muted),
            );
            let checking = matches!(update_state, UpdateUiState::Checking { .. });
            let busy = update_state.is_busy();
            let check_tint = if busy {
                p.disabled(p.off_tint())
            } else {
                p.off_tint()
            };
            if button(
                ui,
                if checking {
                    "Checking…"
                } else {
                    "Check for updates"
                },
                check_tint,
                Lead::None,
                !busy,
                ButtonSpec::CHIP,
            )
            .on_hover_text("Check GitHub Releases for a newer Freefall version")
            .clicked()
                && let Some(action) = self.state.request_update_check(true)
            {
                self.dispatch(action);
            }
            match &update_state {
                UpdateUiState::UpToDate { version } => {
                    ui.label(
                        RichText::new(format!("Up to date (v{version})"))
                            .size(11.5)
                            .color(p.accent),
                    );
                }
                UpdateUiState::Available {
                    release,
                    install_kind,
                    ..
                } => {
                    if install_kind.can_self_update() && release.has_verifiable_asset() {
                        let enabled = !session_active;
                        let tint = if enabled {
                            p.primary_tint()
                        } else {
                            p.disabled(p.primary_tint())
                        };
                        if action_button(
                            ui,
                            p,
                            install_kind.action_label(),
                            tint,
                            enabled,
                            ButtonSpec::CHIP,
                        )
                        .on_hover_text(if enabled {
                            "Download, verify SHA-256, and install this update"
                        } else {
                            "Stop the active session before updating"
                        })
                        .clicked()
                            && let Some(action) = self.state.start_update_install()
                        {
                            self.dispatch(action);
                        }
                    }
                    ui.label(
                        RichText::new(format!("{} available", release.tag))
                            .size(11.5)
                            .color(p.accent),
                    );
                }
                UpdateUiState::Downloading {
                    release,
                    downloaded,
                    total,
                    ..
                } => {
                    let msg = if let Some(total) = total.filter(|t| *t > 0) {
                        let pct = downloaded.saturating_mul(100) / total;
                        format!("Downloading {} ({pct}%)…", release.tag)
                    } else {
                        format!("Downloading {}…", release.tag)
                    };
                    ui.label(RichText::new(msg).size(11.5).color(p.muted));
                }
                UpdateUiState::Verifying { release, .. } => {
                    ui.label(
                        RichText::new(format!("Verifying {}…", release.tag))
                            .size(11.5)
                            .color(p.muted),
                    );
                }
                UpdateUiState::Installing { tag } => {
                    ui.label(
                        RichText::new(format!("Installing {tag}…"))
                            .size(11.5)
                            .color(p.muted),
                    );
                }
                UpdateUiState::Error { message, .. } => {
                    ui.label(RichText::new(message).size(11.5).color(p.red_text));
                }
                UpdateUiState::Idle | UpdateUiState::Checking { .. } => {}
            }
        });
    }

    fn settings_account_tab(&mut self, ui: &mut egui::Ui, p: &Palette) {
        self.account_selector(ui, p);
        if self.state.account_editor.editing() {
            return;
        }
        let in_progress = self.state.sign_in.is_in_progress();
        let status = self.state.auth_status.clone();

        Frame::new()
            .fill(p.panel)
            .stroke(Stroke::new(1.0, p.border))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = Vec2::new(6.0, 5.0);
                match &status {
                    AuthStatus::SignedIn(summary) => {
                        let status_color = if summary.expired { p.amber } else { p.accent };
                        ui.label(
                            RichText::new(summary.display_label())
                                .size(13.0)
                                .strong()
                                .color(status_color),
                        );
                        ui.label(
                            RichText::new(format!("Source: {}", summary.source_detail()))
                                .size(11.5)
                                .color(p.muted),
                        );
                        if let Some(account_id) = &summary.account_id {
                            ui.label(
                                RichText::new(format!("Account ID: {account_id}"))
                                    .size(11.0)
                                    .monospace()
                                    .color(p.muted),
                            );
                        }
                        if summary.expired {
                            ui.label(
                                RichText::new(
                                    "This sign-in appears expired. Sign in again to connect.",
                                )
                                .size(11.5)
                                .color(p.amber),
                            );
                        } else if summary.needs_refresh {
                            ui.label(
                                RichText::new(
                                    "Access token will refresh automatically on the next Connect.",
                                )
                                .size(11.5)
                                .color(p.muted),
                            );
                        }
                    }
                    AuthStatus::SignedOut { reason } => {
                        ui.label(
                            RichText::new("Not signed in")
                                .size(13.0)
                                .strong()
                                .color(p.amber),
                        );
                        ui.label(
                            RichText::new(
                                "Sign in with your ChatGPT account to connect to Skydive directly from Freefall.",
                            )
                            .size(11.5)
                            .color(p.muted),
                        );
                        if let Some(reason) = reason {
                            ui.label(RichText::new(reason).size(11.0).color(p.red_text));
                        }
                    }
                    AuthStatus::Unknown => {
                        ui.label(
                            RichText::new("Checking saved credentials…")
                                .size(12.0)
                                .color(p.muted),
                        );
                    }
                }
            });

        if !in_progress {
            ui.horizontal_wrapped(|ui| match &status {
                AuthStatus::SignedOut { .. } => {
                    if action_button(
                        ui,
                        p,
                        "Sign in with Browser",
                        p.primary_tint(),
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        let action = self.state.start_sign_in(SignInMethod::Auto);
                        self.dispatch(action);
                    }
                    if action_button(
                        ui,
                        p,
                        "Use Device Code",
                        p.secondary_tint(),
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        let action = self.state.start_sign_in(SignInMethod::DeviceCode);
                        self.dispatch(action);
                    }
                    if button(
                        ui,
                        "Recheck",
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        self.dispatch(BarAction::RefreshAuth);
                    }
                }
                AuthStatus::SignedIn(summary) => {
                    if summary.source != AuthSource::Env {
                        let primary_label = if summary.can_sign_out {
                            "Sign in again"
                        } else {
                            "Sign in with Freefall"
                        };
                        let tint = if summary.expired {
                            p.primary_tint()
                        } else {
                            p.secondary_tint()
                        };
                        if action_button(ui, p, primary_label, tint, true, ButtonSpec::CHIP)
                            .clicked()
                        {
                            let action = self.state.start_sign_in(SignInMethod::Auto);
                            self.dispatch(action);
                        }
                        if action_button(
                            ui,
                            p,
                            "Use Device Code",
                            p.secondary_tint(),
                            true,
                            ButtonSpec::CHIP,
                        )
                        .clicked()
                        {
                            let action = self.state.start_sign_in(SignInMethod::DeviceCode);
                            self.dispatch(action);
                        }
                    }
                    if summary.can_sign_out
                        && button(
                            ui,
                            "Sign out",
                            p.ghost_tint(),
                            Lead::None,
                            true,
                            ButtonSpec::CHIP,
                        )
                        .on_hover_text("Remove Freefall's stored sign-in tokens")
                        .clicked()
                    {
                        let action = self.state.sign_out();
                        self.dispatch(action);
                    }
                    if button(
                        ui,
                        "Recheck",
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        self.dispatch(BarAction::RefreshAuth);
                    }
                }
                AuthStatus::Unknown => {
                    if button(
                        ui,
                        "Recheck",
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                    {
                        self.dispatch(BarAction::RefreshAuth);
                    }
                }
            });
        }

        let note = match &status {
            AuthStatus::SignedIn(summary) if summary.source == AuthSource::Env => {
                "FREEFALL_ACCESS_TOKEN is set and takes precedence for the Default account."
            }
            AuthStatus::SignedIn(summary) if !summary.can_sign_out => {
                "Using existing Codex credentials. Signing in or out in Freefall never modifies Codex CLI files."
            }
            _ => {
                "Tokens are stored privately for your user account and never shared with media workers or traces."
            }
        };
        ui.label(RichText::new(note).size(11.0).color(p.muted));
    }

    fn settings_audio_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        save_immediate: &mut bool,
        refresh_audio: &mut bool,
    ) {
        let chrome_transport = self.state.base_opts.transport() == Transport::Chrome;
        let s = &mut self.state.settings;
        let audio_devices = &self.state.audio_devices;
        let loading_devices = self.state.audio_devices_loading;
        if chrome_transport {
            ui.label(
                RichText::new(
                    "Chromium transport is text-only: microphone, system audio, and remote WebRTC playback are unavailable. Omit --transport chrome to use native audio.",
                )
                .size(11.5)
                .color(p.amber),
            );
        }
        let native_audio = !chrome_transport;
        ui.horizontal(|ui| {
            row_label(ui, p, "Audio defaults");
            let mic_hint = if native_audio {
                "Enable microphone by default on Connect"
            } else {
                "Unavailable with Chromium transport (--transport chrome)"
            };
            if toggle_chip(ui, p, &mut s.mic, "Mic", native_audio, false)
                .on_hover_text(mic_hint)
                .clicked()
                && native_audio
            {
                *save_immediate = true;
            }
            if cfg!(any(target_os = "linux", windows)) {
                let sys_hint = if native_audio {
                    "Share desktop playback by default on Connect or Wake"
                } else {
                    "Unavailable with Chromium transport (--transport chrome)"
                };
                if toggle_chip(
                    ui,
                    p,
                    &mut s.system_audio,
                    "System audio",
                    native_audio,
                    false,
                )
                .on_hover_text(sys_hint)
                .clicked()
                    && native_audio
                {
                    *save_immediate = true;
                }
            }
            let play_hint = if native_audio {
                "Play incoming WebRTC audio through the selected speaker"
            } else {
                "Unavailable with Chromium transport (--transport chrome)"
            };
            if toggle_chip(ui, p, &mut s.play_audio, "Play audio", native_audio, false)
                .on_hover_text(play_hint)
                .clicked()
                && native_audio
            {
                *save_immediate = true;
            }
            if toggle_chip(ui, p, &mut s.speak_labels, "Speak labels", true, false)
                .on_hover_text("Read ink labels locally (eSpeak NG on Linux, SAPI on Windows)")
                .clicked()
            {
                *save_immediate = true;
            }
        });

        ui.horizontal(|ui| {
            row_label(ui, p, "Audio devices");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let label = if loading_devices {
                    "Refreshing…"
                } else {
                    "Refresh"
                };
                if button(
                    ui,
                    label,
                    p.ghost_tint(),
                    Lead::None,
                    !loading_devices,
                    ButtonSpec::GHOST,
                )
                .on_hover_text("Re-scan available microphones and speakers")
                .clicked()
                {
                    *refresh_audio = true;
                }
            });
        });

        let combo_width = (ui.available_width() - 96.0).max(200.0);
        let mic_changed = ui
            .add_enabled_ui(native_audio, |ui| {
                audio_device_picker(
                    ui,
                    p,
                    "Microphone",
                    "settings_mic_device",
                    combo_width,
                    &mut s.mic_device,
                    &audio_devices.inputs,
                )
            })
            .inner;
        if native_audio && mic_changed {
            *save_immediate = true;
        }
        if audio_device_picker(
            ui,
            p,
            "Speaker",
            "settings_speaker_device",
            combo_width,
            &mut s.speaker_device,
            &audio_devices.outputs,
        ) {
            *save_immediate = true;
        }

        if let Some(warning) = &audio_devices.warning {
            ui.label(RichText::new(warning).size(11.5).color(p.amber));
        }

        ui.label(
            RichText::new(
                "Changes save immediately to config.toml. Microphone changes restart wake-word listening and apply on the next connection.",
            )
            .size(11.5)
            .color(p.muted),
        );

        #[cfg(not(windows))]
        {
            if ((native_audio && (s.mic || s.system_audio || s.play_audio)) || s.speak_labels)
                && crate::options::executable("pacat").is_none()
            {
                ui.label(
                    RichText::new(
                        "Warning: pacat was not found on PATH (required for Linux audio).",
                    )
                    .size(11.5)
                    .color(p.amber),
                );
            }
            if s.speak_labels && crate::options::executable("espeak-ng").is_none() {
                ui.label(
                    RichText::new(
                        "Warning: espeak-ng was not found on PATH (required for Speak labels).",
                    )
                    .size(11.5)
                    .color(p.amber),
                );
            }
        }
    }

    fn settings_wake_tab(
        &mut self,
        ui: &mut egui::Ui,
        p: &Palette,
        save_immediate: &mut bool,
        mark_debounced: &mut bool,
    ) {
        let native_audio = self.state.base_opts.transport() == Transport::Rust;
        let s = &mut self.state.settings;
        if !native_audio {
            ui.label(
                RichText::new(
                    "Wake-word listening is unavailable with Chromium transport (--transport chrome). Omit --transport chrome to use offline wake-word listening.",
                )
                .size(11.5)
                .color(p.amber),
            );
        }
        ui.add_enabled_ui(native_audio, |ui| {
            ui.horizontal(|ui| {
                let enable_hint = if native_audio {
                    "Start the offline wake-word listener automatically"
                } else {
                    "Unavailable with Chromium transport (--transport chrome)"
                };
                if toggle_chip(
                    ui,
                    p,
                    &mut s.wake_enabled,
                    "Enabled by default",
                    native_audio,
                    false,
                )
                .on_hover_text(enable_hint)
                .clicked()
                    && native_audio
                {
                    *save_immediate = true;
                }
                let chimes_hint = if native_audio {
                    "Play local chimes when wake/stop phrases trigger"
                } else {
                    "Unavailable with Chromium transport (--transport chrome)"
                };
                if toggle_chip(
                    ui,
                    p,
                    &mut s.wake_chimes,
                    "Audio chimes",
                    native_audio,
                    false,
                )
                .on_hover_text(chimes_hint)
                .clicked()
                    && native_audio
                {
                    *save_immediate = true;
                }
                ui.add_space(8.0);
                ui.label(RichText::new("Threshold").size(12.0).color(p.muted));
                let thr_resp = ui.add(
                    egui::Slider::new(&mut s.wake_threshold, 0.05..=0.95)
                        .step_by(0.01)
                        .clamping(egui::SliderClamping::Edits),
                );
                if native_audio
                    && (thr_resp.drag_stopped() || (thr_resp.changed() && !thr_resp.dragged()))
                {
                    *save_immediate = true;
                } else if native_audio && thr_resp.changed() {
                    *mark_debounced = true;
                }
            });

            ui.columns(2, |cols| {
                cols[0].label(
                    RichText::new("Start phrases (one per line)")
                        .size(11.5)
                        .color(p.muted),
                );
                let start_resp = cols[0].add(
                    TextEdit::multiline(&mut s.wake_start_text)
                        .font(FontId::proportional(12.5))
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .hint_text(RichText::new("hey freefall").color(p.faint)),
                );
                if native_audio && start_resp.changed() {
                    *mark_debounced = true;
                }
                if native_audio && start_resp.lost_focus() && s.dirty_since.is_some() {
                    *save_immediate = true;
                }

                cols[1].label(
                    RichText::new("Stop phrases (one per line)")
                        .size(11.5)
                        .color(p.muted),
                );
                let stop_resp = cols[1].add(
                    TextEdit::multiline(&mut s.wake_stop_text)
                        .font(FontId::proportional(12.5))
                        .desired_rows(2)
                        .desired_width(f32::INFINITY)
                        .hint_text(RichText::new("stop freefall").color(p.faint)),
                );
                if native_audio && stop_resp.changed() {
                    *mark_debounced = true;
                }
                if native_audio && stop_resp.lost_focus() && s.dirty_since.is_some() {
                    *save_immediate = true;
                }
            });

            ui.horizontal(|ui| {
                row_label(ui, p, "Model dir");
                let dir_resp = ui.add_sized(
                    Vec2::new(ui.available_width(), 24.0),
                    TextEdit::singleline(&mut s.wake_model_dir)
                        .font(FontId::proportional(12.0))
                        .hint_text(RichText::new("Default offline model cache").color(p.faint)),
                );
                if native_audio && dir_resp.changed() {
                    *mark_debounced = true;
                }
                if native_audio && dir_resp.lost_focus() && s.dirty_since.is_some() {
                    *save_immediate = true;
                }
            });
        });
    }

    fn settings_actions_tab(&mut self, ui: &mut egui::Ui, p: &Palette, save_immediate: &mut bool) {
        let s = &mut self.state.settings;

        if s.actions.is_empty() {
            ui.label(
                RichText::new("No local @ff actions configured yet.")
                    .size(12.0)
                    .color(p.muted),
            );
        } else {
            let entries: Vec<(String, String, String)> = s
                .actions
                .entries()
                .iter()
                .map(|(name, action)| {
                    (
                        name.clone(),
                        action.description.clone(),
                        format_argv(&action.argv),
                    )
                })
                .collect();
            let mut to_edit: Option<String> = None;
            let mut to_remove: Option<String> = None;
            for (name, desc, cmd) in entries {
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new(format!("@ff {name}"))
                                    .size(12.0)
                                    .strong()
                                    .color(p.accent),
                            );
                            ui.label(RichText::new(&desc).size(11.5).color(p.text));
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if button(
                                    ui,
                                    "Remove",
                                    p.ghost_tint(),
                                    Lead::None,
                                    true,
                                    ButtonSpec::GHOST,
                                )
                                .clicked()
                                {
                                    to_remove = Some(name.clone());
                                }
                                if button(
                                    ui,
                                    "Edit",
                                    p.ghost_tint(),
                                    Lead::None,
                                    true,
                                    ButtonSpec::GHOST,
                                )
                                .clicked()
                                {
                                    to_edit = Some(name.clone());
                                }
                            });
                        });
                        ui.label(RichText::new(cmd).size(11.0).monospace().color(p.muted));
                    });
            }
            if let Some(name) = to_edit {
                s.begin_edit_action(&name);
            }
            if let Some(name) = to_remove
                && s.remove_action(&name)
            {
                *save_immediate = true;
            }
        }

        let heading = if let Some(editing) = &s.editing_action {
            format!("Edit @ff {editing}")
        } else {
            "Add @ff action".to_owned()
        };
        ui.label(RichText::new(heading).size(12.0).color(p.muted));

        ui.horizontal(|ui| {
            ui.add_sized(
                Vec2::new(130.0, 24.0),
                TextEdit::singleline(&mut s.action_name)
                    .font(FontId::proportional(12.0))
                    .hint_text(RichText::new("name (e.g. os)").color(p.faint)),
            );
            ui.add_sized(
                Vec2::new(ui.available_width(), 24.0),
                TextEdit::singleline(&mut s.action_description)
                    .font(FontId::proportional(12.0))
                    .hint_text(
                        RichText::new("One-line description shown to Skydive").color(p.faint),
                    ),
            );
        });
        ui.horizontal(|ui| {
            let btn_label = if s.editing_action.is_some() {
                "Update"
            } else {
                "Add"
            };
            let has_draft = !s.action_name.trim().is_empty()
                && !s.action_description.trim().is_empty()
                && !s.action_argv.trim().is_empty();
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if s.editing_action.is_some()
                    && button(
                        ui,
                        "Cancel",
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::CHIP,
                    )
                    .clicked()
                {
                    s.cancel_edit_action();
                }
                let submit = action_button(
                    ui,
                    p,
                    btn_label,
                    p.primary_tint(),
                    has_draft,
                    ButtonSpec::CHIP,
                );
                let cmd_resp = ui.add_sized(
                    Vec2::new(ui.available_width(), 24.0),
                    TextEdit::singleline(&mut s.action_argv)
                        .font(FontId::monospace(11.5))
                        .hint_text(
                            RichText::new("argv (e.g. hyprctl dispatch workspace 10)")
                                .color(p.faint),
                        ),
                );
                let enter =
                    has_draft && cmd_resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if submit.clicked() || enter {
                    match s.commit_action_draft() {
                        Ok(()) => *save_immediate = true,
                        Err(err) => s.action_error = Some(err.to_string()),
                    }
                }
            });
        });
        if let Some(err) = &s.action_error {
            ui.label(RichText::new(err).size(11.5).color(p.red_text));
        }
    }

    fn settings_diagnostics_tab(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        p: &Palette,
        now: Instant,
    ) {
        let running = self.state.diagnostics.running;
        let has_report = self.state.diagnostics.report.is_some();
        let copied = self.state.diagnostics.copied_recently(now);
        let mut run_clicked = false;
        let mut copy_clicked = false;

        ui.horizontal(|ui| {
            let (run_label, run_tint, run_lead) = if running {
                ("Checking…", p.warning_tint(), Lead::Spinner)
            } else if has_report {
                ("Refresh", p.primary_tint(), Lead::None)
            } else {
                ("Run check", p.primary_tint(), Lead::None)
            };
            if button(
                ui,
                run_label,
                run_tint,
                run_lead,
                !running,
                ButtonSpec::CHIP,
            )
            .on_hover_text(
                "Run local diagnostics and ChatGPT/Skydive account checks (no WebRTC session)",
            )
            .clicked()
            {
                run_clicked = true;
            }

            let copy_label = if copied { "Copied" } else { "Copy diagnostics" };
            let copy_tint = if copied {
                p.ok_tint()
            } else {
                p.secondary_tint()
            };
            if action_button(ui, p, copy_label, copy_tint, has_report, ButtonSpec::CHIP)
                .on_hover_text("Copy redacted diagnostics report for bug reports")
                .clicked()
            {
                copy_clicked = true;
            }

            if has_report {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let details_label = if self.state.diagnostics.show_details {
                        "Hide details"
                    } else {
                        "All details"
                    };
                    if button(
                        ui,
                        details_label,
                        p.ghost_tint(),
                        Lead::None,
                        true,
                        ButtonSpec::GHOST,
                    )
                    .clicked()
                    {
                        self.state.diagnostics.show_details = !self.state.diagnostics.show_details;
                    }
                });
            }
        });

        if run_clicked && let Some(action) = self.state.request_diagnostics() {
            self.dispatch(action);
        }
        if copy_clicked && let Some(text) = self.state.diagnostics_copy_text() {
            ctx.copy_text(text);
            self.state.mark_diagnostics_copied(now);
        }

        let Some(report) = &self.state.diagnostics.report else {
            let msg = if self.state.diagnostics.running {
                "Running local diagnostics and account checks…"
            } else {
                "Checks display & overlay support, helper binaries, local tools, wake-word model cache, and ChatGPT/Skydive account availability. No WebRTC session is started."
            };
            ui.label(RichText::new(msg).size(12.0).color(p.muted));
            return;
        };

        let summary_rows = report.summary_rows();
        let groups = [
            "Display & Overlay",
            "Helpers & Tools",
            "Wake model",
            "Auth & Account",
        ];
        for group in groups {
            let rows: Vec<_> = summary_rows.iter().filter(|r| r.group == group).collect();
            if rows.is_empty() {
                continue;
            }
            Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(Margin::symmetric(8, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing = Vec2::new(6.0, 4.0);
                    ui.label(RichText::new(group).size(11.5).strong().color(p.muted));
                    for row in rows {
                        ui.horizontal_top(|ui| {
                            severity_badge(ui, p, row.severity);
                            ui.label(RichText::new(row.label).size(12.0).strong().color(p.text));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&row.value)
                                        .size(12.0)
                                        .color(severity_text_color(p, row.severity)),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                        });
                    }
                });
        }

        if self.state.diagnostics.show_details {
            for section in &report.sections {
                Frame::new()
                    .fill(p.panel)
                    .stroke(Stroke::new(1.0, p.border))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(Margin::symmetric(8, 6))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing = Vec2::new(6.0, 3.0);
                        ui.label(
                            RichText::new(&section.title)
                                .size(11.5)
                                .strong()
                                .color(p.muted),
                        );
                        for check in &section.checks {
                            ui.horizontal_top(|ui| {
                                severity_badge(ui, p, check.severity);
                                ui.label(
                                    RichText::new(&check.key)
                                        .size(11.0)
                                        .monospace()
                                        .color(p.muted),
                                );
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&check.value)
                                            .size(11.0)
                                            .monospace()
                                            .color(severity_text_color(p, check.severity)),
                                    )
                                    .selectable(true)
                                    .wrap(),
                                );
                            });
                        }
                    });
            }
        }
    }

    fn mode_badge(&self) -> &'static str {
        match self.state.base_opts.mode {
            Mode::Linux => "Linux",
            Mode::Windows => "Windows",
            Mode::Sandbox => "Sandbox",
            Mode::Android => "Android",
            Mode::Ios => "iOS",
        }
    }

    fn target_bar_width(&self) -> f32 {
        if self.state.expanded {
            expanded_bar_width(self.state.base_opts.mode)
        } else if self.voice_capsule() {
            glass::VOICE_WIDTH
        } else if self.prompt_open
            || !self.state.prompt_draft.is_empty()
            || self.status_needs_attention(Instant::now())
            || self.state.update.show_banner()
            || self.state.pending_confirm.is_some()
            || self
                .state
                .planner_status
                .as_ref()
                .is_some_and(|s| s.awaiting_reply)
            || self.state.sign_in.is_visible()
        {
            BAR_WIDTH_COLLAPSED
        } else {
            let mut compact = BAR_WIDTH_COMPACT;
            if self.state.live_overlay.is_some() {
                compact += ButtonSpec::CLOSE.min_width + 6.0;
            }
            if self.state.connection == ConnectionState::Disconnected
                && !self.state.sign_in.is_in_progress()
                && self.state.needs_sign_in()
            {
                compact += ButtonSpec::ACTION.min_width - ButtonSpec::CLOSE.min_width;
            }
            compact
        }
    }

    fn step_mic_smoother(&mut self, now: Instant) -> bool {
        let mic_target = if self.state.mic_wave_active() {
            self.state.mic_level
        } else {
            self.mic_smoother.reset();
            0.0
        };
        self.mic_smoother.step(mic_target, now)
    }

    /// Keeps the window exactly the size of its content. Equal size limits make
    /// tiling compositors float the bar.
    fn fit_size(&mut self, ctx: &egui::Context, width: f32, content_height: f32) {
        self.fit_size_at(ctx, width, content_height, Instant::now());
    }

    fn fit_size_at(&mut self, ctx: &egui::Context, width: f32, content_height: f32, now: Instant) {
        let size = Vec2::new(width, content_height.ceil());
        if (size - self.requested_size).abs().max_elem() < 0.5 {
            // The compositor sometimes drops a resize, which leaves the expanded controls
            // squeezed into the collapsed window. Ask again while the real size disagrees.
            let actual = ctx.input(|i| i.viewport().inner_rect.map(|rect| rect.size()));
            let mismatched = actual.is_some_and(|actual| (actual - size).abs().max_elem() > 2.0);
            if !mismatched {
                self.resize_retries = 0;
                return;
            }
            if self.resize_retries >= MAX_RESIZE_RETRIES {
                return;
            }
            let elapsed = now.saturating_duration_since(self.requested_at);
            if elapsed < RESIZE_RETRY_DELAY {
                ctx.request_repaint_after(RESIZE_RETRY_DELAY.saturating_sub(elapsed));
                return;
            }
            self.resize_retries += 1;
        } else {
            self.resize_retries = 0;
        }
        self.requested_size = size;
        self.requested_at = now;
        ctx.send_viewport_cmd(ViewportCommand::MinInnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::MaxInnerSize(size));
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
    }
}

#[derive(Clone, Copy)]
struct Palette {
    dark: bool,
    panel: Color32,
    surface: Color32,
    raised: Color32,
    input: Color32,
    border: Color32,
    text: Color32,
    muted: Color32,
    faint: Color32,
    primary: Color32,
    on_primary: Color32,
    accent: Color32,
    accent_bg: Color32,
    ok: Color32,
    ok_bg: Color32,
    amber: Color32,
    warn_bg: Color32,
    red: Color32,
    red_text: Color32,
    err_bg: Color32,
    log_bg: Color32,
}

impl Palette {
    const LIGHT: Self = Self {
        dark: false,
        panel: Color32::from_rgb(251, 252, 255),
        surface: Color32::from_rgb(237, 241, 248),
        raised: Color32::WHITE,
        input: Color32::from_rgb(241, 244, 250),
        border: Color32::from_rgb(219, 226, 238),
        text: Color32::from_rgb(19, 29, 49),
        muted: Color32::from_rgb(75, 89, 112),
        faint: Color32::from_rgb(97, 110, 133),
        primary: Color32::from_rgb(24, 38, 65),
        on_primary: Color32::from_rgb(250, 250, 250),
        accent: Color32::from_rgb(26, 92, 205),
        accent_bg: Color32::from_rgb(223, 236, 255),
        ok: Color32::from_rgb(15, 126, 89),
        ok_bg: Color32::from_rgb(222, 243, 230),
        amber: Color32::from_rgb(170, 90, 0),
        warn_bg: Color32::from_rgb(252, 240, 216),
        red: Color32::from_rgb(208, 48, 48),
        red_text: Color32::from_rgb(180, 34, 34),
        err_bg: Color32::from_rgb(251, 230, 230),
        log_bg: Color32::from_rgb(241, 245, 251),
    };

    const DARK: Self = Self {
        dark: true,
        panel: Color32::from_rgb(24, 29, 40),
        surface: Color32::from_rgb(39, 46, 62),
        raised: Color32::from_rgb(63, 75, 97),
        input: Color32::from_rgb(33, 40, 55),
        border: Color32::from_rgb(57, 67, 86),
        text: Color32::from_rgb(245, 248, 255),
        muted: Color32::from_rgb(188, 199, 220),
        faint: Color32::from_rgb(153, 167, 193),
        primary: Color32::from_rgb(238, 245, 255),
        on_primary: Color32::from_rgb(21, 33, 58),
        accent: Color32::from_rgb(131, 189, 255),
        accent_bg: Color32::from_rgb(38, 64, 98),
        ok: Color32::from_rgb(99, 222, 185),
        ok_bg: Color32::from_rgb(20, 48, 32),
        amber: Color32::from_rgb(236, 168, 72),
        warn_bg: Color32::from_rgb(56, 38, 16),
        red: Color32::from_rgb(206, 60, 60),
        red_text: Color32::from_rgb(250, 142, 142),
        err_bg: Color32::from_rgb(62, 24, 24),
        log_bg: Color32::from_rgb(18, 23, 33),
    };

    fn for_theme(theme: BarTheme) -> Self {
        match theme {
            BarTheme::Light => Self::LIGHT,
            BarTheme::Dark => Self::DARK,
        }
    }

    fn primary_tint(&self) -> Tint {
        Tint::solid(self.primary, self.on_primary)
    }

    fn danger_tint(&self) -> Tint {
        Tint::solid(self.red, Color32::WHITE)
    }

    fn secondary_tint(&self) -> Tint {
        Tint {
            fill: self.surface,
            stroke: self.surface,
            text: self.text,
        }
    }

    fn accent_tint(&self) -> Tint {
        Tint {
            fill: self.accent_bg,
            stroke: self.accent_bg,
            text: self.accent,
        }
    }

    fn warning_tint(&self) -> Tint {
        Tint {
            fill: self.warn_bg,
            stroke: mix(self.warn_bg, self.amber, 0.55),
            text: self.amber,
        }
    }

    fn ok_tint(&self) -> Tint {
        Tint {
            fill: self.ok_bg,
            stroke: mix(self.ok_bg, self.ok, 0.45),
            text: self.ok,
        }
    }

    fn error_tint(&self) -> Tint {
        Tint {
            fill: self.err_bg,
            stroke: mix(self.err_bg, self.red_text, 0.55),
            text: self.red_text,
        }
    }

    fn off_tint(&self) -> Tint {
        Tint {
            fill: self.surface,
            stroke: self.surface,
            text: self.muted,
        }
    }

    /// The chosen option inside a segmented control.
    fn segment_on(&self) -> Tint {
        Tint {
            fill: self.raised,
            stroke: self.border,
            text: self.text,
        }
    }

    fn segment_off(&self) -> Tint {
        Tint::solid(Color32::TRANSPARENT, self.muted)
    }

    fn ghost_tint(&self) -> Tint {
        Tint::solid(Color32::TRANSPARENT, self.muted)
    }

    fn disabled(&self, tint: Tint) -> Tint {
        if tint.fill == Color32::TRANSPARENT {
            return Tint::solid(Color32::TRANSPARENT, self.faint);
        }
        Tint {
            fill: mix(tint.fill, self.panel, 0.6),
            stroke: mix(tint.stroke, self.panel, 0.6),
            text: mix(tint.text, self.panel, 0.5),
        }
    }
}

fn mix(a: Color32, b: Color32, t: f32) -> Color32 {
    let lerp = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t).round() as u8;
    Color32::from_rgb(lerp(a.r(), b.r()), lerp(a.g(), b.g()), lerp(a.b(), b.b()))
}

#[derive(Clone, Copy)]
struct Tint {
    fill: Color32,
    stroke: Color32,
    text: Color32,
}

impl Tint {
    const fn solid(fill: Color32, text: Color32) -> Self {
        Self {
            fill,
            stroke: fill,
            text,
        }
    }

    fn pressed(self, amount: f32) -> Self {
        if self.fill == Color32::TRANSPARENT {
            return Self {
                fill: self.text.gamma_multiply(amount),
                ..self
            };
        }
        Self {
            fill: mix(self.fill, self.text, amount),
            stroke: mix(self.stroke, self.text, amount),
            text: self.text,
        }
    }
}

/// Shapes drawn instead of glyphs the bundled fonts lack.
#[derive(Clone, Copy)]
enum Lead {
    None,
    Dot {
        filled: bool,
    },
    Spinner,
    Start,
    Stop,
    More,
    Pane(BarPane),
    Erase,
    Preview,
    Send,
    Collapse,
    Cross,
    Mic {
        on: bool,
    },
    /// Level bars shown while the microphone is being listened to.
    Wave {
        level: f32,
    },
    Eye {
        visible: bool,
    },
}

#[derive(Clone, Copy)]
struct ButtonSpec {
    font: f32,
    height: f32,
    min_width: f32,
    pad: f32,
    radius: u8,
}

impl ButtonSpec {
    const ACTION: Self = Self {
        font: 13.5,
        height: 32.0,
        min_width: 82.0,
        pad: 15.0,
        radius: 16,
    };
    const CHIP: Self = Self {
        font: 12.0,
        height: 24.0,
        min_width: 0.0,
        pad: 10.0,
        radius: 12,
    };
    const TAB: Self = Self {
        font: 13.,
        height: 30.0,
        min_width: 0.0,
        pad: 10.0,
        radius: 10,
    };
    const SEGMENT: Self = Self {
        font: 12.0,
        height: 24.0,
        min_width: 0.0,
        pad: 11.0,
        radius: 12,
    };
    const GHOST: Self = Self {
        font: 12.0,
        height: 22.0,
        min_width: 0.0,
        pad: 6.0,
        radius: 6,
    };
    const TINY: Self = Self {
        font: 11.0,
        height: 18.0,
        min_width: 0.0,
        pad: 5.0,
        radius: 5,
    };
    const CLOSE: Self = Self {
        font: 17.0,
        height: 32.0,
        min_width: 32.0,
        pad: 6.0,
        radius: 16,
    };
    const BADGE: Self = Self {
        font: 11.0,
        height: 22.0,
        min_width: 22.0,
        pad: 5.0,
        radius: 11,
    };
}

const LEAD_SIZE: f32 = 7.0;
const LEAD_GAP: f32 = 6.0;

fn button(
    ui: &mut egui::Ui,
    label: &str,
    tint: Tint,
    lead: Lead,
    enabled: bool,
    spec: ButtonSpec,
) -> egui::Response {
    let response = button_raw(ui, label, tint, lead, enabled, spec);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response
}

fn button_raw(
    ui: &mut egui::Ui,
    label: &str,
    tint: Tint,
    lead: Lead,
    enabled: bool,
    spec: ButtonSpec,
) -> egui::Response {
    let font = FontId::proportional(spec.font);
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), tint.text)
        .size()
        .x;
    let icon_width = match lead {
        Lead::None => 0.0,
        Lead::Eye { .. } | Lead::Pane(_) | Lead::Start | Lead::Stop => 14.0,
        _ => LEAD_SIZE,
    };
    let lead_width = match lead {
        Lead::None => 0.0,
        _ if label.is_empty() => icon_width,
        _ => icon_width + LEAD_GAP,
    };
    let width = (text_width + lead_width + spec.pad * 2.0).max(spec.min_width);
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, spec.height), sense);

    if ui.is_rect_visible(rect) {
        let tint = if response.is_pointer_button_down_on() {
            tint.pressed(0.2)
        } else if response.hovered() && enabled {
            tint.pressed(0.1)
        } else {
            tint
        };
        let stroke = if response.has_focus() {
            Stroke::new(1.5, ui.visuals().selection.stroke.color)
        } else {
            Stroke::new(1.0, tint.stroke)
        };
        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::same(spec.radius),
            tint.fill,
            stroke,
            StrokeKind::Inside,
        );
        let galley = painter.layout_no_wrap(label.to_owned(), font, tint.text);
        let content_width = galley.size().x + lead_width;
        let left = rect.center().x - content_width / 2.0;
        let center = Pos2::new(left + icon_width / 2.0, rect.center().y);
        match lead {
            Lead::None => {}
            Lead::Dot { filled: true } => {
                painter.circle_filled(center, LEAD_SIZE / 2.0, tint.text);
            }
            Lead::Dot { filled: false } => {
                painter.circle_stroke(center, LEAD_SIZE / 2.0 - 0.75, Stroke::new(1.5, tint.text));
            }
            Lead::Spinner => egui::Spinner::new()
                .color(tint.text)
                .paint_at(ui, egui::Rect::from_center_size(center, Vec2::splat(13.0))),
            Lead::Start => {
                painter.add(egui::Shape::convex_polygon(
                    vec![
                        center + Vec2::new(-3.5, -6.),
                        center + Vec2::new(6., 0.),
                        center + Vec2::new(-3.5, 6.),
                    ],
                    tint.text,
                    Stroke::new(1.5, tint.text),
                ));
            }
            Lead::Stop => {
                painter.rect_filled(
                    egui::Rect::from_center_size(center, Vec2::splat(11.5)),
                    3,
                    tint.text,
                );
            }
            Lead::More => {
                for x in [-5., 0., 5.] {
                    painter.circle_filled(center + Vec2::new(x, 0.), 1.55, tint.text);
                }
            }
            Lead::Preview => {
                let pen = Stroke::new(1.5, tint.text);
                painter.rect_stroke(
                    egui::Rect::from_center_size(center, Vec2::new(16., 12.)),
                    3,
                    pen,
                    StrokeKind::Inside,
                );
                painter.add(egui::Shape::convex_polygon(
                    vec![
                        center + Vec2::new(-1.8, -3.),
                        center + Vec2::new(3., 0.),
                        center + Vec2::new(-1.8, 3.),
                    ],
                    tint.text,
                    Stroke::NONE,
                ));
            }
            Lead::Erase => {
                let pen = Stroke::new(1.5, tint.text);
                let at = |x, y| center + Vec2::new(x, y);
                painter.add(egui::Shape::closed_line(
                    vec![
                        at(-7., 2.),
                        at(1.5, -6.5),
                        at(7., -1.),
                        at(0., 6.),
                        at(-3., 6.),
                    ],
                    pen,
                ));
                painter.line_segment([at(-3., -2.), at(2.5, 3.5)], pen);
                painter.line_segment([at(-2., 6.), at(8., 6.)], pen);
            }
            Lead::Pane(pane) => glass::pane_icon(painter, center, pane, tint.text),
            Lead::Send => {
                let stroke = Stroke::new(1.6, tint.text);
                painter.line_segment(
                    [center + Vec2::new(0.0, 5.0), center + Vec2::new(0.0, -4.5)],
                    stroke,
                );
                painter.add(egui::Shape::line(
                    vec![
                        center + Vec2::new(-4.0, -0.5),
                        center + Vec2::new(0.0, -4.6),
                        center + Vec2::new(4.0, -0.5),
                    ],
                    stroke,
                ));
            }
            Lead::Collapse => {
                let dy = -2.0;
                let points = vec![
                    center + Vec2::new(-4.0, -dy),
                    center + Vec2::new(0.0, dy),
                    center + Vec2::new(4.0, -dy),
                ];
                painter.add(egui::Shape::line(points, Stroke::new(1.5, tint.text)));
            }
            Lead::Cross => {
                let stroke = Stroke::new(1.5, tint.text);
                for sign in [-1.0, 1.0] {
                    painter.line_segment(
                        [
                            center + Vec2::new(-3.5, -3.5 * sign),
                            center + Vec2::new(3.5, 3.5 * sign),
                        ],
                        stroke,
                    );
                }
            }
            Lead::Mic { on } => paint_mic(painter, rect.center(), tint.text, on),
            Lead::Wave { level } => paint_wave(painter, rect.center(), tint.text, level),
            Lead::Eye { visible } => {
                let eye_center = if label.is_empty() {
                    rect.center()
                } else {
                    center
                };
                paint_eye(painter, eye_center, tint.text, visible);
            }
        }
        painter.galley(
            Pos2::new(left + lead_width, rect.center().y - galley.size().y / 2.0),
            galley,
            tint.text,
        );
    }

    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn audio_device_picker(
    ui: &mut egui::Ui,
    p: &Palette,
    label: &str,
    id_salt: &str,
    width: f32,
    selected: &mut Option<String>,
    devices: &[AudioDevice],
) -> bool {
    let mut changed = false;
    let (selected_text, unavailable) = selection_display(selected.as_deref(), devices);
    ui.horizontal(|ui| {
        row_label(ui, p, label);
        let text_color = if unavailable { p.amber } else { p.text };
        let combo = egui::ComboBox::from_id_salt(id_salt)
            .width(width)
            .selected_text(RichText::new(&selected_text).size(12.0).color(text_color))
            .show_ui(ui, |ui| {
                if ui
                    .selectable_label(selected.is_none(), "System default")
                    .clicked()
                    && selected.is_some()
                {
                    *selected = None;
                    changed = true;
                }
                for dev in devices {
                    let is_selected = selected.as_deref() == Some(dev.id.as_str())
                        || selected.as_deref() == Some(dev.label.as_str());
                    let item_text = if dev.is_default {
                        format!("{} (default)", dev.label)
                    } else {
                        dev.label.clone()
                    };
                    let mut resp = ui.selectable_label(is_selected, item_text);
                    if dev.label != dev.id {
                        resp = resp.on_hover_text(&dev.id);
                    }
                    if resp.clicked() && selected.as_deref() != Some(dev.id.as_str()) {
                        *selected = Some(dev.id.clone());
                        changed = true;
                    }
                }
            });
        if unavailable {
            combo.response.on_hover_text(
                "Saved device is currently disconnected; Freefall will fall back to the system default.",
            );
        }
    });
    changed
}

const SWITCH_SIZE: Vec2 = Vec2::new(28.0, 16.0);

/// A label with a small switch. Draws no outline or fill of its own.
fn toggle_chip(
    ui: &mut egui::Ui,
    palette: &Palette,
    selected: &mut bool,
    label: &str,
    enabled: bool,
    warning: bool,
) -> egui::Response {
    let spec = ButtonSpec::CHIP;
    let font = FontId::proportional(spec.font + 0.5);
    let text_width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), palette.text)
        .size()
        .x;
    let gap = 8.0;
    let width = text_width + gap + SWITCH_SIZE.x + 12.0;
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, spec.height), sense);
    if response.clicked() {
        *selected = !*selected;
    }

    if ui.is_rect_visible(rect) {
        let on = *selected;
        let mut text_color = if on { palette.text } else { palette.muted };
        let mut track = match (on, warning) {
            (true, true) => palette.amber,
            (true, false) => palette.accent,
            (false, _) => mix(palette.panel, palette.text, 0.16),
        };
        let mut knob = if on {
            if palette.dark {
                palette.panel
            } else {
                Color32::WHITE
            }
        } else {
            mix(palette.panel, palette.text, 0.6)
        };
        if !enabled {
            text_color = palette.faint;
            track = mix(track, palette.panel, 0.6);
            knob = mix(knob, palette.panel, 0.4);
        } else if response.hovered() {
            text_color = palette.text;
        }
        let painter = ui.painter();
        let galley = painter.layout_no_wrap(label.to_owned(), font, text_color);
        painter.galley(
            Pos2::new(rect.left() + 2.0, rect.center().y - galley.size().y / 2.0),
            galley,
            text_color,
        );
        let switch = egui::Rect::from_center_size(
            Pos2::new(rect.right() - 10.0 - SWITCH_SIZE.x / 2.0, rect.center().y),
            SWITCH_SIZE,
        );
        painter.rect_filled(switch, CornerRadius::same(8), track);
        if response.has_focus() {
            painter.rect_stroke(
                switch.expand(2.0),
                CornerRadius::same(10),
                Stroke::new(1.5, ui.visuals().selection.stroke.color),
                StrokeKind::Outside,
            );
        }
        let travel = SWITCH_SIZE.x / 2.0 - SWITCH_SIZE.y / 2.0;
        let t = ui.ctx().animate_bool_with_time(response.id, on, 0.14);
        let knob_x = switch.center().x + (2. * t - 1.) * travel;
        painter.circle_filled(Pos2::new(knob_x, switch.center().y), 5.75, knob);
    }

    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::CheckBox, enabled, *selected, label)
    });
    if enabled {
        response.on_hover_cursor(egui::CursorIcon::PointingHand)
    } else {
        response
    }
}

fn action_button(
    ui: &mut egui::Ui,
    palette: &Palette,
    label: &str,
    tint: Tint,
    enabled: bool,
    spec: ButtonSpec,
) -> egui::Response {
    let tint = if enabled {
        tint
    } else {
        palette.disabled(palette.secondary_tint())
    };
    button(ui, label, tint, Lead::None, enabled, spec)
}

fn severity_text_color(p: &Palette, severity: ProbeSeverity) -> Color32 {
    match severity {
        ProbeSeverity::Ok => p.text,
        ProbeSeverity::Warn => p.amber,
        ProbeSeverity::Error => p.red_text,
        ProbeSeverity::Info => p.muted,
    }
}

fn severity_badge(ui: &mut egui::Ui, p: &Palette, severity: ProbeSeverity) {
    let (label, tint) = match severity {
        ProbeSeverity::Ok => ("OK", p.ok_tint()),
        ProbeSeverity::Warn => ("WARN", p.warning_tint()),
        ProbeSeverity::Error => ("ERR", p.error_tint()),
        ProbeSeverity::Info => ("INFO", p.off_tint()),
    };
    Frame::new()
        .fill(tint.fill)
        .stroke(Stroke::new(1.0, tint.stroke))
        .corner_radius(CornerRadius::same(4))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(
                RichText::new(label)
                    .size(10.0)
                    .strong()
                    .monospace()
                    .color(tint.text),
            );
        });
}

fn paint_mic(painter: &egui::Painter, center: Pos2, color: Color32, on: bool) {
    let stroke = Stroke::new(1.5, color);
    let capsule = egui::Rect::from_center_size(center + Vec2::new(0.0, -2.5), Vec2::new(6.0, 9.0));
    painter.rect_stroke(capsule, CornerRadius::same(3), stroke, StrokeKind::Inside);
    let cradle: Vec<Pos2> = (0..=12)
        .map(|i| {
            let angle = std::f32::consts::PI * i as f32 / 12.0;
            center + Vec2::new(5.0 * angle.cos(), -1.0 + 5.0 * angle.sin())
        })
        .collect();
    painter.add(egui::Shape::line(cradle, stroke));
    painter.line_segment(
        [center + Vec2::new(0.0, 4.0), center + Vec2::new(0.0, 6.5)],
        stroke,
    );
    if !on {
        painter.line_segment(
            [center + Vec2::new(-6.0, -7.0), center + Vec2::new(6.0, 7.0)],
            Stroke::new(1.75, color),
        );
    }
}

/// A five-bar meter. The silhouette stays legible even in silence.
fn paint_wave(painter: &egui::Painter, center: Pos2, color: Color32, level: f32) {
    const BARS: [(f32, f32); 5] = [(-8., 0.28), (-4., 0.82), (0., 1.), (4., 0.6), (8., 0.36)];
    let level = level.clamp(0.0, 1.0);
    for (x, weight) in BARS {
        let height = 3.0 + (5. + 11. * level) * weight;
        let bar = egui::Rect::from_center_size(center + Vec2::new(x, 0.0), Vec2::new(2.5, height));
        painter.rect_filled(bar, CornerRadius::same(2), color);
    }
}

fn paint_eye(painter: &egui::Painter, center: Pos2, color: Color32, visible: bool) {
    let stroke = Stroke::new(1.5, color);
    let rx = 6.2;
    let ry = 3.8;
    let arc = |sign: f32| -> Vec<Pos2> {
        (0..=12)
            .map(|i| {
                let t = i as f32 / 12.0;
                let x = -rx + 2.0 * rx * t;
                let y = sign * ry * (std::f32::consts::PI * t).sin();
                center + Vec2::new(x, y)
            })
            .collect()
    };
    painter.add(egui::Shape::line(arc(-1.0), stroke));
    painter.add(egui::Shape::line(arc(1.0), stroke));
    if visible {
        painter.circle_filled(center, 2.0, color);
    } else {
        painter.circle_stroke(center, 1.8, Stroke::new(1.3, color));
        painter.line_segment(
            [center + Vec2::new(-5.5, -5.5), center + Vec2::new(5.5, 5.5)],
            Stroke::new(1.75, color),
        );
    }
}

fn overlay_eye_button(ui: &mut egui::Ui, p: &Palette, visible: bool) -> egui::Response {
    let (tint, hint, label) = if visible {
        (
            p.accent_tint(),
            "Hide overlay ink without erasing drawings",
            "Hide ink",
        )
    } else {
        (p.warning_tint(), "Show hidden overlay ink", "Show ink")
    };
    let response = button_raw(ui, "", tint, Lead::Eye { visible }, true, ButtonSpec::CLOSE);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, visible, label));
    response.on_hover_text(hint)
}

fn mic_button(ui: &mut egui::Ui, p: &Palette, state: &BarState, level: f32) -> egui::Response {
    let on = state.mic_on();
    let listening = state.mic_wave_active();
    let active_level = if listening {
        sanitize_level(level)
    } else {
        0.0
    };
    let stuck_off = state.is_active() && state.live_mic.is_none();
    let mut tint = match (on, stuck_off) {
        (true, _) => Tint::solid(Color32::TRANSPARENT, p.text),
        (false, true) => Tint::solid(Color32::TRANSPARENT, p.faint),
        (false, false) => p.ghost_tint(),
    };
    if listening {
        tint = if state.expanded {
            p.accent_tint()
        } else {
            Tint::solid(Color32::TRANSPARENT, p.text)
        };
    }
    let lead = if listening {
        Lead::Wave {
            level: active_level,
        }
    } else {
        Lead::Mic { on }
    };
    let hint = match (state.is_active(), state.live_mic) {
        (true, Some(true)) => "Mute the microphone",
        (true, Some(false)) => "Unmute the microphone",
        (true, None) => {
            if state.mic {
                "Microphone turns on at the next Connect"
            } else {
                "This session started without the microphone; turn it on for the next Connect"
            }
        }
        (false, _) if state.wake_word && state.wake_ready => {
            if on {
                "Microphone on for the next session (wake-word listening locally)"
            } else {
                "Microphone off for the next session (wake-word listening locally)"
            }
        }
        (false, _) if on => "Microphone on for the next session (click to turn off)",
        (false, _) => "Microphone off for the next session (click to turn on)",
    };
    let response = button_raw(ui, "", tint, lead, true, ButtonSpec::CLOSE);
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::CheckBox, true, on, "Mic"));
    response.on_hover_text(hint)
}

fn primary_session_button(ui: &mut egui::Ui, p: &Palette, state: &BarState) -> egui::Response {
    if state.connection == ConnectionState::Disconnected {
        if state.sign_in.is_in_progress() {
            return round_button(ui, p.secondary_tint(), Lead::Spinner, "Cancel")
                .on_hover_text("Cancel ChatGPT sign-in");
        }
        if state.needs_sign_in() {
            return button(
                ui,
                "Sign in",
                p.primary_tint(),
                Lead::None,
                true,
                ButtonSpec::ACTION,
            )
            .on_hover_text("Sign in with ChatGPT to connect");
        }
    }
    session_button(ui, p, state.connection, state.expanded)
}

fn session_button(
    ui: &mut egui::Ui,
    p: &Palette,
    state: ConnectionState,
    expanded: bool,
) -> egui::Response {
    let (label, tint, lead, hint) = match state {
        ConnectionState::Disconnected => (
            "Connect",
            p.primary_tint(),
            Lead::Start,
            "Start a Skydive session",
        ),
        ConnectionState::Connecting => (
            "Cancel",
            p.secondary_tint(),
            Lead::Spinner,
            "Cancel the connection",
        ),
        ConnectionState::Connected => (
            "Stop",
            if expanded {
                p.danger_tint()
            } else {
                p.primary_tint()
            },
            Lead::Stop,
            "Stop the session, release input and clear the overlay (Esc twice)",
        ),
        ConnectionState::Demo => (
            "Stop",
            if expanded {
                p.danger_tint()
            } else {
                p.primary_tint()
            },
            Lead::Stop,
            "Stop the local overlay preview",
        ),
    };
    if expanded {
        button(ui, label, tint, lead, true, ButtonSpec::ACTION).on_hover_text(hint)
    } else {
        round_button(ui, tint, lead, label).on_hover_text(hint)
    }
}

/// An icon-only circular button that keeps its spoken name for assistive technology.
fn round_button(ui: &mut egui::Ui, tint: Tint, lead: Lead, label: &'static str) -> egui::Response {
    round_button_enabled(ui, tint, lead, true, label)
}

fn round_button_enabled(
    ui: &mut egui::Ui,
    tint: Tint,
    lead: Lead,
    enabled: bool,
    label: &'static str,
) -> egui::Response {
    let response = button_raw(ui, "", tint, lead, enabled, ButtonSpec::CLOSE);
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, enabled, label));
    response
}

/// One soft track that holds a group of mutually exclusive options.
fn segmented<R>(ui: &mut egui::Ui, p: &Palette, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    Frame::new()
        .fill(p.surface)
        .corner_radius(CornerRadius::same(14))
        .inner_margin(Margin::same(2))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            ui.horizontal(add).inner
        })
        .inner
}

/// The first label of a settings row, padded so the controls after it line up in a column.
fn row_label(ui: &mut egui::Ui, p: &Palette, text: &str) {
    let font = FontId::proportional(12.5);
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, p.muted);
    let width = galley.size().x.max(ROW_LABEL_WIDTH);
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 24.0), Sense::hover());
    ui.painter().galley(
        Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.0),
        galley,
        p.muted,
    );
    response.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Label, true, text));
}

/// A text tab marked by an underline when active.
fn underline_tab(ui: &mut egui::Ui, p: &Palette, label: &str, active: bool) -> egui::Response {
    let font = FontId::proportional(12.5);
    let width = ui
        .painter()
        .layout_no_wrap(label.to_owned(), font.clone(), p.text)
        .size()
        .x;
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, SUBTAB_HEIGHT), Sense::click());
    if ui.is_rect_visible(rect) {
        let color = if active || response.hovered() || response.has_focus() {
            p.text
        } else {
            p.muted
        };
        let painter = ui.painter();
        let galley = painter.layout_no_wrap(label.to_owned(), font, color);
        painter.galley(
            Pos2::new(rect.left(), rect.center().y - galley.size().y / 2.0 - 1.0),
            galley,
            color,
        );
        if active {
            let line = egui::Rect::from_min_max(
                Pos2::new(rect.left(), rect.bottom() - 2.0),
                Pos2::new(rect.right(), rect.bottom()),
            );
            painter.rect_filled(line, CornerRadius::same(1), p.accent);
        }
        if response.has_focus() {
            painter.rect_stroke(
                rect.expand2(Vec2::new(3.0, 0.0)),
                CornerRadius::same(4),
                Stroke::new(1.5, ui.visuals().selection.stroke.color),
                StrokeKind::Inside,
            );
        }
    }
    response.widget_info(|| egui::WidgetInfo::selected(egui::Role::Tab, true, active, label));
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn keycap(ui: &mut egui::Ui, p: &Palette, key: &str) {
    Frame::new()
        .stroke(Stroke::new(1.0, p.border))
        .corner_radius(CornerRadius::same(5))
        .inner_margin(Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(key).size(10.5).color(p.muted));
        });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeDragOutcome {
    /// A native platform drag started cleanly; do not emit `ViewportCommand::StartDrag`.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    Started,
    /// A native platform drag is already in progress; suppress duplicate triggers.
    #[cfg_attr(not(any(windows, test)), allow(dead_code))]
    AlreadyActive,
    /// Native drag could not start; fall back to `ViewportCommand::StartDrag`.
    Fallback,
}

fn dispatch_bar_drag(handle: &egui::Response, start_native: impl FnOnce() -> NativeDragOutcome) {
    if !handle.drag_started_by(egui::PointerButton::Primary) {
        return;
    }
    match start_native() {
        NativeDragOutcome::Started | NativeDragOutcome::AlreadyActive => {}
        NativeDragOutcome::Fallback => {
            handle.ctx.send_viewport_cmd(ViewportCommand::StartDrag);
        }
    }
}

fn configure_visuals(ctx: &egui::Context, p: &Palette) {
    let mut visuals = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.disabled_alpha = 1.0;
    visuals.window_fill = p.panel;
    visuals.window_stroke = Stroke::new(1.0, p.border);
    visuals.panel_fill = p.panel;
    visuals.extreme_bg_color = p.input;
    visuals.faint_bg_color = p.surface;
    visuals.widgets.noninteractive.bg_fill = p.surface;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, p.border);
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, p.text);
    for widget in [
        &mut visuals.widgets.inactive,
        &mut visuals.widgets.hovered,
        &mut visuals.widgets.active,
    ] {
        widget.bg_fill = p.surface;
        widget.weak_bg_fill = p.surface;
        widget.bg_stroke = Stroke::new(1.0, p.border);
        widget.fg_stroke = Stroke::new(1.0, p.text);
        widget.corner_radius = CornerRadius::same(8);
    }
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, mix(p.border, p.accent, 0.5));
    // Fields and value boxes are soft fills; the outline appears on hover and focus only.
    visuals.widgets.inactive.bg_stroke = Stroke::NONE;
    visuals.selection.bg_fill = mix(p.surface, p.primary, 0.35);
    visuals.selection.stroke = Stroke::new(1.5, p.primary);
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;
    ctx.set_visuals(visuals);
    ctx.all_styles_mut(|style| {
        style.spacing.scroll = egui::style::ScrollStyle::thin();
        style.spacing.slider_rail_height = 4.0;
    });
}

impl eframe::App for BarApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0; 4]
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        {
            let mut slot = self.repaint.lock().unwrap();
            if slot.is_none() {
                *slot = Some(ctx.clone());
            }
        }
        self.drain_events(ctx);

        if self.state.base_opts.idle_timeout.is_some()
            && self.state.connection == ConnectionState::Connected
            && ctx.input(|i| {
                i.events.iter().any(|event| {
                    matches!(
                        event,
                        egui::Event::Text(_)
                            | egui::Event::Paste(_)
                            | egui::Event::Key { pressed: true, .. }
                            | egui::Event::PointerButton { pressed: true, .. }
                            | egui::Event::MouseWheel { .. }
                    )
                })
            })
            && should_emit_bar_input(
                self.state.connection,
                self.state.base_opts.idle_timeout,
                &mut self.last_bar_input,
                Instant::now(),
            )
        {
            self.dispatch(BarAction::BarInput);
        }

        if ctx.input(|i| i.viewport().close_requested()) && !self.quitting {
            match self.state.close_behavior(self.tray.is_available()) {
                CloseBehavior::HideToTray => {
                    ctx.send_viewport_cmd(ViewportCommand::CancelClose);
                    self.hide_to_tray(ctx);
                }
                CloseBehavior::Quit => {
                    self.quitting = true;
                    self.flush_settings(ctx);
                    self.dispatch(BarAction::Shutdown);
                }
            }
        }
        self.sync_tray();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        #[cfg(windows)]
        self.windows_drag.sync_window_handle(_frame);
        let ctx = ui.ctx().clone();
        let p = self.palette;
        self.drain_events(&ctx);

        let now = Instant::now();
        self.position_tracker
            .observe(ctx.input(|i| i.viewport().outer_rect), now);
        if self.position_tracker.should_flush(now) {
            self.position_tracker.flush_now();
        } else if self.position_tracker.dirty_since.is_some() {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        if self.state.settings.should_flush(now) {
            self.save_settings_now(&ctx);
        } else if self.state.settings.dirty_since.is_some() {
            ctx.request_repaint_after(Duration::from_millis(80));
        }
        if ctx.input(|i| i.key_pressed(Key::Escape))
            && let Some(action) = self.state.handle_escape(now)
        {
            self.dispatch(action);
        }
        let current_confirm_id = self
            .state
            .pending_confirm
            .as_ref()
            .map(|req| req.command_id.clone());
        if current_confirm_id != self.last_confirm_id {
            if current_confirm_id.is_some() {
                ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(
                    egui::UserAttentionType::Informational,
                ));
            }
            self.last_confirm_id = current_confirm_id;
        }
        if self.state.pending_confirm.is_some() {
            let typing = ctx.egui_wants_keyboard_input();
            let pressed = ctx.input(|i| {
                let alt = i.modifiers.alt && !i.modifiers.ctrl && !i.modifiers.command;
                let plain = !i.modifiers.alt && !i.modifiers.ctrl && !i.modifiers.command;
                [Key::A, Key::Y, Key::D, Key::N]
                    .into_iter()
                    .find(|&key| (alt || plain) && i.key_pressed(key))
                    .map(|key| (key, alt))
            });
            if let Some((key, alt)) = pressed
                && let Some(action) = self.state.handle_confirm_key(key, alt, typing)
            {
                self.dispatch(action);
            }
        }
        if self.state.double_escape.armed_at(now) {
            ctx.request_repaint_after(Duration::from_millis(120));
        }
        if self.step_mic_smoother(now) {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
        if self.state.diagnostics.copied_recently(now)
            || self.state.active_log_copy_feedback(now).is_some()
        {
            ctx.request_repaint_after(Duration::from_millis(250));
        }

        let expanded = self.state.expanded;
        let panel_frame = if expanded {
            Frame::new()
                .fill(p.panel)
                .stroke(Stroke::new(1.0, p.border))
                .corner_radius(CornerRadius::same(PANEL_RADIUS))
                .inner_margin(Margin::symmetric(14, 13))
                .outer_margin(Margin::same(glass::GUTTER))
                .shadow(glass::shadow())
        } else {
            self.paint_compact(ui);
            Frame::new()
                .inner_margin(Margin::symmetric(11, 9))
                .outer_margin(Margin::same(glass::GUTTER))
        };
        let chrome_height = panel_frame.total_margin().sum().y;

        let content_height = egui::CentralPanel::default()
            .frame(panel_frame)
            .show(ui, |ui| {
                // The panel's own min_rect already spans the window, so measure a
                // nested scope or the bar could never shrink.
                ui.scope(|ui| {
                    ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
                    if expanded {
                        self.expanded_ui(ui, &ctx, now);
                    } else {
                        self.collapsed_ui(ui, &ctx, now);
                    }
                })
                .response
                .rect
                .height()
            })
            .inner;

        let width = self.target_bar_width();
        self.fit_size(&ctx, width, content_height + chrome_height);
        self.sync_tray();
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        #[cfg(windows)]
        self.windows_drag.detach();
        if self.state.settings.dirty_since.is_some() {
            let _ = self.state.settings.save_now();
        }
        self.position_tracker.flush_now();
        self.tray.shutdown();
        self.dispatch(BarAction::Shutdown);
    }
}

fn load_wordmark(theme: BarTheme) -> Result<egui::ColorImage> {
    load_png(match theme {
        BarTheme::Light => brand::WORDMARK,
        BarTheme::Dark => brand::WORDMARK_DARK,
    })
}

fn load_png(png: &[u8]) -> Result<egui::ColorImage> {
    let image = image::load_from_memory(png)?.into_rgba8();
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [image.width() as usize, image.height() as usize],
        &image,
    ))
}

pub fn run(opts: Options, runtime: Handle) -> Result<()> {
    crate::output::enable_bar_mode();
    update::cleanup_staged_updates();
    #[cfg(target_os = "linux")]
    let opts = {
        let mut opts = opts;
        if detected_compositor(opts.mode) == Compositor::X11 {
            opts.replies = Some(
                tokio::sync::watch::channel(crate::x11_overlay::replies::Preferences::load()).0,
            );
        }
        opts
    };
    let mut instance_guard = if opts.allow_multiple {
        None
    } else {
        match single_instance::acquire_bar(&opts, &runtime)? {
            AcquireOutcome::Primary(guard) => Some(guard),
            AcquireOutcome::ActivatedExisting => {
                eprintln!("freefall: control bar is already running; focusing existing window");
                return Ok(());
            }
        }
    };

    let icon = eframe::icon_data::from_png_bytes(brand::ICON)?;
    let wordmark_light = load_wordmark(BarTheme::Light)?;
    let wordmark_dark = load_wordmark(BarTheme::Dark)?;
    let mark = load_png(brand::ICON)?;
    let trace = Trace::open(opts.trace.as_deref())?;
    let (action_tx, action_rx) = mpsc::unbounded_channel();
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let repaint: Arc<Mutex<Option<egui::Context>>> = Arc::new(Mutex::new(None));

    if let Some(guard) = instance_guard.as_mut() {
        let activate_tx = event_tx.clone();
        let activate_repaint = repaint.clone();
        if let Err(err) = guard.start_listener(
            &runtime,
            Arc::new(move || {
                emit(&activate_tx, &activate_repaint, BarEvent::Activate);
            }),
        ) {
            eprintln!("freefall: warning: single-instance listener unavailable: {err:#}");
        }
    }

    let initial_tray = TrayState {
        bar_visible: true,
        connection: ConnectionState::Disconnected,
        wake_word: opts.wake_word_enabled(),
        wake_ready: false,
        wake_available: opts.transport() == Transport::Rust,
        update_available: false,
    };
    let tray_tx = event_tx.clone();
    let tray_repaint = repaint.clone();
    let tray = TrayHandle::start(
        &runtime,
        initial_tray,
        Arc::new(move |cmd| {
            emit(&tray_tx, &tray_repaint, BarEvent::Tray(cmd));
        }),
    );

    let relaunch_after_exit: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
    let driver = spawn_driver(
        &runtime,
        opts.clone(),
        trace,
        action_rx,
        event_tx,
        repaint.clone(),
        relaunch_after_exit.clone(),
    );

    let initial_size = [BAR_WIDTH_COMPACT, BAR_HEIGHT_INITIAL];
    let state_path = bar_state_path();
    let restored_position = if is_wayland_window_session() {
        None
    } else {
        state_path
            .as_deref()
            .and_then(BarWindowState::load_from_path)
            .and_then(|s| s.position)
            .and_then(|pos| {
                let monitors = visible_monitor_rects();
                clamp_bar_position(pos, Vec2::from(initial_size), &monitors)
            })
    };
    let initial_position = restored_position.map(|p| BarPosition { x: p.x, y: p.y });
    let mut viewport = ViewportBuilder::default()
        .with_title("freefall")
        .with_app_id("freefall-bar")
        .with_icon(icon)
        .with_inner_size(initial_size)
        .with_min_inner_size(initial_size)
        .with_max_inner_size(initial_size)
        .with_decorations(false)
        .with_transparent(true)
        .with_resizable(false)
        .with_window_level(initial_window_level(is_x11_window_session()));
    if let Some(pos) = restored_position {
        viewport = viewport.with_position(pos);
    }
    let native_options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    let palette = Palette::for_theme(opts.bar_theme());
    let shutdown_tx = action_tx.clone();
    let ui_result = eframe::run_native(
        "freefall",
        native_options,
        Box::new(move |cc| {
            #[cfg(windows)]
            if let Some(window) = cc.winit_window() {
                use winit::platform::windows::{CornerPreference, WindowExtWindows as _};
                // egui-winit 0.38 enables undecorated_shadow for undecorated
                // non-fullscreen viewports even when transparent, which triggers
                // winit's 1px WM_NCCALCSIZE shift and rectangular DWM drop shadow.
                // Clear that along with Windows 11 DWM corner rounding and border
                // chrome while the window is still hidden.
                window.set_undecorated_shadow(false);
                window.set_corner_preference(CornerPreference::DoNotRound);
                window.set_border_color(None);
            }
            configure_visuals(&cc.egui_ctx, &palette);
            crate::fonts::install(&cc.egui_ctx);
            let wordmark_light = cc.egui_ctx.load_texture(
                "freefall-wordmark-light",
                wordmark_light,
                egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
            );
            let wordmark_dark = cc.egui_ctx.load_texture(
                "freefall-wordmark-dark",
                wordmark_dark,
                egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
            );
            let mark = cc.egui_ctx.load_texture(
                "freefall-mark",
                mark,
                egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear)),
            );
            Ok(Box::new(BarApp::new(
                opts,
                wordmark_light,
                wordmark_dark,
                mark,
                action_tx,
                event_rx,
                repaint,
                state_path,
                initial_position,
                tray,
            )))
        }),
    );

    let _ = shutdown_tx.send(BarAction::Shutdown);
    runtime.block_on(async {
        let _ = tokio::time::timeout(Duration::from_secs(5), driver).await;
    });
    drop(instance_guard);

    if let Some(relaunch_path) = relaunch_after_exit.lock().unwrap().take() {
        let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
        if let Err(err) = std::process::Command::new(&relaunch_path)
            .args(&args)
            .spawn()
        {
            eprintln!(
                "freefall: warning: failed to relaunch updated AppImage {}: {err:#}",
                relaunch_path.display()
            );
        }
    }

    ui_result.map_err(|e| anyhow::anyhow!("Native control bar failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn wordmark_background_blends_into_both_panels() -> Result<()> {
        for theme in [BarTheme::Light, BarTheme::Dark] {
            let logo = load_wordmark(theme)?;
            assert_eq!(logo[(0, 0)], Color32::TRANSPARENT);
            assert!(logo.pixels().iter().any(|p| p.a() == 255));
            assert!(
                logo.pixels()
                    .iter()
                    .all(|p| p.a() != 0 || *p == Color32::TRANSPARENT)
            );
        }
        Ok(())
    }

    #[test]
    fn bar_drag_only_starts_for_primary_button_and_respects_native_outcomes() {
        let run_drag_attempt = |button: Option<egui::PointerButton>, outcome: NativeDragOutcome| {
            let ctx = egui::Context::default();
            let handle_rect = egui::Rect::from_min_size(Pos2::new(0.0, 0.0), Vec2::new(64.0, 32.0));
            let center = handle_rect.center();

            // First pass lays out the drag handle.
            let mut first = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(handle_rect),
                    events: vec![egui::Event::PointerMoved(center)],
                    ..Default::default()
                },
                |ui| {
                    let _ = ui.interact(
                        handle_rect,
                        ui.scope_id().with("drag_target"),
                        Sense::drag(),
                    );
                },
            );
            first.textures_delta.clear();

            // Second pass presses the requested mouse button (if any) on the handle.
            let mut events = vec![egui::Event::PointerMoved(center)];
            if let Some(button) = button {
                events.push(egui::Event::PointerButton {
                    pos: center,
                    button,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                });
            }
            let mut native_calls = 0usize;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(handle_rect),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let resp = ui.interact(
                        handle_rect,
                        ui.scope_id().with("drag_target"),
                        Sense::drag(),
                    );
                    dispatch_bar_drag(&resp, || {
                        native_calls += 1;
                        outcome
                    });
                },
            );
            output.textures_delta.clear();
            let sent_start_drag = output
                .viewport_output
                .get(&egui::ViewportId::ROOT)
                .is_some_and(|vp| vp.commands.contains(&ViewportCommand::StartDrag));
            (native_calls, sent_start_drag)
        };

        // Primary drag with Fallback emits ViewportCommand::StartDrag.
        assert_eq!(
            run_drag_attempt(
                Some(egui::PointerButton::Primary),
                NativeDragOutcome::Fallback
            ),
            (1, true)
        );
        // Primary drag handled natively suppresses ViewportCommand::StartDrag.
        assert_eq!(
            run_drag_attempt(
                Some(egui::PointerButton::Primary),
                NativeDragOutcome::Started
            ),
            (1, false)
        );
        // Primary drag while already active suppresses duplicate fallback StartDrag.
        assert_eq!(
            run_drag_attempt(
                Some(egui::PointerButton::Primary),
                NativeDragOutcome::AlreadyActive
            ),
            (1, false)
        );
        // Secondary, middle, and hover-only interactions never start a window drag.
        for button in [
            Some(egui::PointerButton::Secondary),
            Some(egui::PointerButton::Middle),
            None,
        ] {
            assert_eq!(
                run_drag_attempt(button, NativeDragOutcome::Fallback),
                (0, false)
            );
        }
    }

    #[test]
    fn double_escape_triggers_within_window_and_resets() {
        let mut detector = DoubleEscape::with_window(Duration::from_millis(800));
        let t0 = Instant::now();

        assert!(!detector.record(t0));
        assert!(detector.armed_at(t0 + Duration::from_millis(200)));
        assert!(!detector.armed_at(t0 + Duration::from_millis(900)));

        // Press after window expires re-arms instead of firing.
        assert!(!detector.record(t0 + Duration::from_millis(850)));
        // Second press within window fires and resets.
        assert!(detector.record(t0 + Duration::from_millis(1200)));
        assert!(!detector.armed_at(t0 + Duration::from_millis(1201)));
        // Immediate third press does not re-trigger without another pair.
        assert!(!detector.record(t0 + Duration::from_millis(1300)));
    }

    #[test]
    fn chromium_bar_is_text_only_with_no_implicit_deadline() {
        let mut opts = Options::parse_from(["freefall", "--bar", "--transport", "chrome"]);
        opts.loaded_config.mic = Some(true);
        opts.loaded_config.system_audio = Some(true);
        opts.validate().unwrap();
        let mut state = BarState::new(opts);
        assert!(state.toggle_mic().is_none());
        assert_eq!(state.toggle_wake_word(true), BarAction::SetWakeWord(false));
        assert!(!state.wake_word);
        assert!(!state.tray_state().wake_available);
        let session = state.session_options(Some("hello".into()));
        assert_eq!(session.transport(), Transport::Chrome);
        assert!(session.bar && !session.ui);
        assert_eq!(session.limit(), None);
        assert!(!session.mic() && !session.system_audio() && !session.wake_word_enabled());
        assert!(!session.browser_mic());
    }

    #[test]
    fn save_bar_defaults_preserves_mic_and_wake_under_chromium_transport() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_dir = dir.path().join("freefall");
        std::fs::create_dir_all(&config_dir)?;
        std::fs::write(
            config_dir.join("config.toml"),
            "mic = true\nwake_word = true\noverlay = true\nmonitors = \"focused\"\n",
        )?;

        let mut opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--transport",
            "chrome",
        ]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);
        assert!(!state.mic && !state.wake_word);
        assert!(state.settings.mic && state.settings.wake_enabled);

        state.overlay = false;
        state.monitors = Monitors::All;
        let saved = state
            .save_bar_defaults()
            .expect("save bar defaults under chrome transport");
        assert_eq!(saved.mic, Some(true));
        assert!(saved.resolved_wake_config().enabled);
        assert_eq!(saved.overlay, Some(false));
        assert_eq!(saved.monitors, Some(Monitors::All));

        // Reloading under the default native Rust transport must keep mic & wake_word enabled.
        let mut native_opts = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        native_opts.load_session_config_in(Some(dir.path()))?;
        assert!(native_opts.mic());
        assert!(native_opts.wake_word_enabled());
        assert!(!native_opts.overlay());
        assert_eq!(native_opts.monitors(), Monitors::All);
        Ok(())
    }

    #[test]
    fn bar_classifies_browser_fatal_and_js_errors_as_persistent_errors() {
        for line in [
            "[FATAL] H.264 unavailable",
            "[JS ERR] ReferenceError: boom",
            "[JS REJECT] AbortError",
        ] {
            let mut state = BarState::new(Options::parse_from([
                "freefall",
                "--bar",
                "--transport",
                "chrome",
            ]));
            state.apply_event(SessionEvent::State(ConnectionState::Connecting));
            state.apply_event(SessionEvent::Log(line.to_owned()));
            assert_eq!(state.logs.back().unwrap().kind, LogKind::Error, "{line}");
            assert!(matches!(state.status_tone, Tone::Error), "{line}");
            assert_eq!(state.status_line, line);

            // Disconnecting afterwards must not overwrite the fatal/JS error status line.
            state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
            assert_eq!(state.status_line, line);
            assert!(matches!(state.status_tone, Tone::Error));
        }
    }

    #[test]
    fn bar_state_defaults_and_session_options_respect_toggles() {
        let opts = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        let mut state = BarState::new(opts);

        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert_eq!(state.mic, crate::options::default_mic_available());
        assert!(state.overlay);
        assert!(state.hyprland_bindings);

        state.mic = true;
        state.overlay = false;
        state.hyprland_bindings = false;
        let session_opts = state.session_options(Some("Open calculator".into()));
        assert!(session_opts.mic());
        assert!(session_opts.no_overlay());
        assert!(!session_opts.share_hyprland_bindings());
        assert_eq!(session_opts.prompt(), "Open calculator");
    }

    #[test]
    fn mic_toggle_mutes_live_sessions_and_otherwise_sets_the_next_connect() {
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--bar", "--mic"]);
        let mut state = BarState::new(opts);
        assert!(state.mic_on());
        assert_eq!(state.toggle_mic(), None);
        assert!(!state.mic_on());
        assert_eq!(state.toggle_mic(), None);

        state.connect_action();
        assert!(!state.mic_on());
        state.apply_bar_event(BarEvent::LiveMic(Some(true)));
        assert!(state.mic_on());
        assert_eq!(state.toggle_mic(), Some(BarAction::SetMic(false)));
        assert!(!state.mic_on());
        assert_eq!(state.toggle_mic(), Some(BarAction::SetMic(true)));

        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.live_mic, None);
        assert!(state.mic_on());

        state.mic = false;
        state.connect_action();
        state.apply_bar_event(BarEvent::LiveMic(None));
        assert_eq!(state.toggle_mic(), None);
        assert!(state.mic);
        assert!(!state.mic_on());
    }

    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn bar_can_share_system_audio_independently_of_the_microphone() {
        for mode in ["linux", "windows"] {
            let opts = Options::parse_from(["freefall", "--mode", mode, "--bar"]);
            let bar = BarState::new(opts);
            assert!(!bar.session_options(None).system_audio());
            let opts = Options::parse_from([
                "freefall",
                "--mode",
                mode,
                "--bar",
                "--system-audio",
                "--no-mic",
            ]);
            let mut bar = BarState::new(opts);
            assert!(bar.session_options(None).system_audio());
            assert!(!bar.session_options(None).mic());
            bar.system_audio = false;
            bar.mic = true;
            assert!(!bar.session_options(None).system_audio());
            bar.system_audio = true;
            assert!(matches!(
                bar.connect_action(),
                Some(BarAction::Connect {
                    mic: true,
                    system_audio: true,
                    ..
                })
            ));
            let mut auto = BarState::new(Options::parse_from([
                "freefall",
                "--mode",
                mode,
                "--bar",
                "--auto-connect",
                "--system-audio",
                "--no-mic",
            ]));
            assert!(matches!(
                auto.initial_action(),
                Some(BarAction::Connect {
                    mic: false,
                    system_audio: true,
                    ..
                })
            ));
        }
    }

    #[test]
    fn bar_system_audio_chip_visibility_and_width_follow_host_desktop_mode() {
        assert_eq!(
            system_audio_supported(Mode::Linux),
            cfg!(target_os = "linux")
        );
        assert_eq!(system_audio_supported(Mode::Windows), cfg!(windows));
        assert!(!system_audio_supported(Mode::Sandbox));
        assert!(!system_audio_supported(Mode::Android));
        assert_eq!(
            expanded_bar_width(Mode::Windows),
            if cfg!(windows) { 752.0 } else { 624.0 }
        );
        assert_eq!(
            expanded_bar_width(Mode::Linux),
            if cfg!(target_os = "linux") {
                752.0
            } else {
                624.0
            }
        );
        assert_eq!(expanded_bar_width(Mode::Sandbox), 624.0);
    }

    #[test]
    fn submit_prompt_connects_when_disconnected_and_sends_when_connected() {
        let opts = Options::parse_from(["freefall", "--bar", "--no-mic"]);
        let mut state = BarState::new(opts);

        // Blank prompt does nothing.
        state.prompt_draft = "   ".into();
        assert_eq!(state.submit_prompt(), None);

        // Submitting while disconnected initiates a new session with that prompt.
        state.prompt_draft = "Point at the green button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::Connect {
                prompt: Some("Point at the green button".into()),
                mic: false,
                system_audio: false,
                overlay: true,
                hyprland_bindings: true,
                monitors: Monitors::Focused,
                session_context: None,
            })
        );
        assert!(state.prompt_draft.is_empty());
        assert_eq!(state.connection, ConnectionState::Connecting);

        // Submitting once connected sends mid-session text.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.prompt_draft = "Now circle the blue button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::SendText("Now circle the blue button".into()))
        );
        assert!(state.prompt_draft.is_empty());
    }

    #[test]
    fn session_button_cancels_startup_stops_and_reconnects() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        assert!(matches!(
            state.session_action(),
            Some(BarAction::Connect { prompt: None, .. })
        ));
        assert_eq!(state.connection, ConnectionState::Connecting);
        state.prompt_draft = "Show me the menu".into();
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(matches!(
            state.session_action(),
            Some(BarAction::Connect { prompt: Some(text), .. }) if text == "Show me the menu"
        ));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Status);
    }

    #[test]
    fn preview_can_be_stopped_or_replaced_by_a_prompt() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);

        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        state.prompt_draft = "Circle the button".into();
        assert!(matches!(
            state.submit_prompt(),
            Some(BarAction::Connect { prompt: Some(text), .. }) if text == "Circle the button"
        ));
    }

    #[test]
    fn double_escape_triggers_emergency_stop_action() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);
        state.apply_event(SessionEvent::State(ConnectionState::Connected));

        let t0 = Instant::now();
        assert_eq!(state.handle_escape(t0), None);
        assert_eq!(state.connection, ConnectionState::Connected);

        let action = state.handle_escape(t0 + Duration::from_millis(300));
        assert_eq!(action, Some(BarAction::EmergencyStop));
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert!(state.status_line.contains("Emergency stop"));
    }

    #[test]
    fn bar_state_applies_session_events_and_keeps_full_log() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let mut state = BarState::new(opts);

        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.connection, ConnectionState::Connected);

        state.apply_event(SessionEvent::Reply("Click the settings gear.".into()));
        assert_eq!(state.status_line, "Click the settings gear.");
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Reply);

        state.apply_event(SessionEvent::Status {
            text: "Safety check…".into(),
            tone: Tone::Warning,
        });
        assert_eq!(state.logs.back().unwrap().kind, LogKind::Warning);

        state.apply_event(SessionEvent::Cleared);
        assert_eq!(state.status_line, "Overlay cleared");

        for i in 0..120 {
            state.push_log(LogKind::Status, format!("entry-{i}"));
        }
        state.push_log(LogKind::Status, "entry-119");

        assert_eq!(state.logs.len(), 124);
        assert_eq!(state.logs.front().unwrap().text, "Click the settings gear.");
        assert_eq!(state.logs[122].text, "entry-119");
        assert_eq!(state.logs[123].text, "entry-119");
    }

    #[test]
    fn bar_wake_word_toggle_updates_state_and_recovers_on_error() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        assert!(!state.wake_word);
        assert!(!state.wake_ready);

        assert_eq!(state.toggle_wake_word(true), BarAction::SetWakeWord(true));
        assert!(state.wake_word);
        assert!(!state.wake_ready);
        assert!(state.status_line.contains("Starting wake-word"));

        state.apply_bar_event(BarEvent::WakeStatus {
            listening: true,
            text: "Listening locally for “hey freefall”".into(),
        });
        assert!(state.wake_ready);
        assert_eq!(state.status_line, "Listening locally for “hey freefall”");

        // Connecting and disconnecting restores standby status while wake_word stays enabled.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.status_line, "Connected to Skydive");
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.status_line, "Listening locally for “hey freefall”");

        // Listener failure resets the toggle off cleanly and surfaces the error.
        state.apply_bar_event(BarEvent::WakeError("missing pacat".into()));
        assert!(!state.wake_word);
        assert!(!state.wake_ready);
        assert!(matches!(state.status_tone, Tone::Error));
        assert!(state.status_line.contains("missing pacat"));

        assert_eq!(state.toggle_wake_word(false), BarAction::SetWakeWord(false));
        assert!(!state.wake_word);
    }

    #[test]
    fn bar_initializes_wake_word_from_cli_or_session_config() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        std::fs::write(&path, r#"{"wake_word": true}"#)?;
        let mut opts = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        opts.load_session_config()?;
        let state = BarState::new(opts);
        assert!(state.wake_word);
        assert!(state.status_line.contains("Starting wake-word"));
        Ok(())
    }

    #[test]
    fn bar_auto_connect_dispatches_initial_connect_action() {
        let mut without = BarState::new(Options::parse_from([
            "freefall", "--bar", "--mode", "linux",
        ]));
        assert_eq!(without.initial_action(), None);
        assert_eq!(without.connection, ConnectionState::Disconnected);

        let mut with_auto = BarState::new(Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--mic",
            "--auto-connect",
        ]));
        assert_eq!(
            with_auto.initial_action(),
            Some(BarAction::Connect {
                prompt: None,
                mic: true,
                system_audio: false,
                overlay: true,
                hyprland_bindings: true,
                monitors: Monitors::Focused,
                session_context: None,
            })
        );
        assert_eq!(with_auto.connection, ConnectionState::Connecting);
        assert_eq!(with_auto.initial_action(), None);
    }

    #[test]
    fn settings_editor_auto_saves_to_toml_and_updates_bar_state() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("freefall").join("config.toml");

        let mut opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        opts.apply_config(&ConfigFile {
            mic: Some(false),
            ..Default::default()
        });
        let mut state = BarState::new(opts);
        assert_eq!(state.settings.path.as_deref(), Some(config_path.as_path()));
        assert_eq!(state.settings.status, SaveStatus::Clean);
        assert!(!state.mic);

        // Edit settings across tabs and save.
        state.settings.bar_theme = BarTheme::Dark;
        state.settings.reasoning_effort = "medium".into();
        state.settings.fps = 15.0;
        state.settings.timeout_text = "120".into();
        state.settings.auto_connect = true;
        state.settings.overlay = false;
        state.settings.hyprland_bindings = false;
        state.settings.portal_input = PortalInputMode::Dbus;
        state.settings.context = "Prefer keyboard shortcuts.".into();
        state.settings.mic = true;
        state.settings.play_audio = true;
        state.settings.wake_enabled = true;
        state.settings.wake_threshold = 0.35;
        state.settings.wake_start_text = "hey freefall\nok freefall".into();
        state.settings.wake_stop_text = "stop now".into();
        state.settings.wake_chimes = false;
        state.settings.action_name = "os".into();
        state.settings.action_description = "Print OS".into();
        state.settings.action_argv = "uname -sm".into();
        state.settings.commit_action_draft()?;

        let saved = state
            .settings
            .save_now()
            .expect("valid settings should save");
        assert_eq!(state.settings.status, SaveStatus::Saved);
        assert!(config_path.is_file());

        // Apply live to bar state and verify both live state and persisted TOML.
        let action = state.apply_saved_config(&saved);
        assert!(matches!(action, BarAction::ApplyConfig(_)));
        assert_eq!(state.base_opts.bar_theme(), BarTheme::Dark);
        assert_eq!(state.base_opts.reasoning_effort(), "medium");
        assert!((state.base_opts.fps() - 15.0).abs() < 1e-6);
        assert!(state.mic);
        assert!(!state.overlay);
        assert!(!state.hyprland_bindings);
        assert_eq!(state.base_opts.portal_input(), PortalInputMode::Dbus);
        assert!(state.wake_word);

        let mut reloaded_opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        reloaded_opts.load_session_config()?;
        assert_eq!(reloaded_opts.bar_theme(), BarTheme::Dark);
        assert_eq!(reloaded_opts.portal_input(), PortalInputMode::Dbus);
        assert_eq!(reloaded_opts.reasoning_effort(), "medium");
        assert!((reloaded_opts.fps() - 15.0).abs() < 1e-6);
        assert_eq!(reloaded_opts.timeout_secs(), Some(120.0));
        assert_eq!(reloaded_opts.context(), Some("Prefer keyboard shortcuts."));
        assert!(reloaded_opts.mic());
        assert!(reloaded_opts.wake_word_enabled());
        assert_eq!(
            reloaded_opts.wake_config().start_phrases,
            vec!["hey freefall", "ok freefall"]
        );
        assert_eq!(reloaded_opts.actions.len(), 1);

        // Invalid draft does not overwrite the valid config file on disk.
        let before = std::fs::read_to_string(&config_path)?;
        state.settings.timeout_text = "not-a-number".into();
        assert!(state.settings.save_now().is_none());
        assert!(matches!(state.settings.status, SaveStatus::Error(_)));
        assert_eq!(std::fs::read_to_string(&config_path)?, before);

        // Reloading restores disk contents and clears the error.
        let reloaded = state
            .settings
            .reload(Some(&config_path))
            .expect("reload should succeed");
        assert_eq!(state.settings.status, SaveStatus::Clean);
        assert_eq!(state.settings.timeout_text, "120");
        assert_eq!(reloaded.bar_theme, Some(BarTheme::Dark));
        Ok(())
    }

    #[test]
    fn settings_editor_debounce_and_action_edit_remove() -> Result<()> {
        let mut opts = Options::parse_from(["freefall", "--bar"]);
        opts.session_config = Some(tempfile::tempdir()?.path().join("config.toml"));
        let mut editor = SettingsEditor::from_options(&opts);

        let t0 = Instant::now();
        editor.mark_dirty(t0);
        assert_eq!(editor.status, SaveStatus::Pending);
        assert!(!editor.should_flush(t0 + Duration::from_millis(100)));
        assert!(editor.should_flush(t0 + SETTINGS_DEBOUNCE));

        editor.action_name = "greet".into();
        editor.action_description = "Say hi".into();
        editor.action_argv = "echo \"hello world\"".into();
        editor.commit_action_draft()?;
        assert_eq!(editor.actions.len(), 1);

        editor.begin_edit_action("greet");
        assert_eq!(editor.editing_action.as_deref(), Some("greet"));
        assert_eq!(editor.action_argv, "echo \"hello world\"");
        editor.action_name = "wave".into();
        editor.commit_action_draft()?;
        assert_eq!(editor.actions.len(), 1);
        assert!(editor.actions.entries().contains_key("wave"));
        assert!(!editor.actions.entries().contains_key("greet"));

        assert!(editor.remove_action("wave"));
        assert!(editor.actions.is_empty());
        Ok(())
    }

    #[test]
    fn typewriter_setting_persists_reloads_and_updates_session_options() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("freefall").join("config.toml");

        let opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let mut state = BarState::with_compositor(opts, Compositor::Hyprland);
        assert!(!state.base_opts.typewriter_enabled());
        assert_eq!(state.settings.typewriter, None);
        assert!(!state.session_options(None).typewriter_enabled());
        #[cfg(target_os = "linux")]
        assert!(state.typewriter_supported());

        // Toggle on, save, and apply live.
        state.settings.typewriter = Some(true);
        let saved = state
            .settings
            .save_now()
            .expect("typewriter setting should save");
        assert_eq!(saved.typewriter, Some(true));
        let action = state.apply_saved_config(&saved);
        assert!(matches!(action, BarAction::ApplyConfig(_)));
        assert!(state.base_opts.typewriter_enabled());
        assert!(state.session_options(None).typewriter_enabled());

        // Restart into a fresh Options + BarState and verify persistence.
        let mut restarted_opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        restarted_opts.load_session_config()?;
        let mut restarted = BarState::with_compositor(restarted_opts, Compositor::Hyprland);
        assert!(restarted.base_opts.typewriter_enabled());
        assert_eq!(restarted.settings.typewriter, Some(true));
        assert!(restarted.session_options(None).typewriter_enabled());

        // External edit on disk is picked up cleanly by Reload.
        let updated = std::fs::read_to_string(&config_path)?
            .replace("typewriter = true", "typewriter = false");
        std::fs::write(&config_path, updated)?;
        let reloaded = restarted
            .settings
            .reload(Some(&config_path))
            .expect("reload should succeed");
        assert_eq!(reloaded.typewriter, Some(false));
        assert_eq!(restarted.settings.typewriter, Some(false));
        let _ = restarted.apply_saved_config(&reloaded);
        assert!(!restarted.base_opts.typewriter_enabled());
        assert!(!restarted.session_options(None).typewriter_enabled());
        Ok(())
    }

    #[test]
    fn typewriter_overrides_do_not_change_the_saved_preference() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        for (cli, saved, expected) in [
            ("--typewriter", false, true),
            ("--no-typewriter", true, false),
        ] {
            std::fs::write(
                &path,
                format!("typewriter = {saved}\nportal_input = \"dbus\"\n"),
            )?;
            let mut opts = Options::parse_from([
                "freefall",
                "--bar",
                "--mode",
                "linux",
                "--config",
                path.to_str().unwrap(),
                cli,
            ]);
            opts.load_session_config()?;
            let mut state = BarState::with_compositor(opts, Compositor::GnomeWayland);
            assert!(!state.typewriter_supported());
            assert_eq!(state.settings.typewriter, Some(saved));
            state.settings.fps = 12.0;
            let config = state.settings.save_now().expect("save settings");
            let _ = state.apply_saved_config(&config);
            assert_eq!(state.session_options(None).typewriter_enabled(), expected);
            assert_eq!(ConfigFile::load_from_path(&path)?.typewriter, Some(saved));
            assert_eq!(state.settings.portal_input, PortalInputMode::Dbus);
        }
        Ok(())
    }

    #[test]
    fn planner_timing_updates_leave_the_last_answer_visible() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar", "--planner"]));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_event(SessionEvent::Planner(PlannerStatus {
            model: "test".into(),
            activity: None,
            text: "Finished — Blue selected".into(),
            paused: false,
            awaiting_reply: false,
            interval_seconds: 15,
            review_on_report: true,
        }));
        state.apply_event(SessionEvent::PlannerReview(ReviewChange::IntervalSeconds(
            60,
        )));
        state.apply_event(SessionEvent::PlannerReview(ReviewChange::ReviewOnReport(
            false,
        )));
        let status = state.planner_status.unwrap();
        assert_eq!(status.text, "Finished — Blue selected");
        assert_eq!(status.interval_seconds, 60);
        assert!(!status.review_on_report);
    }

    #[test]
    fn enabling_planner_resets_audio_for_the_next_connection_only() {
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        let mut cfg = ConfigFile {
            mic: Some(true),
            system_audio: Some(true),
            ..Default::default()
        };
        opts.apply_config(&cfg);
        let mut state = BarState::new(opts);
        state.toggle_wake_word(true);
        state.connect_action();
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.live_mic = Some(true);
        cfg.planner = Some(PlannerConfig {
            enabled: true,
            ..Default::default()
        });
        state.apply_saved_config(&cfg);
        assert_eq!(state.live_planner, Some(false));
        assert!(state.mic_on());
        assert!(!state.wake_word);
        assert_eq!(state.toggle_mic(), Some(BarAction::SetMic(false)));
        assert_eq!(state.toggle_mic(), Some(BarAction::SetMic(true)));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert!(!state.mic_on() && !state.system_audio);
        assert!(matches!(
            state.connect_action(),
            Some(BarAction::Connect {
                mic: false,
                system_audio: false,
                ..
            })
        ));
        assert_eq!(state.live_planner, Some(true));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        state.toggle_mic();
        assert!(state.session_options(None).mic());
    }

    #[test]
    fn planner_edits_save_independently_of_one_time_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from([
            "freefall",
            "--bar",
            "--no-planner",
            "--planner-model",
            "one-time",
            "--planner-interval",
            "30",
            "--planner-instructions",
            "one-time notes",
            "--planner-service-tier",
            "fast",
        ]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);
        assert!(state.settings.to_config_file()?.planner.is_none());
        state.settings.planner.enabled = true;
        state.settings.planner.interval_seconds = 8;
        state.settings.planner.review_on_report = false;
        state.settings.planner.instructions = "Watch the clock".into();
        let saved = state.settings.save_now().expect("valid planner settings");
        state.apply_saved_config(&saved);
        let session = state.session_options(Some("Start".into())).planner_config();
        assert!(!session.enabled);
        assert_eq!(session.model, "one-time");
        assert_eq!(session.interval_seconds, 30);
        assert_eq!(session.instructions, "one-time notes");
        assert_eq!(session.service_tier, "fast");
        assert!(saved.planner.as_ref().unwrap().service_tier.is_empty());

        let mut next = Options::parse_from(["freefall", "--bar"]);
        next.load_session_config_in(Some(dir.path()))?;
        assert_eq!(next.planner_config(), state.settings.planner);
        Ok(())
    }

    #[test]
    fn settings_autosave_does_not_persist_cli_overrides_and_preserves_live_precedence() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--bar",
            "--context",
            "ONESHOT DO NOT SAVE",
            "--no-mic",
            "--no-overlay",
            "--portal-input",
            "eis",
        ]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);

        // Settings editor starts from persistent defaults, never one-shot CLI flags.
        assert_eq!(state.settings.bar_theme, BarTheme::Light);
        assert_eq!(state.settings.context, "");
        assert!(state.settings.mic);
        assert!(state.settings.overlay);
        assert_eq!(state.settings.portal_input, PortalInputMode::Auto);

        // Live bar state still honors all CLI flags.
        assert!(!state.mic);
        assert!(!state.overlay);
        assert_eq!(state.base_opts.context(), Some("ONESHOT DO NOT SAVE"));
        assert_eq!(state.base_opts.portal_input(), PortalInputMode::Eis);

        // Toggle Dark and autosave to isolated XDG config.toml.
        state.settings.bar_theme = BarTheme::Dark;
        let saved = state.settings.save_now().expect("dark theme should save");
        let config_path = dir.path().join("freefall").join("config.toml");
        assert_eq!(state.settings.path.as_deref(), Some(config_path.as_path()));

        let raw = std::fs::read_to_string(&config_path)?;
        assert!(raw.contains("bar_theme = \"dark\""));
        assert!(!raw.contains("ONESHOT"));
        assert!(!raw.contains("context"));
        assert!(!raw.contains("mic"));
        assert!(!raw.contains("overlay"));
        assert!(!raw.contains("portal_input"));
        assert!(!raw.contains("wake_word"));
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?,
            ConfigFile {
                bar_theme: Some(BarTheme::Dark),
                ..Default::default()
            }
        );

        // Apply saved config: non-overridden Dark theme applies live, while CLI flags stay active.
        state.apply_saved_config(&saved);
        assert_eq!(state.base_opts.bar_theme(), BarTheme::Dark);
        assert!(!state.base_opts.mic());
        assert!(!state.mic);
        assert!(!state.base_opts.overlay());
        assert!(!state.overlay);
        assert_eq!(state.base_opts.portal_input(), PortalInputMode::Eis);
        assert_eq!(state.base_opts.context(), Some("ONESHOT DO NOT SAVE"));

        let session_opts = state.session_options(None);
        assert!(!session_opts.mic());
        assert!(!session_opts.overlay());
        assert_eq!(session_opts.portal_input(), PortalInputMode::Eis);
        assert_eq!(session_opts.context(), Some("ONESHOT DO NOT SAVE"));
        let offer = crate::sandbox::SCREEN.session(&session_opts);
        assert!(
            offer["context"]
                .as_str()
                .unwrap()
                .contains("ONESHOT DO NOT SAVE")
        );

        // Next session without CLI flags gets only the saved theme, not any CLI override.
        let mut next = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        next.load_session_config_in(Some(dir.path()))?;
        assert_eq!(next.bar_theme(), BarTheme::Dark);
        assert_eq!(next.context(), None);
        assert_eq!(next.mic(), crate::options::default_mic_available());
        assert!(next.overlay());
        assert_eq!(next.portal_input(), PortalInputMode::Auto);
        Ok(())
    }

    #[tokio::test]
    async fn no_wake_word_cannot_start_after_unrelated_autosave_or_reload() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("freefall");
        std::fs::create_dir_all(&freefall_dir)?;
        let config_path = freefall_dir.join("config.toml");
        std::fs::write(&config_path, "wake_word = true\n")?;

        let mut opts =
            Options::parse_from(["freefall", "--mode", "linux", "--bar", "--no-wake-word"]);
        opts.load_session_config_in(Some(dir.path()))?;
        assert!(!opts.wake_word_enabled());

        let mut state = BarState::new(opts);
        assert!(!state.wake_word);
        assert!(state.settings.wake_enabled);

        let (action_tx, action_rx) = mpsc::unbounded_channel();
        let (event_tx, mut event_rx) = mpsc::unbounded_channel();
        let repaint = Arc::new(Mutex::new(None));
        let driver = spawn_driver(
            &Handle::current(),
            state.base_opts.clone(),
            Trace::default(),
            action_rx,
            event_tx,
            repaint,
            Arc::new(Mutex::new(None)),
        );

        // Unrelated autosave (toggling Dark) must preserve wake_word = true on disk
        // without starting the listener under --no-wake-word.
        state.settings.bar_theme = BarTheme::Dark;
        let saved = state.settings.save_now().expect("autosave should succeed");
        let action = state.apply_saved_config(&saved);
        assert_eq!(state.base_opts.bar_theme(), BarTheme::Dark);
        assert!(!state.base_opts.wake_word_enabled());
        assert!(!state.wake_word);
        let raw = std::fs::read_to_string(&config_path)?;
        assert!(raw.contains("bar_theme = \"dark\""));
        assert!(raw.contains("wake_word = true"));
        action_tx.send(action).unwrap();

        // Reloading config from disk also must not bypass --no-wake-word.
        let reloaded = state
            .settings
            .reload_from_path(state.base_opts.resolve_reload_path())
            .expect("reload should succeed");
        let reload_action = state.apply_saved_config(&reloaded);
        assert!(!state.base_opts.wake_word_enabled());
        assert!(!state.wake_word);
        action_tx.send(reload_action).unwrap();

        // Even toggling wake_enabled in Settings while --no-wake-word is active only updates
        // the persistent config and must not start the listener for this run.
        state.settings.wake_enabled = false;
        let disabled = state.settings.save_now().expect("save wake off");
        action_tx.send(state.apply_saved_config(&disabled)).unwrap();
        state.settings.wake_enabled = true;
        let enabled = state.settings.save_now().expect("save wake on");
        action_tx.send(state.apply_saved_config(&enabled)).unwrap();
        assert!(!state.base_opts.wake_word_enabled());
        assert!(!state.wake_word);

        action_tx.send(BarAction::Shutdown).unwrap();
        tokio::time::timeout(Duration::from_secs(2), driver).await??;

        while let Ok(ev) = event_rx.try_recv() {
            assert!(
                !matches!(ev, BarEvent::WakeStatus { .. } | BarEvent::WakeError(_)),
                "unexpected wake event while --no-wake-word is active: {ev:?}"
            );
        }

        // Next session without --no-wake-word inherits the saved wake_word = true setting.
        let mut next = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        next.load_session_config_in(Some(dir.path()))?;
        assert!(next.wake_word_enabled());
        assert_eq!(next.bar_theme(), BarTheme::Dark);
        Ok(())
    }

    #[test]
    fn existing_config_and_legacy_session_json_preserved_independently_of_cli_overrides()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("freefall");
        std::fs::create_dir_all(&freefall_dir)?;
        let json_path = freefall_dir.join("session.json");
        let toml_path = freefall_dir.join("config.toml");
        std::fs::write(
            &json_path,
            r#"{
              "context": "Keep permanent context",
              "hyprland_bindings": false,
              "portal_input": "dbus",
              "fps": 12.25,
              "rtc_http_proxy": "127.0.0.1:8080",
              "ios_wda_url": "http://127.0.0.1:8100",
              "wake_word": {
                "enabled": false,
                "threshold": 0.35
              },
              "actions": {
                "os": {
                  "description": "Show OS",
                  "argv": ["uname", "-sm"]
                }
              }
            }"#,
        )?;

        let args = [
            "freefall",
            "--mode",
            "linux",
            "--bar",
            "--bar-theme",
            "light",
            "--context",
            "PRIVATE CLI CONTEXT",
            "--hyprland-bindings",
            "--portal-input",
            "eis",
            "--fps",
            "5",
            "--timeout",
            "20",
            "--reasoning-effort",
            "high",
            "--mic",
            "--no-overlay",
            "--play-audio",
            "--speak-labels",
            "--auto-connect",
            "--wake-word",
            "--wake-phrase",
            "cli wake",
            "--no-wake-chimes",
            "--rtc-http-proxy",
            "127.0.0.1:9090",
            #[cfg(any(target_os = "linux", windows))]
            "--system-audio",
        ];

        let mut opts = Options::parse_from(args);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);

        // Settings reflects session.json values, not CLI flags.
        assert_eq!(
            state.settings.loaded_from.as_deref(),
            Some(json_path.as_path())
        );
        assert_eq!(state.settings.path.as_deref(), Some(toml_path.as_path()));
        assert_eq!(state.settings.context, "Keep permanent context");
        assert!(!state.settings.hyprland_bindings);
        assert_eq!(state.settings.portal_input, PortalInputMode::Dbus);
        assert!((state.settings.fps - 12.25).abs() < 1e-6);
        assert_eq!(state.settings.timeout_text, "");
        assert!(state.settings.mic);
        assert!(!state.settings.system_audio);
        assert!(state.settings.overlay);
        assert!(!state.settings.wake_enabled);
        assert!(state.settings.wake_chimes);
        assert_eq!(
            state.settings.wake_start_text,
            crate::options::DEFAULT_WAKE_PHRASE
        );
        assert_eq!(state.settings.actions.len(), 1);

        // Edit theme, reasoning effort, and add a custom action -> saves to config.toml.
        state.settings.bar_theme = BarTheme::Dark;
        state.settings.reasoning_effort = "medium".into();
        state.settings.action_name = "date".into();
        state.settings.action_description = "Show date".into();
        state.settings.action_argv = "date -u".into();
        state.settings.commit_action_draft()?;
        let saved = state.settings.save_now().expect("save to config.toml");

        let raw = std::fs::read_to_string(&toml_path)?;
        assert!(!raw.contains("PRIVATE CLI CONTEXT"));
        assert!(!raw.contains("cli wake"));
        assert!(!raw.contains("mic ="));
        assert!(!raw.contains("system_audio ="));
        assert!(!raw.contains("overlay ="));
        assert!(!raw.contains("timeout ="));
        assert!(!raw.contains("auto_connect ="));
        assert!(!raw.contains("play_audio ="));
        assert!(!raw.contains("speak_labels ="));
        assert!(!raw.contains("9090"));

        let on_disk = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(on_disk.rtc_http_proxy.as_deref(), Some("127.0.0.1:8080"));
        assert_eq!(
            on_disk.ios_wda_url.as_deref(),
            Some("http://127.0.0.1:8100")
        );
        assert_eq!(on_disk.bar_theme, Some(BarTheme::Dark));
        assert_eq!(on_disk.reasoning_effort.as_deref(), Some("medium"));
        assert_eq!(on_disk.context.as_deref(), Some("Keep permanent context"));
        assert_eq!(on_disk.hyprland_bindings, Some(false));
        assert_eq!(on_disk.portal_input, Some(PortalInputMode::Dbus));
        assert_eq!(on_disk.fps, Some(12.25));
        assert_eq!(on_disk.actions.len(), 2);
        assert!((on_disk.resolved_wake_config().threshold - 0.35).abs() < 1e-6);
        assert!(!on_disk.resolved_wake_config().enabled);

        // Live session preserves all CLI overrides while picking up new @ff actions.
        state.apply_saved_config(&saved);
        assert_eq!(state.base_opts.bar_theme(), BarTheme::Light);
        assert_eq!(state.base_opts.context(), Some("PRIVATE CLI CONTEXT"));
        assert!(state.base_opts.share_hyprland_bindings());
        assert_eq!(state.base_opts.portal_input(), PortalInputMode::Eis);
        assert!((state.base_opts.fps() - 5.0).abs() < 1e-6);
        assert_eq!(state.base_opts.timeout_secs(), Some(20.0));
        assert_eq!(state.base_opts.reasoning_effort(), "high");
        assert!(state.base_opts.mic());
        assert!(!state.base_opts.overlay());
        assert!(state.base_opts.wake_word_enabled());
        assert_eq!(
            state.base_opts.wake_config().start_phrases,
            vec!["cli wake"]
        );
        assert!(!state.base_opts.wake_config().chimes);
        assert_eq!(state.base_opts.actions.len(), 2);

        // Reloading config.toml preserves CLI overrides and reflects disk edits.
        let reloaded = state
            .settings
            .reload_from_path(state.base_opts.resolve_reload_path())
            .expect("reload should find config.toml");
        state.apply_saved_config(&reloaded);
        assert_eq!(state.base_opts.bar_theme(), BarTheme::Light);
        assert_eq!(state.base_opts.context(), Some("PRIVATE CLI CONTEXT"));
        assert_eq!(
            state.settings.loaded_from.as_deref(),
            Some(toml_path.as_path())
        );

        // Next session without CLI flags loads config.toml (shadowing legacy session.json).
        let mut next = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        next.load_session_config_in(Some(dir.path()))?;
        assert_eq!(next.bar_theme(), BarTheme::Dark);
        assert_eq!(next.reasoning_effort(), "medium");
        assert_eq!(next.context(), Some("Keep permanent context"));
        assert!(!next.share_hyprland_bindings());
        assert_eq!(next.portal_input(), PortalInputMode::Dbus);
        assert!((next.fps() - 12.25).abs() < 1e-6);
        assert_eq!(next.mic(), crate::options::default_mic_available());
        assert!(next.overlay());
        assert!(!next.wake_word_enabled());
        assert_eq!(next.actions.len(), 2);
        Ok(())
    }

    #[test]
    fn x11_bar_defaults_round_trip_without_persisting_pin_or_other_overrides() -> Result<()> {
        assert_eq!(initial_window_level(true), egui::WindowLevel::Normal);
        assert_eq!(initial_window_level(false), egui::WindowLevel::AlwaysOnTop);
        let dir = tempfile::tempdir()?;
        let make_options = || -> Result<Options> {
            let mut opts = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
            opts.load_session_config_in(Some(dir.path()))?;
            Ok(opts)
        };
        let mut state = BarState::with_compositor(make_options()?, Compositor::X11);
        state.mic = false;
        state.overlay = false;
        state.wake_word = true;
        state.monitors = Monitors::All;
        state.system_audio = true;
        state.save_bar_defaults().expect("save bar controls");
        let mut restored = BarState::with_compositor(make_options()?, Compositor::X11);
        assert!(!restored.mic && restored.wake_word && !restored.overlay);
        assert_eq!(restored.monitors, Monitors::All);
        assert!(!restored.system_audio);
        restored.settings.path = None;
        restored.mic = true;
        restored.wake_word = false;
        assert!(restored.save_bar_defaults().is_none());
        assert!(!restored.settings.mic && restored.settings.wake_enabled);
        Ok(())
    }

    #[test]
    fn save_bar_defaults_guards_active_sessions_validation_and_android_overlay() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let make_options = |mode: &str, extra: &[&str]| -> Result<Options> {
            let mut argv = vec!["freefall", "--bar", "--mode", mode];
            argv.extend_from_slice(extra);
            let mut opts = Options::parse_from(argv);
            opts.load_session_config_in(Some(dir.path()))?;
            Ok(opts)
        };

        // Saving while connected is rejected without mutating editor defaults.
        let mut state = BarState::with_compositor(make_options("linux", &[])?, Compositor::X11);
        state.connection = ConnectionState::Connected;
        state.mic = false;
        state.overlay = false;
        state.wake_word = true;
        state.monitors = Monitors::All;
        assert!(state.save_bar_defaults().is_none());
        assert!(state.settings.mic && !state.settings.wake_enabled && state.settings.overlay);
        assert_eq!(state.settings.monitors, Monitors::Focused);

        // Validation failure rolls back all four promoted fields cleanly.
        state.connection = ConnectionState::Disconnected;
        state.settings.timeout_text = "not-a-number".into();
        assert!(state.save_bar_defaults().is_none());
        assert!(state.settings.mic && !state.settings.wake_enabled && state.settings.overlay);
        assert_eq!(state.settings.monitors, Monitors::Focused);
        assert!(matches!(state.settings.status, SaveStatus::Error(_)));

        // Saving and applying live keeps an already-running wake listener ready.
        state.settings.timeout_text.clear();
        state.wake_ready = true;
        let saved = state.save_bar_defaults().expect("save valid bar defaults");
        state.apply_saved_config(&saved);
        assert!(state.wake_word && state.wake_ready);
        assert!(!state.mic && !state.overlay && state.monitors == Monitors::All);

        // Android mode does not overwrite the desktop overlay default with false.
        let mut android = BarState::new(make_options("android", &[])?);
        android.settings.overlay = true;
        android.overlay = false;
        android.mic = true;
        let saved_android = android.save_bar_defaults().expect("save android defaults");
        assert_eq!(saved_android.overlay, Some(true));
        assert_eq!(saved_android.mic, Some(true));

        // Explicit CLI flags still take priority over saved bar defaults on next launch.
        let cli_override = make_options("linux", &["--no-mic", "--monitors", "focused"])?;
        assert!(!cli_override.mic());
        assert_eq!(cli_override.monitors(), Monitors::Focused);
        Ok(())
    }

    #[test]
    fn settings_changes_without_cli_overrides_apply_live_and_retain_bar_controls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        opts.load_session_config_in(Some(dir.path()))?;
        opts.apply_config(&ConfigFile {
            mic: Some(true),
            ..Default::default()
        });
        let mut state = BarState::new(opts);

        // User toggles live bar controls manually before opening Settings.
        state.toggle_mic();
        state.overlay = false;
        state.hyprland_bindings = false;
        state.toggle_wake_word(true);

        // An unrelated Settings edit (Dark theme) applies live without clobbering bar toggles.
        state.settings.bar_theme = BarTheme::Dark;
        let saved = state.settings.save_now().expect("save theme");
        state.apply_saved_config(&saved);
        assert_eq!(state.base_opts.bar_theme(), BarTheme::Dark);
        assert!(!state.mic);
        assert!(!state.overlay);
        assert!(!state.hyprland_bindings);
        assert!(state.wake_word);

        // Editing a setting that has no CLI override still updates the live bar control.
        state.toggle_mic();
        state.settings.mic = false;
        let saved = state.settings.save_now().expect("save mic off");
        state.apply_saved_config(&saved);
        assert!(!state.base_opts.mic());
        assert!(!state.mic);

        state.settings.mic = true;
        let saved = state.settings.save_now().expect("save mic on");
        state.apply_saved_config(&saved);
        assert!(state.base_opts.mic());
        assert!(state.mic);

        state.settings.overlay = false;
        let saved = state.settings.save_now().expect("save overlay off");
        state.apply_saved_config(&saved);
        assert!(!state.base_opts.overlay());
        assert!(!state.overlay);

        state.settings.overlay = true;
        let saved = state.settings.save_now().expect("save overlay on");
        state.apply_saved_config(&saved);
        assert!(state.base_opts.overlay());
        assert!(state.overlay);

        // Verify wake listener transition planning across all edge cases.
        let off = WakeConfig {
            enabled: false,
            ..Default::default()
        };
        let on = WakeConfig {
            enabled: true,
            ..Default::default()
        };
        let mut on_chimes_off = on.clone();
        on_chimes_off.chimes = false;
        let mut on_new_phrase = on.clone();
        on_new_phrase.start_phrases = vec!["wake computer".into()];

        assert_eq!(
            plan_wake_update(false, &off, None, &off, None),
            WakeUpdate::Keep
        );
        assert_eq!(
            plan_wake_update(true, &off, None, &off, None),
            WakeUpdate::Keep
        );
        assert_eq!(
            plan_wake_update(false, &off, None, &on, None),
            WakeUpdate::Start
        );
        assert_eq!(
            plan_wake_update(true, &off, None, &on, None),
            WakeUpdate::Keep
        );
        assert_eq!(
            plan_wake_update(true, &on, None, &off, None),
            WakeUpdate::Stop
        );
        assert_eq!(
            plan_wake_update(false, &on, None, &on, None),
            WakeUpdate::Keep
        );
        assert_eq!(
            plan_wake_update(true, &on, None, &on_chimes_off, None),
            WakeUpdate::Keep
        );
        assert_eq!(
            plan_wake_update(true, &on, None, &on_new_phrase, None),
            WakeUpdate::Restart
        );
        Ok(())
    }

    #[test]
    fn no_overlay_cli_override_preserved_for_preview_and_connect() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts =
            Options::parse_from(["freefall", "--mode", "linux", "--bar", "--no-overlay"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);
        assert!(!state.overlay);

        // Toggling Overlay off then on in Settings updates config.toml, not the --no-overlay run.
        state.settings.overlay = false;
        let saved = state.settings.save_now().expect("save overlay off");
        state.apply_saved_config(&saved);
        assert!(!state.overlay);
        assert!(!state.base_opts.overlay());

        state.settings.overlay = true;
        let saved = state.settings.save_now().expect("save overlay on");
        state.apply_saved_config(&saved);
        assert!(!state.overlay);
        assert!(!state.base_opts.overlay());

        // Reloading also preserves --no-overlay.
        let reloaded = state
            .settings
            .reload_from_path(state.base_opts.resolve_reload_path())
            .expect("reload");
        state.apply_saved_config(&reloaded);
        assert!(!state.overlay);
        assert!(matches!(
            state.connect_action(),
            Some(BarAction::Connect { overlay: false, .. })
        ));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));

        // Explicit bar Overlay toggle still works for the current session and survives autosave.
        state.overlay = true;
        state.settings.bar_theme = BarTheme::Dark;
        let saved = state.settings.save_now().expect("save dark");
        state.apply_saved_config(&saved);
        assert!(state.overlay);
        assert!(state.session_options(None).overlay());
        Ok(())
    }

    #[test]
    fn windows_bar_cycles_monitors_and_syncs_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from(["freefall", "--mode", "windows", "--bar"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);
        assert_eq!(state.windows_monitor_chip_label(), "Monitor: Primary");

        state.apply_bar_event(BarEvent::WindowsMonitors(vec![
            WindowsMonitorInfo {
                index: 1,
                id: 1,
                device_name: r"\\.\DISPLAY1".into(),
                friendly_name: "Dell U2720Q".into(),
                rect: (0, 0, 3840, 2160),
                scale_percent: 150,
                is_primary: true,
            },
            WindowsMonitorInfo {
                index: 2,
                id: 2,
                device_name: r"\\.\DISPLAY2".into(),
                friendly_name: "LG UltraGear".into(),
                rect: (-1920, 540, 1920, 1080),
                scale_percent: 100,
                is_primary: false,
            },
        ]));

        // Cycle: Primary -> DISPLAY1 -> DISPLAY2 -> All -> Primary.
        let _ = state.cycle_windows_monitor();
        assert_eq!(state.monitors, Monitors::Select("DISPLAY1".into()));
        assert_eq!(state.windows_monitor_chip_label(), "Monitor: #1 DISPLAY1");

        let _ = state.cycle_windows_monitor();
        assert_eq!(state.monitors, Monitors::Select("DISPLAY2".into()));
        assert_eq!(state.windows_monitor_chip_label(), "Monitor: #2 DISPLAY2");
        assert_eq!(
            state.session_options(None).monitors(),
            Monitors::Select("DISPLAY2".into())
        );

        let _ = state.cycle_windows_monitor();
        assert_eq!(state.monitors, Monitors::All);
        assert_eq!(state.windows_monitor_chip_label(), "Monitors: All (2)");

        let _ = state.cycle_windows_monitor();
        assert_eq!(state.monitors, Monitors::Primary);

        // Saving monitors in Settings persists to config.toml and updates idle BarState.
        state.settings.monitors = Monitors::Select("DISPLAY2".into());
        let saved = state.settings.save_now().expect("save monitors");
        state.apply_saved_config(&saved);
        assert_eq!(state.monitors, Monitors::Select("DISPLAY2".into()));
        assert_eq!(
            state.connect_action().map(|a| match a {
                BarAction::Connect { monitors, .. } => monitors,
                other => panic!("unexpected action: {other:?}"),
            }),
            Some(Monitors::Select("DISPLAY2".into()))
        );
        Ok(())
    }

    #[test]
    fn transient_session_context_combines_without_modifying_config_toml() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("freefall");
        std::fs::create_dir_all(&freefall_dir)?;
        let config_path = freefall_dir.join("config.toml");
        std::fs::write(
            &config_path,
            "context = \"Always prefer keyboard shortcuts.\"\n",
        )?;

        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);

        assert!(!state.has_session_context());
        assert_eq!(state.normalized_session_context(), None);

        state.session_context = "  Only inspect the active Firefox window.  ".into();
        assert!(state.has_session_context());
        assert_eq!(
            state.normalized_session_context().as_deref(),
            Some("Only inspect the active Firefox window.")
        );

        let session_opts = state.session_options(None);
        let offer = crate::sandbox::SCREEN.session(&session_opts);
        let combined = offer["context"].as_str().unwrap();
        assert!(
            combined.contains(
                "Always prefer keyboard shortcuts.\n\nSession notes:\nOnly inspect the active Firefox window."
            ),
            "unexpected combined session context: {combined}"
        );

        // Unrelated Settings autosave must never write transient session context to config.toml.
        state.settings.bar_theme = BarTheme::Dark;
        let saved = state.settings.save_now().expect("save theme");
        state.apply_saved_config(&saved);
        let raw = std::fs::read_to_string(&config_path)?;
        assert!(raw.contains("Always prefer keyboard shortcuts."));
        assert!(!raw.contains("Firefox"));
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?.context.as_deref(),
            Some("Always prefer keyboard shortcuts.")
        );

        // CLI --context also combines with transient session notes without persisting either.
        let mut cli_opts = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--bar",
            "--context",
            "CLI guardrail",
        ]);
        cli_opts.load_session_config_in(Some(dir.path()))?;
        let mut cli_state = BarState::new(cli_opts);
        cli_state.session_context = "Extra temporary note".into();
        let cli_offer = crate::sandbox::SCREEN.session(&cli_state.session_options(None));
        let cli_combined = cli_offer["context"].as_str().unwrap();
        assert!(cli_combined.contains("CLI guardrail\n\nSession notes:\nExtra temporary note"));
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?.context.as_deref(),
            Some("Always prefer keyboard shortcuts.")
        );
        Ok(())
    }

    #[test]
    fn session_context_presets_toggle_cleanly_alongside_custom_notes() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        let read_only = &CONTEXT_PRESETS[0];
        let ask_before = &CONTEXT_PRESETS[1];
        let brief = &CONTEXT_PRESETS[2];

        assert!(!state.has_context_preset(read_only));
        assert!(state.toggle_context_preset(read_only));
        assert!(state.has_context_preset(read_only));
        assert_eq!(state.session_context, read_only.instruction);

        state.session_context = format!("Working on tax form.\n{}", state.session_context);
        assert!(state.toggle_context_preset(ask_before));
        assert!(state.toggle_context_preset(brief));
        assert!(state.has_context_preset(read_only));
        assert!(state.has_context_preset(ask_before));
        assert!(state.has_context_preset(brief));

        // Toggling a middle preset off preserves both custom text and remaining presets.
        assert!(!state.toggle_context_preset(read_only));
        assert!(!state.has_context_preset(read_only));
        assert!(state.session_context.contains("Working on tax form."));
        assert!(state.has_context_preset(ask_before));
        assert!(state.has_context_preset(brief));

        assert!(!state.toggle_context_preset(ask_before));
        assert!(!state.toggle_context_preset(brief));
        assert_eq!(state.session_context, "Working on tax form.");

        assert!(state.clear_session_context());
        assert!(!state.clear_session_context());
        assert!(state.session_context.is_empty());
    }

    #[test]
    fn mid_session_context_injection_tracks_dirty_state_and_persists_for_reconnect() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar", "--no-mic"]));
        state.session_context = "Focus on terminal.".into();
        assert!(!state.session_context_dirty());
        assert_eq!(state.inject_session_context(), None);

        assert_eq!(
            state.connect_action(),
            Some(BarAction::Connect {
                prompt: None,
                mic: false,
                system_audio: false,
                overlay: true,
                hyprland_bindings: true,
                monitors: Monitors::Focused,
                session_context: Some("Focus on terminal.".into()),
            })
        );
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert!(!state.session_context_dirty());

        // Whitespace padding alone does not mark context dirty.
        state.session_context = "  Focus on terminal.  ".into();
        assert!(!state.session_context_dirty());

        // Real edit marks context dirty and produces an InjectSessionContext action.
        state.session_context = "Focus on terminal.\nAsk before running commands.".into();
        assert!(state.session_context_dirty());
        assert_eq!(
            state.inject_session_context(),
            Some(BarAction::InjectSessionContext(
                "Focus on terminal.\nAsk before running commands.".into()
            ))
        );
        assert!(!state.session_context_dirty());
        assert_eq!(state.inject_session_context(), None);

        // Clearing while connected also becomes injectable so the model is told notes were cleared.
        assert!(state.clear_session_context());
        assert!(state.session_context_dirty());
        assert_eq!(
            state.inject_session_context(),
            Some(BarAction::InjectSessionContext(String::new()))
        );
        assert!(!state.session_context_dirty());

        // Re-adding notes, injecting, and disconnecting preserves notes for the next reconnect by default.
        state.session_context = "Stay in read-only mode.".into();
        assert!(state.inject_session_context().is_some());
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.applied_session_context, None);
        assert_eq!(state.session_context, "Stay in read-only mode.");
        assert_eq!(
            state.connect_action(),
            Some(BarAction::Connect {
                prompt: None,
                mic: false,
                system_audio: false,
                overlay: true,
                hyprland_bindings: true,
                monitors: Monitors::Focused,
                session_context: Some("Stay in read-only mode.".into()),
            })
        );
    }

    #[test]
    fn clear_on_disconnect_clears_only_after_active_session() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar", "--no-mic"]));
        state.clear_context_on_disconnect = true;
        state.session_context = "Keep across demo preview.".into();

        // Stopping a Demo overlay preview must not wipe transient session notes.
        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert_eq!(state.session_context, "Keep across demo preview.");

        // Local stop after connecting clears transient context.
        state.connect_action();
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.session_action(), Some(BarAction::Disconnect));
        assert!(state.session_context.is_empty());
        assert!(
            state
                .logs
                .iter()
                .any(|entry| entry.text.contains("Cleared transient session context"))
        );

        // Emergency stop (Esc Esc) also clears when enabled.
        state.session_context = "Clear on emergency stop.".into();
        state.connect_action();
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        let t0 = Instant::now();
        assert_eq!(state.handle_escape(t0), None);
        assert_eq!(
            state.handle_escape(t0 + Duration::from_millis(200)),
            Some(BarAction::EmergencyStop)
        );
        assert!(state.session_context.is_empty());

        // Remote disconnect also clears when enabled.
        state.session_context = "Clear on remote close.".into();
        state.apply_event(SessionEvent::State(ConnectionState::Connecting));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert!(state.session_context.is_empty());

        // With clear_context_on_disconnect disabled (default), notes persist across reconnects.
        state.clear_context_on_disconnect = false;
        state.session_context = "Persist across reconnects.".into();
        state.connect_action();
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.session_context, "Persist across reconnects.");
    }

    #[tokio::test]
    async fn wake_word_driver_prefs_pick_up_transient_context_and_respect_clear_on_disconnect()
    -> Result<()> {
        let mut base_opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        base_opts.apply_config(&ConfigFile {
            context: Some("Persistent base instruction.".into()),
            ..Default::default()
        });

        let mut prefs = DriverPrefs::from_options(&base_opts);
        prefs.set_session_context(Some("  Wake-triggered task context.  ".into()));

        let wake_opts = prefs.wake_session_options(&base_opts);
        assert!(wake_opts.mic());
        assert_eq!(wake_opts.prompt(), "");
        assert_eq!(
            wake_opts.session_context(),
            Some("Wake-triggered task context.")
        );
        let wake_offer = crate::sandbox::SCREEN.session(&wake_opts);
        let wake_ctx = wake_offer["context"].as_str().unwrap();
        assert!(wake_ctx.contains(
            "Persistent base instruction.\n\nSession notes:\nWake-triggered task context."
        ));

        // Default keeps transient notes across disconnects for the next wake trigger.
        prefs.on_session_disconnected();
        assert_eq!(
            prefs.wake_session_options(&base_opts).session_context(),
            Some("Wake-triggered task context.")
        );

        // Enabling clear_context_on_disconnect clears transient notes after a session ends.
        prefs.clear_context_on_disconnect = true;
        prefs.on_session_disconnected();
        assert_eq!(
            prefs.wake_session_options(&base_opts).session_context(),
            None
        );
        let after_clear = crate::sandbox::SCREEN.session(&prefs.wake_session_options(&base_opts));
        let after_ctx = after_clear["context"].as_str().unwrap();
        assert!(after_ctx.contains("Persistent base instruction."));
        assert!(!after_ctx.contains("Session notes:"));

        // Also verify spawn_driver processes context sync/inject actions cleanly offline.
        let (action_tx, action_rx) = mpsc::unbounded_channel();
        let (event_tx, _event_rx) = mpsc::unbounded_channel();
        let repaint = Arc::new(Mutex::new(None));
        let driver = spawn_driver(
            &Handle::current(),
            base_opts,
            Trace::default(),
            action_rx,
            event_tx,
            repaint,
            Arc::new(Mutex::new(None)),
        );
        action_tx
            .send(BarAction::UpdateSessionContext(Some("Wake note".into())))
            .unwrap();
        action_tx
            .send(BarAction::SetClearContextOnDisconnect(true))
            .unwrap();
        action_tx
            .send(BarAction::InjectSessionContext("Updated wake note".into()))
            .unwrap();
        action_tx.send(BarAction::Shutdown).unwrap();
        tokio::time::timeout(Duration::from_secs(2), driver).await??;
        Ok(())
    }

    #[test]
    fn promote_session_context_to_defaults_appends_idempotently_and_handles_errors() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("freefall").join("config.toml");

        let mut opts = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--bar",
            "--context",
            "CLI ONLY DO NOT LEAK",
        ]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);

        // Empty transient context does nothing.
        assert!(state.promote_session_context_to_defaults().is_none());
        assert!(!config_path.exists());

        // First promote writes to config.toml without leaking CLI --context.
        state.session_context = "Keep replies brief.".into();
        let saved = state
            .promote_session_context_to_defaults()
            .expect("first promote should save");
        state.apply_saved_config(&saved);
        assert_eq!(state.settings.context, "Keep replies brief.");
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?.context.as_deref(),
            Some("Keep replies brief.")
        );
        let raw = std::fs::read_to_string(&config_path)?;
        assert!(!raw.contains("CLI ONLY DO NOT LEAK"));

        // Re-promoting the exact same note is idempotent and does not duplicate.
        assert!(state.promote_session_context_to_defaults().is_none());
        assert_eq!(state.settings.context, "Keep replies brief.");
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?.context.as_deref(),
            Some("Keep replies brief.")
        );

        // Promoting a second distinct note appends with a blank line separator.
        state.session_context = "Ask before submitting forms.".into();
        let saved = state
            .promote_session_context_to_defaults()
            .expect("second promote should append and save");
        state.apply_saved_config(&saved);
        assert_eq!(
            state.settings.context,
            "Keep replies brief.\n\nAsk before submitting forms."
        );
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?.context.as_deref(),
            Some("Keep replies brief.\n\nAsk before submitting forms.")
        );

        // If another Settings field is invalid, promote rolls back settings.context and leaves disk untouched.
        let before_disk = std::fs::read_to_string(&config_path)?;
        state.settings.timeout_text = "not-a-number".into();
        state.session_context = "Should roll back.".into();
        assert!(state.promote_session_context_to_defaults().is_none());
        assert_eq!(
            state.settings.context,
            "Keep replies brief.\n\nAsk before submitting forms."
        );
        assert_eq!(std::fs::read_to_string(&config_path)?, before_disk);
        assert!(matches!(state.status_tone, Tone::Error));
        Ok(())
    }

    #[test]
    fn overlay_visibility_toggles_live_in_session_and_preview_and_resets_cleanly() {
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        let mut state = BarState::new(opts);

        // Disconnected: no live overlay to toggle.
        assert_eq!(state.live_overlay, None);
        assert!(state.overlay_visible());
        assert_eq!(state.toggle_overlay_visibility(), None);

        // Late OverlayVisible while disconnected is ignored.
        state.apply_event(SessionEvent::OverlayVisible(false));
        assert_eq!(state.live_overlay, None);

        // Active session with a desktop overlay can toggle visibility live.
        state.connect_action();
        state.apply_bar_event(BarEvent::LiveOverlay(Some(true)));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert_eq!(state.live_overlay, Some(true));
        assert!(state.overlay_visible());

        assert_eq!(
            state.toggle_overlay_visibility(),
            Some(BarAction::SetOverlayVisible(false))
        );
        assert_eq!(state.live_overlay, Some(false));
        assert!(!state.overlay_visible());

        // Clearing ink during an active session keeps the overlay toggle available.
        state.apply_event(SessionEvent::Cleared);
        assert_eq!(state.connection, ConnectionState::Connected);
        assert_eq!(state.live_overlay, Some(false));

        assert_eq!(
            state.toggle_overlay_visibility(),
            Some(BarAction::SetOverlayVisible(true))
        );
        assert_eq!(state.live_overlay, Some(true));
        assert!(state.overlay_visible());

        // Hide again, then disconnect: visibility resets cleanly to visible / unavailable.
        assert_eq!(
            state.toggle_overlay_visibility(),
            Some(BarAction::SetOverlayVisible(false))
        );
        assert!(!state.overlay_visible());
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.live_overlay, None);
        assert!(state.overlay_visible());

        // Local overlay preview (Demo) also supports live hide/show and resets on clear or connect.
        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        state.apply_bar_event(BarEvent::LiveOverlay(Some(true)));
        assert_eq!(
            state.toggle_overlay_visibility(),
            Some(BarAction::SetOverlayVisible(false))
        );
        assert!(!state.overlay_visible());
        // Backend failure event reverts optimistic toggle.
        state.apply_event(SessionEvent::OverlayVisible(true));
        assert!(state.overlay_visible());
        // Clear overlay in Demo returns to Disconnected and clears live_overlay.
        state.apply_event(SessionEvent::Cleared);
        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert_eq!(state.live_overlay, None);

        // Emergency stop from hidden preview resets live_overlay immediately.
        state.apply_event(SessionEvent::State(ConnectionState::Demo));
        state.apply_bar_event(BarEvent::LiveOverlay(Some(false)));
        assert!(!state.overlay_visible());
        let _ = state.trigger_emergency_stop("Emergency stop");
        assert_eq!(state.live_overlay, None);
        assert!(state.overlay_visible());
    }

    #[test]
    fn mic_level_tracks_active_mic_and_wake_standby_and_zeros_when_muted_or_idle() {
        let opts = Options::parse_from(["freefall", "--mode", "linux", "--bar", "--mic"]);
        let mut state = BarState::new(opts);

        // Idle disconnected without wake-word ignores all levels.
        assert!(!state.mic_listening());
        state.apply_event(SessionEvent::MicLevel(0.7));
        state.apply_bar_event(BarEvent::WakeMicLevel(0.6));
        assert_eq!(state.mic_level, 0.0);

        // Wake-word standby accepts WakeMicLevel and ignores SessionEvent::MicLevel.
        let _ = state.toggle_wake_word(true);
        state.apply_bar_event(BarEvent::WakeMicLevel(0.5));
        assert_eq!(state.mic_level, 0.0, "not ready yet");
        state.apply_bar_event(BarEvent::WakeStatus {
            listening: true,
            text: "Listening locally for “hey freefall”".into(),
        });
        assert!(state.mic_listening());
        state.apply_bar_event(BarEvent::WakeMicLevel(0.55));
        assert!((state.mic_level - 0.55).abs() < 1e-6);
        // Stale session mic levels while disconnected do not clobber standby level.
        state.apply_event(SessionEvent::MicLevel(0.9));
        assert!((state.mic_level - 0.55).abs() < 1e-6);

        // Connecting resets standby level; active unmuted session accepts SessionEvent::MicLevel.
        state.connect_action();
        assert_eq!(state.mic_level, 0.0);
        state.apply_bar_event(BarEvent::LiveMic(Some(true)));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        assert!(state.mic_listening());
        state.apply_event(SessionEvent::MicLevel(0.8));
        assert!((state.mic_level - 0.8).abs() < 1e-6);
        // Late wake levels while active are ignored without clobbering the live session level.
        state.apply_bar_event(BarEvent::WakeMicLevel(0.2));
        assert!((state.mic_level - 0.8).abs() < 1e-6);

        // Muting live mic immediately clears mic_level and rejects further levels.
        assert_eq!(state.toggle_mic(), Some(BarAction::SetMic(false)));
        assert!(!state.mic_listening());
        assert_eq!(state.mic_level, 0.0);
        state.apply_event(SessionEvent::MicLevel(0.9));
        assert_eq!(state.mic_level, 0.0);

        // Unmuting restores level tracking; disconnecting clears it.
        assert_eq!(state.toggle_mic(), Some(BarAction::SetMic(true)));
        assert!(state.mic_listening());
        state.apply_event(SessionEvent::MicLevel(0.5));
        assert!((state.mic_level - 0.5).abs() < 1e-6);
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert_eq!(state.mic_level, 0.0);

        // Turning wake-word off clears standby level immediately.
        state.apply_bar_event(BarEvent::WakeMicLevel(0.6));
        assert!((state.mic_level - 0.6).abs() < 1e-6);
        let _ = state.toggle_wake_word(false);
        assert_eq!(state.mic_level, 0.0);
        assert!(!state.mic_listening());
    }

    #[test]
    fn mic_level_smoother_is_zero_cost_at_rest_and_decays_cleanly() {
        let mut smoother = MicLevelSmoother::default();
        let mut now = Instant::now();

        // Completely settled at 0.0 -> requests no repaint.
        assert!(!smoother.step(0.0, now));
        assert_eq!(smoother.value(), 0.0);

        // Non-finite inputs sanitize to 0.0 without requesting animation.
        assert!(!smoother.step(f32::NAN, now));
        assert_eq!(smoother.value(), 0.0);

        // Speech onset rises quickly and converges cleanly to the target.
        assert!(smoother.step(0.8, now));
        assert!(smoother.value() > 0.1 && smoother.value() < 0.8);
        let mut settled = false;
        for _ in 0..20 {
            now += Duration::from_millis(33);
            if !smoother.step(0.8, now) {
                settled = true;
                break;
            }
        }
        assert!(settled, "smoother should settle on steady target");
        assert_eq!(smoother.value(), 0.8);

        // Silence decays smoothly back to 0.0 and stops requesting frames.
        let mut decayed = false;
        for _ in 0..30 {
            now += Duration::from_millis(33);
            if !smoother.step(0.0, now) {
                decayed = true;
                break;
            }
        }
        assert!(decayed, "smoother should settle back to 0.0");
        assert_eq!(smoother.value(), 0.0);

        // Immediate reset snaps to 0.0 with no further animation.
        assert!(smoother.step(0.9, now));
        smoother.reset();
        assert_eq!(smoother.value(), 0.0);
        assert!(!smoother.step(0.0, now + Duration::from_millis(33)));
    }

    #[test]
    fn diagnostics_state_deduplicates_requests_and_copies_redacted_report() {
        let mut state = BarState::new(Options::parse_from([
            "freefall", "--bar", "--mode", "linux",
        ]));
        assert!(!state.diagnostics.running);
        assert!(state.diagnostics.report.is_none());
        assert_eq!(state.diagnostics_copy_text(), None);

        // Requesting diagnostics marks running and deduplicates concurrent clicks.
        assert_eq!(state.request_diagnostics(), Some(BarAction::RunDiagnostics));
        assert!(state.diagnostics.running);
        assert_eq!(state.request_diagnostics(), None);

        let secret = "sk-live-secret-token-999";
        let creds = crate::auth::Credentials::new(secret, None, crate::auth::AuthSource::Env);
        let mut report = ProbeReport {
            sections: vec![crate::protocol::ProbeSection {
                title: "Account".into(),
                key_width: 16,
                checks: vec![crate::protocol::ProbeCheck::new(
                    "wham/usage",
                    format!("HTTP 401: invalid {secret}"),
                    ProbeSeverity::Error,
                )],
            }],
            account: crate::protocol::AccountUsageSummary::default(),
        };
        report.redact_with(&creds);

        state.apply_bar_event(BarEvent::DiagnosticsReport(Box::new(report.clone())));
        assert!(!state.diagnostics.running);
        assert_eq!(state.diagnostics.report.as_ref(), Some(&report));

        let copied = state
            .diagnostics_copy_text()
            .expect("diagnostics report should be copyable");
        assert_eq!(copied, report.format_text());
        assert!(copied.contains("<redacted>"));
        assert!(!copied.contains(secret));

        let t0 = Instant::now();
        state.mark_diagnostics_copied(t0);
        assert!(state.diagnostics.copied_recently(t0));
        assert!(
            state
                .diagnostics
                .copied_recently(t0 + Duration::from_secs(1))
        );
        assert!(
            !state
                .diagnostics
                .copied_recently(t0 + COPY_FEEDBACK_DURATION + Duration::from_millis(1))
        );

        // Refresh is allowed once the previous run finishes.
        assert_eq!(state.request_diagnostics(), Some(BarAction::RunDiagnostics));
        assert!(state.diagnostics.running);
    }

    #[test]
    fn log_entries_support_single_copy_copy_all_and_clear() {
        let mut state = BarState::new(Options::parse_from([
            "freefall", "--bar", "--mode", "linux",
        ]));
        let t0 = Instant::now();
        assert_eq!(state.copy_all_logs(t0), None);
        assert_eq!(state.copy_log_entry(0, t0), None);

        state.push_log(LogKind::User, "You: Open https://example.com");
        state.apply_event(SessionEvent::Reply("Opened https://example.com".into()));
        state.apply_event(SessionEvent::Status {
            text: "Checking overlay…".into(),
            tone: Tone::Warning,
        });
        state.apply_event(SessionEvent::Log("Backend error: socket closed".into()));

        // Copying a single entry returns verbatim text without category prefixes.
        let reply = state
            .copy_log_entry(1, t0)
            .expect("reply entry should be copyable");
        assert_eq!(reply, "Opened https://example.com");
        assert_eq!(
            state.active_log_copy_feedback(t0),
            Some(LogCopyFeedback::Entry(1))
        );

        let err = state
            .copy_log_entry(3, t0 + Duration::from_millis(100))
            .expect("error entry should be copyable");
        assert_eq!(err, "Backend error: socket closed");
        assert_eq!(
            state.active_log_copy_feedback(t0 + Duration::from_millis(100)),
            Some(LogCopyFeedback::Entry(3))
        );

        // Copy all formats every entry with clean role/severity prefixes.
        let all = state
            .copy_all_logs(t0 + Duration::from_millis(200))
            .expect("non-empty log should copy all");
        assert_eq!(
            all,
            concat!(
                "You: Open https://example.com\n",
                "[Reply] Opened https://example.com\n",
                "[Warn] Checking overlay…\n",
                "[Error] Backend error: socket closed"
            )
        );
        assert_eq!(
            state.active_log_copy_feedback(t0 + Duration::from_millis(200)),
            Some(LogCopyFeedback::All)
        );
        assert_eq!(
            state.active_log_copy_feedback(
                t0 + Duration::from_millis(200) + COPY_FEEDBACK_DURATION + Duration::from_millis(1)
            ),
            None
        );

        // Clearing removes all entries and resets copy feedback.
        state.clear_logs();
        assert!(state.logs.is_empty());
        assert_eq!(state.log_copy_feedback, None);
        assert_eq!(state.copy_all_logs(t0), None);
    }

    #[test]
    fn switching_to_diagnostics_tab_does_not_mark_settings_dirty() {
        let mut state = BarState::new(Options::parse_from([
            "freefall", "--bar", "--mode", "linux",
        ]));
        assert_eq!(state.settings.tab, SettingsTab::General);
        assert_eq!(state.settings.status, SaveStatus::Clean);
        assert!(state.settings.dirty_since.is_none());

        state.settings.tab = SettingsTab::Diagnostics;
        assert_eq!(state.settings.status, SaveStatus::Clean);
        assert!(state.settings.dirty_since.is_none());
    }

    #[test]
    fn audio_device_settings_autosave_reload_and_respect_cli_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("freefall").join("config.toml");

        let opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        let mut state = BarState::new(opts);
        assert_eq!(state.settings.mic_device, None);
        assert_eq!(state.settings.speaker_device, None);

        // Select specific mic and speaker and auto-save.
        state.settings.mic_device = Some("alsa_input.usb-Yeti".into());
        state.settings.speaker_device = Some("alsa_output.usb-DAC".into());
        let saved = state.settings.save_now().expect("devices should save");
        assert_eq!(saved.mic_device.as_deref(), Some("alsa_input.usb-Yeti"));
        assert_eq!(saved.speaker_device.as_deref(), Some("alsa_output.usb-DAC"));

        let _ = state.apply_saved_config(&saved);
        assert_eq!(
            state.session_options(None).mic_device().as_deref(),
            Some("alsa_input.usb-Yeti")
        );
        assert_eq!(
            state.session_options(None).speaker_device().as_deref(),
            Some("alsa_output.usb-DAC")
        );

        let raw = std::fs::read_to_string(&config_path)?;
        assert!(raw.contains("mic_device = \"alsa_input.usb-Yeti\""));
        assert!(raw.contains("speaker_device = \"alsa_output.usb-DAC\""));

        // Selecting system default omits the fields from config.toml.
        state.settings.mic_device = None;
        state.settings.speaker_device = None;
        let cleared = state.settings.save_now().expect("default should save");
        assert_eq!(cleared.mic_device, None);
        assert_eq!(cleared.speaker_device, None);
        let raw_cleared = std::fs::read_to_string(&config_path)?;
        assert!(!raw_cleared.contains("mic_device"));
        assert!(!raw_cleared.contains("speaker_device"));

        // CLI overrides take precedence over saved config, including `--mic-device default`.
        std::fs::write(
            &config_path,
            "mic_device = \"saved-mic\"\nspeaker_device = \"saved-speaker\"\n",
        )?;
        let mut cli_opts = Options::parse_from([
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--config",
            config_path.to_str().unwrap(),
            "--mic-device",
            "default",
            "--speaker-device",
            "cli-speaker",
        ]);
        cli_opts.load_session_config()?;
        let cli_state = BarState::new(cli_opts);
        assert_eq!(cli_state.settings.mic_device.as_deref(), Some("saved-mic"));
        assert_eq!(
            cli_state.settings.speaker_device.as_deref(),
            Some("saved-speaker")
        );
        assert_eq!(cli_state.base_opts.mic_device(), None);
        assert_eq!(
            cli_state.base_opts.speaker_device().as_deref(),
            Some("cli-speaker")
        );
        Ok(())
    }

    #[test]
    fn wake_listener_restarts_when_effective_mic_device_changes() {
        let wake = WakeConfig {
            enabled: true,
            ..Default::default()
        };
        assert_eq!(
            plan_wake_update(true, &wake, None, &wake, None),
            WakeUpdate::Keep
        );
        assert_eq!(
            plan_wake_update(true, &wake, None, &wake, Some("alsa_input.usb")),
            WakeUpdate::Restart
        );
        assert_eq!(
            plan_wake_update(
                true,
                &wake,
                Some("alsa_input.usb"),
                &wake,
                Some("alsa_input.headset")
            ),
            WakeUpdate::Restart
        );
        assert_eq!(
            plan_wake_update(false, &wake, None, &wake, Some("alsa_input.usb")),
            WakeUpdate::Keep
        );
    }

    #[test]
    fn bar_position_clamping_handles_valid_edge_multimonitor_and_disconnected_displays() {
        let primary = MonitorRect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let left = MonitorRect {
            x: -1920.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let right = MonitorRect {
            x: 1920.0,
            y: 0.0,
            width: 2560.0,
            height: 1440.0,
        };
        let bar_size = Vec2::new(BAR_WIDTH_COMPACT, BAR_HEIGHT_INITIAL);

        // Completely inside primary monitor: restored verbatim.
        assert_eq!(
            clamp_bar_position(BarPosition { x: 240.0, y: 80.0 }, bar_size, &[primary]),
            Some(Pos2::new(240.0, 80.0))
        );

        // Completely inside negative-offset left monitor: restored verbatim.
        assert_eq!(
            clamp_bar_position(
                BarPosition {
                    x: -600.0,
                    y: 120.0
                },
                bar_size,
                &[left, primary]
            ),
            Some(Pos2::new(-600.0, 120.0))
        );

        // Partially overhanging right and bottom edges: clamped fully inside monitor.
        assert_eq!(
            clamp_bar_position(
                BarPosition {
                    x: 1850.0,
                    y: 1060.0
                },
                bar_size,
                &[primary]
            ),
            Some(Pos2::new(
                1920.0 - BAR_WIDTH_COMPACT,
                1080.0 - BAR_HEIGHT_INITIAL
            ))
        );

        // Partially overhanging top/left edge: clamped to monitor origin.
        assert_eq!(
            clamp_bar_position(BarPosition { x: -40.0, y: -12.0 }, bar_size, &[primary]),
            Some(Pos2::new(0.0, 0.0))
        );

        // Straddling two monitors: clamps onto the monitor with larger overlap.
        assert_eq!(
            clamp_bar_position(
                BarPosition {
                    x: 1850.0,
                    y: 200.0
                },
                bar_size,
                &[primary, right]
            ),
            Some(Pos2::new(1920.0, 200.0))
        );

        // Secondary monitor disconnected: saved bar rect has zero overlap -> OS default (`None`).
        assert_eq!(
            clamp_bar_position(
                BarPosition {
                    x: 2400.0,
                    y: 200.0
                },
                bar_size,
                &[primary]
            ),
            None
        );

        // Empty monitors (e.g. Wayland / unavailable) or non-finite coordinates -> OS default.
        assert_eq!(
            clamp_bar_position(BarPosition { x: 100.0, y: 100.0 }, bar_size, &[]),
            None
        );
        assert_eq!(
            clamp_bar_position(
                BarPosition {
                    x: f32::NAN,
                    y: 100.0
                },
                bar_size,
                &[primary]
            ),
            None
        );
        assert_eq!(
            clamp_bar_position(
                BarPosition {
                    x: f32::INFINITY,
                    y: 100.0
                },
                bar_size,
                &[primary]
            ),
            None
        );

        // Tiny monitor smaller than bar clamps cleanly to monitor origin without panicking.
        let tiny = MonitorRect {
            x: 50.0,
            y: 40.0,
            width: 200.0,
            height: 30.0,
        };
        assert_eq!(
            clamp_bar_position(BarPosition { x: 60.0, y: 45.0 }, bar_size, &[tiny]),
            Some(Pos2::new(50.0, 40.0))
        );
    }

    #[test]
    fn bar_window_state_and_position_tracker_persist_and_handle_wayland_none() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state_path = dir.path().join("state").join(BAR_STATE_FILE_NAME);

        // Missing and corrupt files return None cleanly.
        assert_eq!(BarWindowState::load_from_path(&state_path), None);
        std::fs::create_dir_all(state_path.parent().unwrap())?;
        std::fs::write(&state_path, "{not valid json")?;
        assert_eq!(BarWindowState::load_from_path(&state_path), None);
        std::fs::remove_file(&state_path)?;

        let mut tracker = PositionTracker::new(Some(state_path.clone()), None);
        let t0 = Instant::now();

        // Wayland reports `outer_rect = None`; tracker stays clean and writes nothing.
        tracker.observe(None, t0);
        assert!(!tracker.should_flush(t0 + POSITION_SAVE_DEBOUNCE));
        tracker.flush_now();
        assert!(!state_path.exists());

        // Dragging the bar records a debounced pending position and writes on flush.
        let rect1 = egui::Rect::from_min_size(Pos2::new(320.4, 95.6), Vec2::new(340.0, 48.0));
        tracker.observe(Some(rect1), t0);
        assert!(!tracker.should_flush(t0 + Duration::from_millis(100)));
        assert!(tracker.should_flush(t0 + POSITION_SAVE_DEBOUNCE));
        tracker.flush_now();

        let loaded = BarWindowState::load_from_path(&state_path).expect("state file should load");
        assert_eq!(loaded.position, Some(BarPosition { x: 320.0, y: 96.0 }));

        // Observing Wayland `None` later does not clobber the saved position.
        tracker.observe(None, t0 + Duration::from_secs(1));
        tracker.flush_now();
        assert_eq!(
            BarWindowState::load_from_path(&state_path).and_then(|s| s.position),
            Some(BarPosition { x: 320.0, y: 96.0 })
        );

        // Moving again and flushing immediately (simulating exit) updates the file.
        let rect2 = egui::Rect::from_min_size(Pos2::new(800.0, 210.0), Vec2::new(340.0, 48.0));
        tracker.observe(Some(rect2), t0 + Duration::from_secs(2));
        tracker.flush_now();
        assert_eq!(
            BarWindowState::load_from_path(&state_path).and_then(|s| s.position),
            Some(BarPosition { x: 800.0, y: 210.0 })
        );
        Ok(())
    }

    #[test]
    fn confirm_prompt_state_machine_buttons_shortcuts_and_cleanup() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        state.apply_event(SessionEvent::State(ConnectionState::Connected));

        let req = ConfirmRequest {
            command_id: "cmd_1".into(),
            title: "Delete file?".into(),
            detail: Some("Remove /tmp/a.txt".into()),
        };
        state.apply_event(SessionEvent::ConfirmPrompt(Some(req.clone())));
        assert_eq!(state.pending_confirm.as_ref(), Some(&req));
        assert_eq!(state.status_line, "Confirm: Delete file?");
        assert!(matches!(state.status_tone, Tone::Warning));
        assert!(
            state
                .logs
                .back()
                .is_some_and(|entry| entry.kind == LogKind::Warning
                    && entry.text.contains("Delete file?")
                    && entry.text.contains("Remove /tmp/a.txt"))
        );

        // Bare Y / N are ignored while typing in a text field, but Alt+A / Alt+D still work.
        assert_eq!(state.handle_confirm_key(Key::Y, false, true), None);
        assert_eq!(state.handle_confirm_key(Key::N, false, true), None);
        assert_eq!(state.handle_confirm_key(Key::Escape, false, false), None);
        assert!(state.pending_confirm.is_some());

        assert_eq!(
            state.handle_confirm_key(Key::A, true, true),
            Some(BarAction::ConfirmResponse {
                command_id: "cmd_1".into(),
                approved: true,
            })
        );
        assert!(state.pending_confirm.is_none());
        assert_eq!(state.status_line, "Allowed: Delete file?");

        // Second prompt: deny via bare N when not typing.
        let req2 = ConfirmRequest {
            command_id: "cmd_2".into(),
            title: "Send email?".into(),
            detail: None,
        };
        state.apply_event(SessionEvent::ConfirmPrompt(Some(req2)));
        assert_eq!(
            state.handle_confirm_key(Key::N, false, false),
            Some(BarAction::ConfirmResponse {
                command_id: "cmd_2".into(),
                approved: false,
            })
        );
        assert!(state.pending_confirm.is_none());
        assert_eq!(state.status_line, "Denied: Send email?");

        // Server cancel clears prompt and restores connected status.
        state.apply_event(SessionEvent::ConfirmPrompt(Some(ConfirmRequest {
            command_id: "cmd_3".into(),
            title: "Cancel me".into(),
            detail: None,
        })));
        state.apply_event(SessionEvent::ConfirmPrompt(None));
        assert!(state.pending_confirm.is_none());
        assert_eq!(state.status_line, "Connected to Skydive");

        // Esc Esc emergency stop clears pending prompt and stops session.
        state.apply_event(SessionEvent::ConfirmPrompt(Some(ConfirmRequest {
            command_id: "cmd_4".into(),
            title: "Emergency stop".into(),
            detail: None,
        })));
        let t0 = Instant::now();
        assert_eq!(state.handle_escape(t0), None);
        assert!(state.pending_confirm.is_some());
        assert_eq!(
            state.handle_escape(t0 + Duration::from_millis(100)),
            Some(BarAction::EmergencyStop)
        );
        assert!(state.pending_confirm.is_none());
        assert_eq!(state.connection, ConnectionState::Disconnected);

        // Disconnect event also clears any pending prompt.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_event(SessionEvent::ConfirmPrompt(Some(ConfirmRequest {
            command_id: "cmd_5".into(),
            title: "Disconnect cleanup".into(),
            detail: None,
        })));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));
        assert!(state.pending_confirm.is_none());
    }

    #[test]
    fn profile_changes_apply_to_new_connections_and_wake_sessions() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("auth.json");
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));
        let prefs = DriverPrefs::from_options(&state.base_opts);
        let original = prefs.wake_session_options(&state.base_opts);
        let accounts = state
            .base_opts
            .accounts
            .edit_at(&path, auth::AccountEdit::Add("Studio".into()))?;
        state.diagnostics.show_details = true;
        state.apply_bar_event(BarEvent::AccountsChanged(Ok(accounts.clone())));
        assert_eq!(state.auth_status, AuthStatus::Unknown);
        assert!(!state.diagnostics.show_details);
        assert_eq!(state.session_options(None).accounts, accounts);
        assert_eq!(
            prefs.wake_session_options(&state.base_opts).accounts,
            accounts
        );
        assert_eq!(original.accounts.label(), "Default");
        state.apply_bar_event(BarEvent::AccountsChanged(Err("save failed".into())));
        assert_eq!(state.session_options(None).accounts, accounts);
        Ok(())
    }

    #[test]
    fn reload_accounts_recovers_when_cli_override_profile_is_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("auth.json");
        let work =
            auth::Accounts::default().edit_at(&path, auth::AccountEdit::Add("Work".into()))?;
        let _empty = work.edit_at(&path, auth::AccountEdit::RemoveCurrent)?;

        let mut requested = Some("Work".to_owned());
        let (next, err) = reload_accounts_with(&mut requested, |name| {
            auth::Accounts::load_at(Some(&path), name, false)
        });
        assert_eq!(requested, None);
        assert_eq!(next, Some(auth::Accounts::default()));
        assert!(err.as_deref().is_some_and(|e| e.contains("Work")));

        // If the underlying store itself is unreadable, keep the override intact and report error.
        let mut corrupt_requested = Some("Work".to_owned());
        std::fs::write(&path, "{not valid json")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        }
        let (next, err) = reload_accounts_with(&mut corrupt_requested, |name| {
            auth::Accounts::load_at(Some(&path), name, false)
        });
        assert_eq!(corrupt_requested.as_deref(), Some("Work"));
        assert_eq!(next, None);
        assert!(
            err.as_deref()
                .is_some_and(|e| e.contains("Invalid Freefall auth file"))
        );
        Ok(())
    }

    #[test]
    fn bar_auth_status_and_in_bar_sign_in_state_transitions() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar", "--no-mic"]));
        assert_eq!(state.auth_status, AuthStatus::Unknown);
        assert!(!state.needs_sign_in());
        assert_eq!(state.sign_in, SignInUiState::Idle);

        // Background auth check reports signed out.
        state.apply_bar_event(BarEvent::AuthStatus(AuthStatus::SignedOut { reason: None }));
        assert!(state.needs_sign_in());
        assert_eq!(state.status_line, "Sign in with ChatGPT to connect");

        // Submitting a prompt while signed out keeps the draft and starts sign-in.
        state.prompt_draft = "Highlight the Save button".into();
        assert_eq!(
            state.submit_prompt(),
            Some(BarAction::StartSignIn(SignInMethod::Auto))
        );
        assert_eq!(state.prompt_draft, "Highlight the Save button");
        assert_eq!(state.sign_in, SignInUiState::Starting);
        assert!(state.sign_in.is_in_progress());

        // Browser pending -> clicking primary button cancels sign-in.
        state.apply_bar_event(BarEvent::SignInProgress(SignInProgress::BrowserPending {
            auth_url: "https://auth.openai.com/oauth/authorize?state=abc".into(),
        }));
        assert!(matches!(
            state.sign_in,
            SignInUiState::BrowserPending { .. }
        ));
        assert_eq!(state.session_action(), Some(BarAction::CancelSignIn));
        assert_eq!(state.sign_in, SignInUiState::Idle);

        // Primary button starts sign-in again, then transitions to device code and succeeds.
        assert_eq!(
            state.session_action(),
            Some(BarAction::StartSignIn(SignInMethod::Auto))
        );
        state.apply_bar_event(BarEvent::SignInProgress(SignInProgress::DeviceCode {
            user_code: "ABCD-1234".into(),
            verification_url: "https://auth.openai.com/codex/device".into(),
        }));
        assert!(state.status_line.contains("ABCD-1234"));
        state.apply_bar_event(BarEvent::SignInProgress(SignInProgress::Exchanging));
        assert_eq!(state.sign_in, SignInUiState::Exchanging);

        let summary = AccountSummary {
            source: AuthSource::FreefallAuth(PathBuf::from("/tmp/freefall/auth.json")),
            email: Some("dev@example.com".into()),
            plan: Some("pro".into()),
            account_id: Some("acct_1".into()),
            can_sign_out: true,
            needs_refresh: false,
            expired: false,
        };
        state.apply_bar_event(BarEvent::SignInSucceeded(summary.clone()));
        assert_eq!(state.sign_in, SignInUiState::Idle);
        assert!(!state.needs_sign_in());
        assert_eq!(state.auth_status, AuthStatus::SignedIn(summary));
        assert!(state.status_line.contains("ChatGPT Pro · dev@example.com"));

        // Now submitting the preserved prompt connects normally.
        assert!(matches!(
            state.submit_prompt(),
            Some(BarAction::Connect {
                prompt: Some(ref text),
                ..
            }) if text == "Highlight the Save button"
        ));
        assert!(state.prompt_draft.is_empty());
    }

    #[test]
    fn bar_auth_handles_errors_expired_tokens_and_sign_out() {
        let mut state = BarState::new(Options::parse_from(["freefall", "--bar"]));

        // Sign-in failure surfaces an inline error and can be dismissed.
        state.apply_bar_event(BarEvent::SignInFailed("network unreachable".into()));
        assert_eq!(
            state.sign_in,
            SignInUiState::Error("network unreachable".into())
        );
        assert!(state.sign_in.is_visible());
        assert!(!state.sign_in.is_in_progress());
        assert!(matches!(state.status_tone, Tone::Error));
        assert_eq!(state.cancel_sign_in(), None);
        assert_eq!(state.sign_in, SignInUiState::Idle);

        // Refreshable token is still ready to connect.
        state.apply_bar_event(BarEvent::AuthStatus(AuthStatus::SignedIn(AccountSummary {
            source: AuthSource::FreefallAuth(PathBuf::from("/tmp/auth.json")),
            email: Some("user@example.com".into()),
            plan: None,
            account_id: None,
            can_sign_out: true,
            needs_refresh: true,
            expired: false,
        })));
        assert!(!state.needs_sign_in());

        // Expired token without refresh triggers re-sign-in.
        state.apply_bar_event(BarEvent::AuthStatus(AuthStatus::SignedIn(AccountSummary {
            source: AuthSource::AuthFile(PathBuf::from("/tmp/codex/auth.json")),
            email: Some("old@example.com".into()),
            plan: None,
            account_id: Some("acct_old".into()),
            can_sign_out: false,
            needs_refresh: false,
            expired: true,
        })));
        assert!(state.needs_sign_in());

        // Sign-out dispatches SignOut action and clears local state cleanly.
        assert_eq!(state.sign_out(), BarAction::SignOut);
        assert_eq!(state.status_line, "Signing out…");
        state.apply_bar_event(BarEvent::AuthStatus(AuthStatus::SignedOut { reason: None }));
        assert!(state.needs_sign_in());
        assert_eq!(state.status_line, "Sign in with ChatGPT to connect");
    }

    #[test]
    fn tray_commands_activate_and_close_to_tray_behavior() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from(["freefall", "--mode", "sandbox", "--bar"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);

        // Close-to-tray defaults to off, so closing quits even with a tray host.
        assert!(!state.close_to_tray);
        assert_eq!(state.close_behavior(true), CloseBehavior::Quit);
        assert_eq!(state.close_behavior(false), CloseBehavior::Quit);

        // Enabling close_to_tray in Settings persists to config.toml and updates BarState.
        state.settings.close_to_tray = true;
        let saved = state.settings.save_now().expect("save close_to_tray");
        assert_eq!(saved.close_to_tray, Some(true));
        state.apply_saved_config(&saved);
        assert!(state.close_to_tray);

        // Close-to-tray hides ONLY when a tray host is available; otherwise quits safely.
        assert_eq!(state.close_behavior(true), CloseBehavior::HideToTray);
        assert_eq!(state.close_behavior(false), CloseBehavior::Quit);

        // Tray ToggleVisible hides a visible bar and shows+focuses a hidden bar.
        assert!(state.bar_visible);
        let hide = state.handle_tray_command(TrayCommand::ToggleVisible);
        assert_eq!(hide.visibility, Some(false));
        assert!(!hide.focus);
        assert!(!state.bar_visible);

        // Single-instance activation unhides and focuses the existing bar.
        let activate = state.handle_activate();
        assert_eq!(activate.visibility, Some(true));
        assert!(activate.focus);
        assert!(state.bar_visible);

        // Explicit HideBar / ShowBar commands.
        assert_eq!(
            state.handle_tray_command(TrayCommand::HideBar).visibility,
            Some(false)
        );
        assert!(!state.bar_visible);
        let show = state.handle_tray_command(TrayCommand::ShowBar);
        assert_eq!(show.visibility, Some(true));
        assert!(show.focus);
        assert!(state.bar_visible);

        // Tray ToggleSession connects when disconnected and stops when active.
        let connect = state.handle_tray_command(TrayCommand::ToggleSession);
        assert!(matches!(connect.action, Some(BarAction::Connect { .. })));
        assert_eq!(state.connection, ConnectionState::Connecting);
        let stop = state.handle_tray_command(TrayCommand::ToggleSession);
        assert_eq!(stop.action, Some(BarAction::Disconnect));
        assert_eq!(state.connection, ConnectionState::Disconnected);

        // Tray ToggleWakeWord toggles wake-word listening on and off.
        let wake_on = state.handle_tray_command(TrayCommand::ToggleWakeWord);
        assert_eq!(wake_on.action, Some(BarAction::SetWakeWord(true)));
        assert!(state.wake_word);
        let wake_off = state.handle_tray_command(TrayCommand::ToggleWakeWord);
        assert_eq!(wake_off.action, Some(BarAction::SetWakeWord(false)));
        assert!(!state.wake_word);

        // Tray Quit always quits regardless of close_to_tray.
        let quit = state.handle_tray_command(TrayCommand::Quit);
        assert!(quit.quit);
        assert_eq!(quit.action, Some(BarAction::Shutdown));
        Ok(())
    }

    #[test]
    fn bar_input_only_emits_while_connected_and_is_throttled() {
        let t0 = Instant::now();
        let mut last = None;

        assert!(!should_emit_bar_input(
            ConnectionState::Connected,
            None,
            &mut last,
            t0
        ));
        assert!(!should_emit_bar_input(
            ConnectionState::Disconnected,
            Some(180),
            &mut last,
            t0
        ));
        assert!(!should_emit_bar_input(
            ConnectionState::Connecting,
            Some(180),
            &mut last,
            t0
        ));
        assert!(should_emit_bar_input(
            ConnectionState::Connected,
            Some(180),
            &mut last,
            t0
        ));
        assert!(!should_emit_bar_input(
            ConnectionState::Connected,
            Some(180),
            &mut last,
            t0 + Duration::from_millis(100)
        ));
        assert!(should_emit_bar_input(
            ConnectionState::Connected,
            Some(180),
            &mut last,
            t0 + BAR_INPUT_THROTTLE
        ));
    }

    #[test]
    fn idle_timeout_status_remains_visible_after_disconnect() {
        let opts = Options::parse_from(["freefall", "--bar", "--idle-timeout", "180"]);
        let mut state = BarState::new(opts);
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_event(SessionEvent::Status {
            text: "Disconnected after 180s of inactivity".into(),
            tone: Tone::Info,
        });
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));

        assert_eq!(state.connection, ConnectionState::Disconnected);
        assert_eq!(state.status_line, "Disconnected after 180s of inactivity");
        assert!(
            state
                .logs
                .iter()
                .any(|entry| entry.text == "Disconnected after 180s of inactivity")
        );
    }

    #[test]
    fn eframe_manifest_enables_cross_platform_clipboard() {
        let manifest: toml::Value =
            toml::from_str(include_str!("../Cargo.toml")).expect("parse Cargo.toml");
        let features = manifest["dependencies"]["eframe"]["features"]
            .as_array()
            .expect("dependencies.eframe.features array");
        assert!(
            features
                .iter()
                .any(|feature| feature.as_str() == Some("clipboard")),
            "eframe must enable the `clipboard` feature across desktop targets so copy/paste uses the OS clipboard"
        );
    }

    fn test_bar_app(
        ctx: &egui::Context,
        opts: Options,
    ) -> (BarApp, mpsc::UnboundedReceiver<BarAction>) {
        let logo = ctx.load_texture(
            "wordmark",
            load_wordmark(BarTheme::Dark).expect("load dark wordmark"),
            Default::default(),
        );
        let mark = ctx.load_texture(
            "mark",
            load_png(brand::ICON).expect("load icon"),
            Default::default(),
        );
        let (tx, actions) = mpsc::unbounded_channel();
        let app = BarApp::new(
            opts,
            logo.clone(),
            logo,
            mark,
            tx,
            mpsc::unbounded_channel().1,
            Arc::default(),
            None,
            None,
            TrayHandle::disabled(),
        );
        (app, actions)
    }

    #[test]
    fn prompt_input_pastes_unicode_multiline_without_submitting_and_copies_back() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let ctx = egui::Context::default();
        let (mut app, mut actions) = test_bar_app(&ctx, opts);
        configure_visuals(&ctx, &app.palette);
        app.state.connection = ConnectionState::Connected;
        while actions.try_recv().is_ok() {}

        let run_prompt = |app: &mut BarApp, events: Vec<egui::Event>, request_focus: bool| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(420.0, 80.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let resp = app.prompt_field(ui, "Ask Skydive…", false);
                if request_focus {
                    resp.request_focus();
                }
            });
            output.textures_delta.clear();
            output
        };

        // Focus the prompt input.
        run_prompt(&mut app, vec![], true);

        // Paste Unicode multiline text (as normalized by egui-winit from the OS clipboard).
        run_prompt(
            &mut app,
            vec![egui::Event::Paste(
                "你好 👋\nsecond line\nthird line".into(),
            )],
            false,
        );
        assert_eq!(app.state.prompt_draft, "你好 👋 second line third line");
        assert!(
            actions.try_recv().is_err(),
            "pasting multiline text must not submit the prompt draft"
        );

        // Select all and copy back to the OS clipboard via egui's OutputCommand::CopyText.
        let copy_output = run_prompt(
            &mut app,
            vec![
                egui::Event::Key {
                    key: Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                },
                egui::Event::Copy,
            ],
            false,
        );
        assert!(
            copy_output
                .platform_output
                .commands
                .contains(&egui::OutputCommand::CopyText(
                    "你好 👋 second line third line".into()
                )),
            "copying from the prompt must emit OutputCommand::CopyText"
        );

        // Pressing Enter submits the pasted draft as a single prompt and clears it.
        run_prompt(
            &mut app,
            vec![egui::Event::Key {
                key: Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            false,
        );
        assert_eq!(
            actions.try_recv().ok(),
            Some(BarAction::SendText("你好 👋 second line third line".into()))
        );
        assert!(app.state.prompt_draft.is_empty());
        Ok(())
    }

    #[test]
    fn update_state_machine_handles_availability_dismiss_session_guard_and_tray() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "")?;
        let mut opts = Options::parse_from([
            "freefall",
            "--bar",
            "--config",
            config_path.to_str().unwrap(),
        ]);
        opts.load_session_config()?;
        let mut state = BarState::new(opts);

        assert!(state.settings.auto_update);
        assert!(!state.tray_state().update_available);
        assert!(!state.update.show_banner());

        // Disabling auto_update persists cleanly to config.toml.
        state.settings.auto_update = false;
        let saved = state.settings.save_now().expect("save auto_update");
        assert_eq!(saved.auto_update, Some(false));
        let _ = state.apply_saved_config(&saved);
        assert!(!state.base_opts.auto_update());

        // Tray CheckForUpdates focuses the bar and requests a manual update check.
        let tray_check = state.handle_tray_command(TrayCommand::CheckForUpdates);
        assert_eq!(tray_check.visibility, Some(true));
        assert!(tray_check.focus);
        assert_eq!(
            tray_check.action,
            Some(BarAction::CheckForUpdates { manual: true })
        );
        assert_eq!(state.update, UpdateUiState::Checking { manual: true });

        let release = ReleaseInfo {
            tag: "v0.13.0".into(),
            version: update::Version::parse("0.13.0")?,
            html_url: "https://github.com/colonelpanic8/freefall/releases/tag/v0.13.0".into(),
            notes: "Windows auto-update".into(),
            checksums_url: Some(
                "https://github.com/colonelpanic8/freefall/releases/download/v0.13.0/SHA256SUMS"
                    .into(),
            ),
            asset: Some(update::UpdateAsset {
                name: "Freefall-0.13.0-x86_64-setup.exe".into(),
                download_url: "https://github.com/colonelpanic8/freefall/releases/download/v0.13.0/Freefall-0.13.0-x86_64-setup.exe".into(),
                size: Some(1024),
            }),
        };
        let kind = InstallKind::WindowsInstaller {
            install_dir: PathBuf::from(r"C:\Users\test\AppData\Local\Programs\Freefall"),
            per_machine: false,
        };

        assert!(
            state
                .apply_bar_event(BarEvent::UpdateCheckResult {
                    manual: false,
                    result: Ok(UpdateCheckOutcome::Available {
                        current: update::Version::parse("0.12.9")?,
                        release: release.clone(),
                        install_kind: kind.clone(),
                    }),
                })
                .is_none()
        );
        assert!(state.update.show_banner());
        assert!(state.tray_state().update_available);

        // Dismiss hides the banner, and a later background check for the same tag stays dismissed.
        state.update.dismiss();
        assert!(!state.update.show_banner());
        assert!(state.tray_state().update_available);
        assert!(
            state
                .apply_bar_event(BarEvent::UpdateCheckResult {
                    manual: false,
                    result: Ok(UpdateCheckOutcome::Available {
                        current: update::Version::parse("0.12.9")?,
                        release: release.clone(),
                        install_kind: kind.clone(),
                    }),
                })
                .is_none()
        );
        assert!(!state.update.show_banner());

        // Clicking Update available… in the tray re-shows the banner without re-fetching.
        let tray_show = state.handle_tray_command(TrayCommand::CheckForUpdates);
        assert_eq!(tray_show.action, None);
        assert!(state.update.show_banner());

        // Active session blocks starting an update install.
        state.connection = ConnectionState::Connected;
        assert_eq!(state.start_update_install(), None);

        // Once disconnected, install transitions to Downloading and dispatches InstallUpdate.
        state.connection = ConnectionState::Disconnected;
        assert_eq!(
            state.start_update_install(),
            Some(BarAction::InstallUpdate {
                release: Box::new(release),
                install_kind: kind,
            })
        );
        assert!(matches!(state.update, UpdateUiState::Downloading { .. }));

        // Progress and ready-to-exit trigger clean bar shutdown.
        state.apply_bar_event(BarEvent::UpdateProgress(UpdateProgress::Downloading {
            downloaded: 512,
            total: Some(1024),
        }));
        state.apply_bar_event(BarEvent::UpdateProgress(UpdateProgress::Verifying));
        assert!(matches!(state.update, UpdateUiState::Verifying { .. }));

        let exit = state
            .apply_bar_event(BarEvent::UpdateReadyToExit {
                tag: "v0.13.0".into(),
            })
            .expect("ready-to-exit should request shutdown");
        assert!(exit.quit);
        assert_eq!(exit.action, Some(BarAction::Shutdown));
        Ok(())
    }

    #[test]
    fn prompt_selected_text_stays_opaque() {
        for theme in ["light", "dark"] {
            let opts = Options::parse_from(["freefall", "--bar", "--bar-theme", theme]);
            let ctx = egui::Context::default();
            let (mut app, _rx) = test_bar_app(&ctx, opts);
            configure_visuals(&ctx, &app.palette);
            app.state.expanded = true;
            app.state.prompt_draft = "Highlight the Save button".into();

            let run = |app: &mut BarApp, events: Vec<egui::Event>, focus: bool| {
                let mut out = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            Pos2::ZERO,
                            Vec2::new(420.0, 80.0),
                        )),
                        focused: true,
                        events,
                        ..Default::default()
                    },
                    |ui| {
                        let resp = app.prompt_field(ui, "Ask Skydive…", false);
                        if focus {
                            resp.request_focus();
                        }
                    },
                );
                out.textures_delta.clear();
                out
            };

            // Pass 1: focus the prompt. Pass 2: select all text.
            run(&mut app, vec![], true);
            let selected = run(
                &mut app,
                vec![egui::Event::Key {
                    key: Key::A,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::COMMAND,
                }],
                false,
            );
            let mut glyph_vertices = 0usize;
            let mut selection_quads = 0usize;
            let sel_bg = ctx.global_style().visuals.selection.bg_fill;
            for clipped in &selected.shapes {
                if let egui::Shape::Text(text) = &clipped.shape {
                    for row in &text.galley.rows {
                        if row
                            .row
                            .visuals
                            .mesh
                            .vertices
                            .iter()
                            .any(|v| v.color == sel_bg)
                        {
                            selection_quads += 1;
                        }
                        for glyph in &row.row.glyphs {
                            let vi = glyph.first_vertex as usize;
                            let color = row.row.visuals.mesh.vertices[vi].color;
                            assert!(
                                color.a() > 0,
                                "selected prompt text in {theme} theme must not render transparent"
                            );
                            glyph_vertices += 1;
                        }
                    }
                }
            }
            assert!(
                selection_quads > 0,
                "expected active selection background in {theme} theme"
            );
            assert!(
                glyph_vertices > 0,
                "expected painted glyph vertices for selected prompt text in {theme} theme"
            );
        }
    }

    #[test]
    fn settings_general_fits_within_narrow_bar_width() {
        let opts = Options::parse_from(["freefall", "--bar", "--mode", "sandbox"]);
        let ctx = egui::Context::default();
        let (mut app, _rx) = test_bar_app(&ctx, opts);
        configure_visuals(&ctx, &app.palette);
        crate::fonts::install(&ctx);
        app.state.expanded = true;
        app.state.pane = Some(BarPane::Settings);
        app.state.settings.tab = SettingsTab::General;

        // Inner width available to Settings rows inside a 624px Sandbox/Android bar
        // (panel horizontal margins 28px + settings frame margins 4px).
        let inner_width = expanded_bar_width(Mode::Sandbox) - 32.0;
        let mut rows_width = 0.0f32;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(inner_width, 600.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::CentralPanel::default()
                    .frame(Frame::NONE)
                    .show(ui, |ui| {
                        let resp = ui.scope(|ui| {
                            ui.spacing_mut().item_spacing = Vec2::new(8.0, 10.0);
                            let p = app.palette;
                            let mut save_immediate = false;
                            let mut mark_debounced = false;
                            let mut trigger_refresh_monitors = false;
                            app.settings_general_tab(
                                ui,
                                &p,
                                &mut save_immediate,
                                &mut mark_debounced,
                                &mut trigger_refresh_monitors,
                            );
                        });
                        rows_width = resp.response.rect.width();
                    });
            },
        );
        out.textures_delta.clear();
        assert!(
            rows_width <= inner_width + 1.0,
            "narrow Settings rows width {rows_width} overflowed bar inner width {inner_width}"
        );
    }

    #[test]
    fn fit_size_retries_on_compositor_mismatch_up_to_limit() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let ctx = egui::Context::default();
        let (mut app, _rx) = test_bar_app(&ctx, opts);
        let target = Vec2::new(752.0, 180.0);
        let stale = Vec2::new(BAR_WIDTH_COMPACT, BAR_HEIGHT_INITIAL);
        let run_fit = |app: &mut BarApp, actual: Vec2, at: Instant| {
            let mut input = egui::RawInput::default();
            input
                .viewports
                .entry(egui::ViewportId::ROOT)
                .or_default()
                .inner_rect = Some(egui::Rect::from_min_size(Pos2::ZERO, actual));
            let mut out = ctx.run_ui(input, |_| {
                app.fit_size_at(&ctx, target.x, target.y, at);
            });
            out.textures_delta.clear();
            let vp = out.viewport_output.get(&egui::ViewportId::ROOT);
            let sent =
                vp.is_some_and(|vp| vp.commands.contains(&ViewportCommand::InnerSize(target)));
            let delay = vp.map(|vp| vp.repaint_delay).unwrap_or(Duration::MAX);
            (sent, delay)
        };

        let t0 = Instant::now();
        // Initial size change sends InnerSize immediately.
        assert!(run_fit(&mut app, stale, t0).0);
        assert_eq!(app.resize_retries, 0);

        // Before RESIZE_RETRY_DELAY elapses, no duplicate resize is sent. The first follow-up
        // frame drains the viewport command's immediate repaint; the next frame's repaint_delay
        // reflects only the remaining time before the retry deadline.
        assert!(!run_fit(&mut app, stale, t0 + Duration::from_millis(50)).0);
        let (sent, delay) = run_fit(&mut app, stale, t0 + Duration::from_millis(80));
        assert!(!sent);
        assert_eq!(
            delay,
            RESIZE_RETRY_DELAY - Duration::from_millis(80),
            "expected repaint delay to match remaining 120ms, got {delay:?}"
        );
        assert_eq!(app.resize_retries, 0);

        // Retries fire up to MAX_RESIZE_RETRIES times while the compositor disagrees.
        for attempt in 1..=MAX_RESIZE_RETRIES {
            let ts = t0 + RESIZE_RETRY_DELAY * u32::from(attempt);
            assert!(run_fit(&mut app, stale, ts).0);
            assert_eq!(app.resize_retries, attempt);
        }

        // Once the cap is reached, stop retrying.
        assert!(
            !run_fit(
                &mut app,
                stale,
                t0 + RESIZE_RETRY_DELAY * (u32::from(MAX_RESIZE_RETRIES) + 1)
            )
            .0
        );

        // When the compositor catches up, retry counter resets cleanly.
        assert!(
            !run_fit(
                &mut app,
                target,
                t0 + RESIZE_RETRY_DELAY * (u32::from(MAX_RESIZE_RETRIES) + 2)
            )
            .0
        );
        assert_eq!(app.resize_retries, 0);
    }

    #[test]
    fn mic_smoother_stays_idle_during_wake_standby_with_mic_off() {
        let opts = Options::parse_from(["freefall", "--bar", "--no-mic"]);
        let ctx = egui::Context::default();
        let (mut app, _rx) = test_bar_app(&ctx, opts);
        let t0 = Instant::now();
        app.state.wake_word = true;
        app.state.wake_ready = true;
        app.state.mic_level = 0.6;
        // Wake-word standby with mic off for the next session draws no wave and must not animate.
        assert!(app.state.mic_listening());
        assert!(!app.state.mic_on());
        assert!(!app.step_mic_smoother(t0));

        // Turning mic on while wake-word is listening animates the wave.
        app.state.mic = true;
        assert!(app.step_mic_smoother(t0 + Duration::from_millis(33)));

        // During a live session, muting resets animation and unmuting resumes it.
        app.state.connection = ConnectionState::Connected;
        app.state.live_mic = Some(false);
        assert!(!app.step_mic_smoother(t0 + Duration::from_millis(66)));
        app.state.live_mic = Some(true);
        assert!(app.step_mic_smoother(t0 + Duration::from_millis(99)));
    }

    #[test]
    fn voice_bar_never_hides_pending_actions_or_drafts() {
        let ctx = egui::Context::default();
        let (mut app, _rx) = test_bar_app(&ctx, Options::parse_from(["freefall", "--bar"]));
        app.state.live_mic = Some(true);
        app.state.connection = ConnectionState::Connected;
        assert_eq!(app.target_bar_width(), glass::VOICE_WIDTH);
        app.state.pending_confirm = Some(ConfirmRequest {
            command_id: "approval".into(),
            title: "Proceed?".into(),
            detail: None,
        });
        assert_eq!(app.target_bar_width(), BAR_WIDTH_COLLAPSED);
        app.state.pending_confirm = None;
        app.state.prompt_draft = "Keep this draft".into();
        assert_eq!(app.target_bar_width(), BAR_WIDTH_COLLAPSED);
        app.state.prompt_draft.clear();
        app.state.status_line = "Connection interrupted".into();
        app.state.status_tone = Tone::Warning;
        assert_eq!(app.target_bar_width(), BAR_WIDTH_COLLAPSED);
        app.state.status_line.clear();
        assert!(app.voice_capsule());
        app.state.live_mic = Some(false);
        assert!(!app.voice_capsule());
    }

    #[test]
    fn listening_label_opens_a_working_prompt_and_stop_remains_available() {
        use eframe::App;
        let ctx = egui::Context::default();
        let (mut app, mut actions) = test_bar_app(&ctx, Options::parse_from(["freefall", "--bar"]));
        while actions.try_recv().is_ok() {}
        app.state.live_mic = Some(true);
        app.state.connection = ConnectionState::Connected;
        let render = |app: &mut BarApp, events| {
            let width = app.target_bar_width();
            let raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    Pos2::ZERO,
                    Vec2::new(width, BAR_HEIGHT_INITIAL),
                )),
                focused: true,
                events,
                ..Default::default()
            };
            let mut frame = ctx.run_ui(raw, |ui| app.ui(ui, &mut eframe::Frame::_new_kittest()));
            frame.textures_delta.clear();
        };
        let click = |app: &mut BarApp, pos| {
            render(app, vec![egui::Event::PointerMoved(pos)]);
            for pressed in [true, false] {
                render(
                    app,
                    vec![egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    }],
                );
            }
        };
        render(&mut app, vec![]);
        click(&mut app, Pos2::new(85., 32.));
        assert!(app.prompt_open);
        render(&mut app, vec![]);
        render(&mut app, vec![egui::Event::Text("Follow up".into())]);
        assert_eq!(app.state.prompt_draft, "Follow up");
        click(&mut app, Pos2::new(BAR_WIDTH_COLLAPSED - 34., 32.));
        assert!(matches!(actions.try_recv(), Ok(BarAction::Disconnect)));
        assert_eq!(app.state.connection, ConnectionState::Disconnected);
    }

    #[test]
    fn collapsed_prompt_fits_hint_in_all_states() {
        let ctx = egui::Context::default();
        crate::fonts::install(&ctx);
        let hint = "Ask Skydive…";
        let hint_width = ctx.fonts_mut(|f| {
            f.layout_no_wrap(hint.to_owned(), FontId::proportional(15.), Color32::WHITE)
                .size()
                .x
        });

        type Setup = fn(&mut BarApp);
        let cases: [(&str, Setup); 3] = [
            ("idle", |app| {
                app.state.auth_status = AuthStatus::SignedIn(AccountSummary {
                    source: AuthSource::FreefallAuth(PathBuf::from("/tmp/auth.json")),
                    email: Some("ivan@example.com".into()),
                    plan: Some("pro".into()),
                    account_id: Some("acct_1".into()),
                    can_sign_out: true,
                    needs_refresh: false,
                    expired: false,
                });
            }),
            ("live_with_eye", |app| {
                app.state.live_mic = Some(false);
                app.state.auth_status = AuthStatus::SignedIn(AccountSummary {
                    source: AuthSource::FreefallAuth(PathBuf::from("/tmp/auth.json")),
                    email: Some("ivan@example.com".into()),
                    plan: Some("pro".into()),
                    account_id: Some("acct_1".into()),
                    can_sign_out: true,
                    needs_refresh: false,
                    expired: false,
                });
                app.state.connection = ConnectionState::Connected;
                app.state.live_overlay = Some(true);
            }),
            ("signed_out", |app| {
                app.state.auth_status = AuthStatus::SignedOut { reason: None };
            }),
        ];

        let now = Instant::now();
        for (name, setup) in cases {
            let opts = Options::parse_from(["freefall", "--bar", "--bar-theme", "dark"]);
            let (mut app, _rx) = test_bar_app(&ctx, opts);
            configure_visuals(&ctx, &app.palette);
            setup(&mut app);
            let width = app.target_bar_width();
            let mut prompt_text_width = 0.0f32;
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        Pos2::ZERO,
                        Vec2::new(width, 64.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let frame = Frame::new()
                        .outer_margin(Margin::same(glass::GUTTER))
                        .inner_margin(Margin::symmetric(11, 9));
                    egui::CentralPanel::default().frame(frame).show(ui, |ui| {
                        app.collapsed_ui(ui, &ctx, now);
                    });
                },
            );
            for clipped in &out.shapes {
                if let egui::Shape::Text(text) = &clipped.shape
                    && text.galley.job.text == hint
                {
                    let inner = clipped.clip_rect.width();
                    prompt_text_width = prompt_text_width.max(inner);
                }
            }
            out.textures_delta.clear();
            assert!(
                prompt_text_width >= hint_width,
                "collapsed prompt in {name} state ({width}px) only left {prompt_text_width}px for hint ({hint_width}px)"
            );
        }
    }

    #[test]
    fn task_memory_setting_saves_to_config_and_respects_cli_override() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let path = opts.save_config_path()?;
        let mut state = BarState::new(opts);
        assert!(!state.base_opts.task_memory_enabled());

        state.settings.task_memory = true;
        let saved = state.settings.save_now().expect("save task_memory");
        let action = state.apply_saved_config(&saved);
        assert!(matches!(action, BarAction::ApplyConfig(_)));
        assert!(state.base_opts.task_memory_enabled());
        assert!(state.session_options(None).task_memory_enabled());
        let reloaded = ConfigFile::load_from_path(&path)?;
        assert_eq!(reloaded.task_memory, Some(true));

        let mut overridden =
            Options::parse_from(["freefall", "--bar", "--mode", "linux", "--no-task-memory"]);
        overridden.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(overridden);
        assert!(state.settings.task_memory);
        assert!(!state.base_opts.task_memory_enabled());
        assert!(!state.session_options(None).task_memory_enabled());
        state.settings.fps = 12.0;
        let saved = state.settings.save_now().expect("save other setting");
        let _ = state.apply_saved_config(&saved);
        assert!(!state.session_options(None).task_memory_enabled());
        assert_eq!(ConfigFile::load_from_path(&path)?.task_memory, Some(true));

        let mut ios = Options::parse_from(["freefall", "--bar", "--mode", "ios"]);
        ios.load_session_config_in(Some(dir.path()))?;
        let ios_state = BarState::new(ios);
        assert!(!ios_state.base_opts.task_memory_enabled());
        assert!(!ios_state.session_options(None).task_memory_enabled());
        Ok(())
    }

    #[test]
    fn ios_bar_views_persist_settings_and_gate_overlay_controls() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("freefall").join("config.toml");

        let mut opts = Options::parse_from(["freefall", "--bar", "--mode", "ios", "--no-mic"]);
        opts.load_session_config_in(Some(dir.path()))?;
        let mut state = BarState::new(opts);
        assert!(state.overlay);
        assert_eq!(state.settings.ios_view, IosView::Window);
        assert!(!state.can_test_overlay());

        // Switching Phone replies to text saves config.toml and updates session options.
        state.settings.ios_view = IosView::Text;
        let saved = state.settings.save_now().expect("save ios_view = text");
        assert_eq!(saved.ios_view, Some(IosView::Text));
        state.apply_saved_config(&saved);
        assert!(state.session_options(None).ios_text_only());
        assert_eq!(
            ConfigFile::load_from_path(&config_path)?.ios_view,
            Some(IosView::Text)
        );

        // Text-only sessions keep LiveOverlay absent and forward replies to status and logs.
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_bar_event(BarEvent::LiveOverlay(None));
        assert!(!state.can_test_overlay());
        assert_eq!(state.toggle_overlay_visibility(), None);
        state.apply_event(SessionEvent::Reply("Battery is at 82%.".into()));
        assert_eq!(state.status_line, "Battery is at 82%.");
        assert!(state.logs.iter().any(|e| e.text == "Battery is at 82%."));
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));

        // Switching back to window persists and enables Hide ink + Test overlay when connected.
        state.settings.ios_view = IosView::Window;
        let saved = state.settings.save_now().expect("save ios_view = window");
        assert_eq!(saved.ios_view, Some(IosView::Window));
        state.apply_saved_config(&saved);
        assert!(!state.session_options(None).ios_text_only());
        state.apply_event(SessionEvent::State(ConnectionState::Connected));
        state.apply_bar_event(BarEvent::LiveOverlay(Some(true)));
        assert!(state.can_test_overlay());
        assert_eq!(
            state.toggle_overlay_visibility(),
            Some(BarAction::SetOverlayVisible(false))
        );
        state.apply_event(SessionEvent::State(ConnectionState::Disconnected));

        // Saving bar defaults in iOS mode persists the Overlay toggle (unlike Android).
        state.overlay = false;
        let saved = state.save_bar_defaults().expect("save ios bar defaults");
        assert_eq!(saved.overlay, Some(false));

        // Explicit --ios-view CLI flag keeps precedence over config.toml and is surfaced.
        let mut cli =
            Options::parse_from(["freefall", "--bar", "--mode", "ios", "--ios-view", "text"]);
        cli.load_session_config_in(Some(dir.path()))?;
        assert_eq!(cli.ios_view(), IosView::Text);
        assert!(cli.cli_config_override_flags().contains(&"--ios-view"));
        Ok(())
    }
}
