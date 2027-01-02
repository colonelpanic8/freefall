use std::env;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs;
use std::net::SocketAddrV4;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Result, ensure};
use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::{
    actions::Actions,
    audio_devices::{normalize_device_name, validate_device_name},
    config::{
        ConfigFile, DEFAULT_FPS, DEFAULT_REASONING_EFFORT, PlannerConfig, PlannerMode,
        PlannerTools, ReviewChange, default_config_dir, parse_rtc_http_proxy, resolve_load_path_in,
        resolve_save_path_in,
    },
};

pub const DEFAULT_WAKE_PHRASE: &str = "hey freefall";
pub const DEFAULT_STOP_PHRASE: &str = "stop freefall";
pub const DEFAULT_WAKE_THRESHOLD: f32 = 0.25;

#[derive(Clone, Debug, PartialEq)]
pub struct WakeConfig {
    pub enabled: bool,
    pub start_phrases: Vec<String>,
    pub stop_phrases: Vec<String>,
    pub threshold: f32,
    pub chimes: bool,
    pub model_dir: Option<PathBuf>,
}

impl Default for WakeConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            start_phrases: vec![DEFAULT_WAKE_PHRASE.to_owned()],
            stop_phrases: vec![DEFAULT_STOP_PHRASE.to_owned()],
            threshold: DEFAULT_WAKE_THRESHOLD,
            chimes: true,
            model_dir: None,
        }
    }
}

impl WakeConfig {
    pub fn primary_start_phrase(&self) -> &str {
        self.start_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_WAKE_PHRASE)
    }

    pub fn primary_stop_phrase(&self) -> &str {
        self.stop_phrases
            .first()
            .map(String::as_str)
            .unwrap_or(DEFAULT_STOP_PHRASE)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.threshold.is_finite() && (0.05..=0.95).contains(&self.threshold),
            "Use a wake-word threshold between 0.05 and 0.95"
        );
        ensure!(
            !self.start_phrases.is_empty() && self.start_phrases.len() <= 16,
            "Configure between 1 and 16 wake start phrases"
        );
        ensure!(
            self.stop_phrases.len() <= 16,
            "Configure at most 16 wake stop phrases"
        );
        for phrase in self.start_phrases.iter().chain(&self.stop_phrases) {
            let trimmed = phrase.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.len() <= 120
                    && !trimmed.chars().any(char::is_control),
                "Wake phrases must be non-empty single-line text up to 120 characters"
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Sandbox,
    Linux,
    Windows,
    Android,
    Ios,
    Webos,
}

impl Mode {
    pub fn is_desktop(self) -> bool {
        matches!(self, Self::Linux | Self::Windows)
    }

    pub fn is_mobile(self) -> bool {
        matches!(self, Self::Android | Self::Ios)
    }

    /// True for remote/non-desktop devices (Android, iOS, webOS) where desktop-only
    /// features like local task memory and desktop overlays do not apply.
    pub fn is_remote(self) -> bool {
        matches!(self, Self::Android | Self::Ios | Self::Webos)
    }

    /// True for remote-device targets whose live feed and Skydive ink render in
    /// the floating desktop mirror overlay (e.g. iOS, webOS).
    pub fn uses_mirror_overlay(self) -> bool {
        matches!(self, Self::Ios | Self::Webos)
    }
}

/// Which monitor(s) a desktop session shares (X11, Hyprland, or Umbriel on Linux, or Windows).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Monitors {
    /// The monitor focused when the session starts (primary monitor on Windows).
    #[default]
    Focused,
    /// The primary monitor (Windows; falls back to focused on Linux).
    Primary,
    /// Every active monitor, combined in its physical layout.
    All,
    /// A specific monitor selected by 1-based index, device/output name, or friendly name.
    Select(String),
}

impl Monitors {
    pub fn validate(&self) -> Result<()> {
        if let Self::Select(selector) = self {
            let trimmed = selector.trim();
            ensure!(
                !trimmed.is_empty()
                    && trimmed.chars().count() <= 128
                    && !trimmed.chars().any(char::is_control),
                "Monitor selector must be non-empty single-line text up to 128 characters"
            );
        }
        Ok(())
    }

    pub fn is_primary_or_focused(&self) -> bool {
        matches!(self, Self::Focused | Self::Primary)
    }
}

impl std::fmt::Display for Monitors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Focused => f.write_str("focused"),
            Self::Primary => f.write_str("primary"),
            Self::All => f.write_str("all"),
            Self::Select(name) => f.write_str(name),
        }
    }
}

impl std::str::FromStr for Monitors {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        ensure!(
            !trimmed.is_empty()
                && trimmed.chars().count() <= 128
                && !trimmed.chars().any(char::is_control),
            "Monitor selector must be non-empty single-line text up to 128 characters"
        );
        if trimmed.eq_ignore_ascii_case("focused") {
            Ok(Self::Focused)
        } else if trimmed.eq_ignore_ascii_case("primary") {
            Ok(Self::Primary)
        } else if trimmed.eq_ignore_ascii_case("all") {
            Ok(Self::All)
        } else {
            Ok(Self::Select(trimmed.to_owned()))
        }
    }
}

impl Serialize for Monitors {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Monitors {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    Rust,
    Chrome,
}

/// Where Skydive's drawings and replies appear when controlling an iPhone.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum IosView {
    /// Draw over a live view of the phone in a window on this computer.
    #[default]
    Window,
    /// Show written replies in the bar and terminal, without drawings.
    Text,
}

/// Input transport for GNOME and KDE XDG Desktop Portal sessions.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum PortalInputMode {
    /// Prefer EIS (libei) and reopen the portal session for D-Bus if EIS is unusable.
    #[default]
    Auto,
    /// Require EIS (libei).
    Eis,
    /// Use RemoteDesktop D-Bus Notify* calls without connecting to EIS.
    Dbus,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "lowercase")]
pub enum BarTheme {
    #[default]
    Light,
    Dark,
}

#[derive(Clone, Debug, Parser)]
#[command(
    name = "freefall",
    version,
    about = "A Linux, Windows, and Android WebRTC client for Skydive"
)]
pub struct Options {
    /// Check local tools, display session, and account access without starting a session.
    #[arg(long, visible_alias = "doctor")]
    pub probe: bool,
    /// Sign in with ChatGPT (browser OAuth or device code) and verify credentials without starting a session.
    #[arg(long, conflicts_with_all = ["probe", "demo", "bar", "install_gnome_extension"])]
    pub login: bool,
    /// Use a named Freefall sign-in for this run, or 'default' for the original account.
    #[arg(long, value_name = "NAME")]
    pub account: Option<String>,
    /// Snapshot the selection before starting any session or wake listener.
    #[arg(skip)]
    pub accounts: crate::auth::Accounts,
    /// Check GitHub Releases for a newer Freefall version without installing it.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context", "install_gnome_extension", "update"])]
    pub check_update: bool,
    /// Download, verify (SHA-256), and install the latest Freefall release.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context", "install_gnome_extension", "check_update"])]
    pub update: bool,
    /// Disable automatic background update checks in --bar (overrides config.toml).
    #[arg(long)]
    pub no_auto_update: bool,
    /// Install the optional GNOME Shell click-through overlay extension.
    #[arg(long, conflicts_with_all = ["probe", "login", "demo", "bar", "ui", "interactive", "print_context"])]
    pub install_gnome_extension: bool,
    /// Run an offline click-through ink overlay demo without an account.
    #[arg(long)]
    pub demo: bool,
    /// Launch the native floating bar. Use --transport chrome for a text-only Chromium peer.
    #[arg(long)]
    pub bar: bool,
    /// Color scheme for --bar (defaults to config.toml or light).
    #[arg(long, value_enum, requires = "bar")]
    bar_theme: Option<BarTheme>,
    /// Allow launching another --bar instance alongside an already-running one.
    #[arg(long)]
    pub allow_multiple: bool,
    /// WebRTC peer. Defaults to Rust or Chrome with --ui.
    #[arg(long, value_enum)]
    transport: Option<Transport>,
    /// Carry native WebRTC over ICE-TCP through a loopback HTTP CONNECT proxy, e.g. 127.0.0.1:8080
    /// (overrides FREEFALL_RTC_HTTP_PROXY and config.toml).
    #[arg(long, value_name = "HOST:PORT")]
    rtc_http_proxy: Option<String>,
    /// Send instructions on stdin. /overlay off|on hides/shows ink. /clear erases ink. /quit or EOF disconnects.
    #[arg(long)]
    pub interactive: bool,
    /// Send the default system microphone (Rust: PulseAudio/PipeWire on Linux, WASAPI on Windows).
    /// On by default for native desktop sessions when capture is available.
    #[arg(long, conflicts_with_all = ["audio_input", "no_mic"])]
    mic: bool,
    /// Do not send the microphone (overrides config.toml).
    #[arg(long)]
    no_mic: bool,
    /// Microphone device name or PulseAudio/PipeWire source ID (use "default" for system default).
    #[arg(long, value_name = "DEVICE")]
    mic_device: Option<String>,
    /// Share the default desktop output (PulseAudio/PipeWire on Linux, WASAPI loopback on Windows).
    /// With --mic, use separate tracks or prioritize speech.
    #[cfg_attr(
        any(target_os = "linux", windows),
        arg(long, conflicts_with = "audio_input")
    )]
    #[cfg_attr(not(any(target_os = "linux", windows)), arg(skip))]
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    system_audio: bool,
    /// Send a 48 kHz mono PCM16 WAV once (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_input: Option<PathBuf>,
    /// Record incoming WebRTC audio to a new WAV (Rust).
    #[arg(long, value_name = "WAV")]
    pub audio_output: Option<PathBuf>,
    /// Play incoming WebRTC audio through the default speaker (Rust).
    #[arg(long)]
    play_audio: bool,
    /// Speaker device name or PulseAudio/PipeWire sink ID (use "default" for system default).
    #[arg(long, value_name = "DEVICE")]
    speaker_device: Option<String>,
    /// Read ink labels locally (eSpeak NG on Linux, Windows Speech API on Windows).
    #[arg(long)]
    speak_labels: bool,
    /// Listen locally on the microphone for a wake word (default: "hey freefall") to start
    /// sessions and a stop phrase (default: "stop freefall") to end them hands-free.
    #[arg(long, conflicts_with_all = ["no_wake_word", "audio_input"])]
    wake_word: bool,
    /// Disable always-listening wake-word mode (overrides config.toml / session.json).
    #[arg(long, conflicts_with = "wake_word")]
    no_wake_word: bool,
    /// Spoken phrase(s) that start a session when wake-word mode is active (repeatable).
    #[arg(long, value_name = "PHRASE")]
    wake_phrase: Vec<String>,
    /// Spoken phrase(s) that immediately stop an active session locally (repeatable).
    #[arg(long, value_name = "PHRASE")]
    stop_phrase: Vec<String>,
    /// Detection threshold (0.05..=0.95) for local wake/stop-word spotting (default: 0.25).
    #[arg(long, value_name = "SCORE")]
    wake_threshold: Option<f32>,
    /// Directory containing the offline Zipformer KWS ONNX model files.
    #[arg(long, value_name = "DIR")]
    wake_model_dir: Option<PathBuf>,
    /// Disable local audio chimes when wake-word triggers start, connect, or stop a session.
    #[arg(long)]
    no_wake_chimes: bool,
    /// Capture target.
    #[arg(long, value_enum, default_value = "sandbox")]
    pub mode: Mode,
    /// WebDriverAgent HTTP base URL for --mode ios (default: $FREEFALL_IOS_WDA_URL, ios_wda_url in the config, or http://127.0.0.1:8100).
    #[arg(long, value_name = "URL")]
    pub ios_wda_url: Option<String>,
    /// Optional WebDriverAgent MJPEG stream URL for --mode ios (defaults to port 9100 when --ios-wda-url uses port 8100; pass "off" to force /screenshot).
    #[arg(long, value_name = "URL")]
    pub ios_mjpeg_url: Option<String>,
    /// Start WebDriverAgent and USB port forwards automatically on Linux for --mode ios.
    #[arg(long)]
    pub ios_usb: bool,
    /// Optional WebDriverAgent runner bundle ID for Linux USB auto-start (auto-detected if omitted).
    #[arg(long, value_name = "BUNDLE_ID")]
    pub ios_wda_bundle_id: Option<String>,
    /// Where drawings and replies appear in --mode ios (default: window).
    #[arg(long, value_enum, value_name = "VIEW")]
    ios_view: Option<IosView>,
    /// LG webOS TV IP/host or WebSocket URL for --mode webos (default: $FREEFALL_WEBOS_URL, webos_url in config, or SSDP auto-discovery).
    #[arg(long, value_name = "URL")]
    pub webos_url: Option<String>,
    /// LG webOS SSAP client pairing key for --mode webos (default: $FREEFALL_WEBOS_KEY, webos_key in config, or saved key store).
    #[arg(long, value_name = "KEY")]
    pub webos_key: Option<String>,
    /// Optional MJPEG stream URL for --mode webos (defaults to ssap://tv/executeOneShot when unset or "off").
    #[arg(long, value_name = "URL")]
    pub webos_mjpeg_url: Option<String>,
    /// Disable on-screen LG webOS TV toast notifications for Skydive text1 replies.
    #[arg(long)]
    pub no_webos_toasts: bool,
    /// Selected paired webOS TV ID (set by the control bar dropdown).
    #[arg(skip)]
    pub webos_tv_id: Option<String>,
    /// Internal: show phone frames from stdin.
    #[arg(long, hide = true)]
    pub mirror_window: bool,
    /// Initial instruction. Without options freefall runs a two-click sandbox task.
    #[arg(long)]
    prompt: Option<String>,
    /// Extra session instructions, separate from the initial user message.
    #[arg(long, value_name = "TEXT")]
    context: Option<String>,
    /// Show the session instructions locally without signaling or sending input.
    #[arg(long, conflicts_with_all = ["login", "probe", "demo"])]
    pub print_context: bool,
    /// Share described Hyprland Super shortcuts in session context (default on Hyprland).
    #[arg(long, conflicts_with = "no_hyprland_bindings")]
    hyprland_bindings: bool,
    /// Disable sharing described Hyprland Super shortcuts in session context.
    #[arg(long, conflicts_with = "hyprland_bindings")]
    no_hyprland_bindings: bool,
    /// Portal input transport on GNOME and KDE Wayland (default: auto).
    #[arg(long, value_enum, value_name = "TRANSPORT")]
    portal_input: Option<PortalInputMode>,
    /// List active displays (X11 connectors on Linux, monitors on Windows) and exit without starting a session.
    #[cfg(any(target_os = "linux", windows))]
    #[arg(long)]
    pub list_displays: bool,
    #[cfg(target_os = "linux")]
    #[arg(skip)]
    pub(crate) replies:
        Option<tokio::sync::watch::Sender<crate::x11_overlay::replies::Preferences>>,
    /// Monitors to share on X11, Hyprland, Umbriel, or Windows: `focused`, `primary`, `all`, or a monitor name/index.
    #[arg(long, value_name = "WHICH", visible_alias = "display")]
    monitors: Option<Monitors>,
    /// Read settings from TOML or JSON instead of $XDG_CONFIG_HOME/freefall/config.toml (fallback: session.json).
    #[arg(long, visible_alias = "config", value_name = "FILE")]
    pub session_config: Option<PathBuf>,
    #[arg(skip)]
    pub(crate) actions: Actions,
    #[arg(skip)]
    pub loaded_config: ConfigFile,
    #[arg(skip)]
    pub loaded_config_path: Option<PathBuf>,
    #[arg(skip)]
    config_dir_override: Option<Option<PathBuf>>,
    #[arg(skip)]
    session_mic: Option<bool>,
    #[arg(skip)]
    session_system_audio: Option<bool>,
    #[arg(skip)]
    session_overlay: Option<bool>,
    #[arg(skip)]
    session_hyprland_bindings: Option<bool>,
    #[arg(skip)]
    session_monitors: Option<Monitors>,
    #[arg(skip)]
    session_context: Option<String>,
    /// Send an additional instruction on reaching the second sandbox button.
    #[arg(long, default_value = "")]
    pub steer_on_step2: String,
    /// Model reasoning effort (defaults to config.toml or low).
    #[arg(long, value_parser = ["none", "xlow", "low", "medium", "high", "xhigh"])]
    reasoning_effort: Option<String>,
    /// Screen captures per second, up to 30 (defaults to config.toml or 10).
    #[arg(long)]
    fps: Option<f64>,
    /// Session limit in seconds. Defaults to 35, unlimited with --ui.
    #[arg(long, value_name = "SECONDS")]
    timeout: Option<f64>,
    /// Disconnect after this many seconds of inactivity in --bar (defaults to config.toml or off).
    #[arg(long, requires = "bar", value_name = "SECONDS", value_parser = clap::value_parser!(u32).range(1..))]
    idle_timeout: Option<u32>,
    /// Loopback port for the browser peer. Zero selects an available port.
    #[arg(long, default_value_t = 0)]
    pub port: u16,
    /// Keep the local control page available between sessions.
    #[arg(long)]
    pub ui: bool,
    /// Connect immediately when the control bar or control page opens.
    #[arg(long)]
    auto_connect: bool,
    /// Disable the transparent click-through annotation layer.
    #[arg(long)]
    no_overlay: bool,
    /// Reveal reply text progressively on Wayland layer-shell overlays.
    #[arg(long, conflicts_with = "no_typewriter")]
    typewriter: bool,
    /// Show replies immediately, overriding the typewriter setting.
    #[arg(long, conflicts_with = "typewriter")]
    no_typewriter: bool,
    /// Experimental: save Skydive task records locally and offer them on reconnect.
    #[arg(long, conflicts_with = "no_task_memory")]
    task_memory: bool,
    /// Disable local task memory, overriding config.toml.
    #[arg(long, conflicts_with = "task_memory")]
    no_task_memory: bool,
    /// Delete only this account's local task archive for the chosen mode, then exit.
    #[arg(long, conflicts_with_all = [
        "task_memory", "no_task_memory", "bar", "ui", "probe", "login", "demo", "interactive",
        "update", "check_update", "print_context", "install_gnome_extension", "wake_word", "prompt"
    ])]
    #[cfg_attr(
        any(target_os = "linux", windows),
        arg(conflicts_with = "list_displays")
    )]
    pub reset_task_memory: bool,
    /// Append private session events to a JSONL file.
    #[arg(long, value_name = "FILE")]
    pub trace: Option<PathBuf>,
    /// Send typed goals to a parent Codex model that directs Skydive (metered, audio off by default).
    #[arg(
        long,
        help_heading = "Advanced planning",
        conflicts_with = "no_planner"
    )]
    planner: bool,
    /// Disable the planner, overriding config.toml.
    #[arg(long, help_heading = "Advanced planning")]
    no_planner: bool,
    /// With --planner, wait after each directive (step, default) or work through a queue (continuous).
    #[arg(long, value_enum, help_heading = "Advanced planning")]
    planner_mode: Option<PlannerMode>,
    /// Parent tools. Full runs the local Codex agent with live search and unrestricted shell access without approval.
    #[arg(long, value_enum, help_heading = "Advanced planning")]
    planner_tools: Option<PlannerTools>,
    /// Use local Codex and live search to print a pre-session brief for --prompt, then exit without connecting.
    #[arg(long, help_heading = "Advanced planning", conflicts_with_all = ["bar", "ui", "interactive", "demo", "login", "probe", "print_context", "install_gnome_extension"])]
    pub planner_prepare: bool,
    /// Reference material for the live planner only. Use --context for information shared with Skydive.
    #[arg(long, help_heading = "Advanced planning", value_name = "TEXT")]
    planner_brief: Option<String>,
    /// Vision model for the planner (default: gpt-6.3-astra).
    #[arg(long, help_heading = "Advanced planning", value_name = "MODEL")]
    planner_model: Option<String>,
    /// Reasoning effort for planner turns (default: low). Supported values depend on the model.
    #[arg(long, help_heading = "Advanced planning", value_name = "EFFORT")]
    planner_reasoning_effort: Option<String>,
    /// Codex service tier for planner turns: `fast` for priority processing (more quota), or `default`.
    #[arg(long, help_heading = "Advanced planning", value_name = "TIER")]
    planner_service_tier: Option<String>,
    /// Seconds between routine planner reviews (5..=3600, default: 15).
    #[arg(long, help_heading = "Advanced planning", value_name = "SECONDS")]
    planner_interval: Option<u64>,
    /// Allow Skydive reports to bring the next review forward to 5 seconds (default: true).
    #[arg(long, help_heading = "Advanced planning", value_name = "BOOL")]
    planner_review_on_report: Option<bool>,
    /// Persistent instructions included with every parent turn, separate from Skydive's context.
    #[arg(
        long,
        visible_alias = "planner-meta-prompt",
        help_heading = "Advanced planning",
        value_name = "TEXT"
    )]
    planner_instructions: Option<String>,
}

impl Options {
    fn native_audio_ok(&self) -> bool {
        self.transport() == Transport::Rust && self.audio_input.is_none()
    }

    pub fn planner_enabled(&self) -> bool {
        let enabled = self.planner
            || self
                .loaded_config
                .planner
                .as_ref()
                .is_some_and(|p| p.enabled);
        // The built-in sandbox demo supplies its own implicit prompt.
        let accepts_text = self.bar
            || self.ui
            || self.interactive
            || self.print_context
            || self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty());
        enabled && !self.no_planner && accepts_text
    }

    pub fn planner_config(&self) -> PlannerConfig {
        let mut config = self.loaded_config.planner.clone().unwrap_or_default();
        config.enabled = self.planner_enabled();
        if let Some(mode) = self.planner_mode {
            config.mode = mode;
        }
        if let Some(tools) = self.planner_tools {
            config.tools = tools;
        }
        if let Some(model) = &self.planner_model {
            config.model.clone_from(model);
        }
        if let Some(effort) = &self.planner_reasoning_effort {
            config.reasoning_effort.clone_from(effort);
        }
        if let Some(tier) = &self.planner_service_tier {
            config.service_tier = if tier == "default" {
                String::new()
            } else {
                tier.clone()
            };
        }
        if let Some(interval) = self.planner_interval {
            config.interval_seconds = interval;
        }
        if let Some(enabled) = self.planner_review_on_report {
            config.review_on_report = enabled;
        }
        if let Some(instructions) = &self.planner_instructions {
            config.instructions.clone_from(instructions);
        }
        if let Some(brief) = &self.planner_brief {
            config.brief.clone_from(brief);
        }
        config
    }

    pub(crate) fn planner_text_only(&self) -> bool {
        self.planner_enabled()
            && !self
                .loaded_config
                .planner
                .as_ref()
                .is_some_and(|p| p.use_audio_settings)
    }

    pub(crate) fn browser_mic(&self) -> bool {
        self.ui
            && !self.no_mic
            && !self.planner_text_only()
            && self.loaded_config.mic.unwrap_or(true)
    }

    pub(crate) fn has_local_actions(&self) -> bool {
        self.mode.is_desktop() && !self.actions.is_empty()
    }

    pub fn mic(&self) -> bool {
        if let Some(enabled) = self.session_mic {
            return enabled;
        }
        if let Some(enabled) = self.configured_mic() {
            return enabled;
        }
        self.native_audio_ok() && !self.demo() && default_mic_available()
    }

    fn configured_mic(&self) -> Option<bool> {
        if self.mic {
            Some(true)
        } else if self.no_mic || self.planner_text_only() {
            Some(false)
        } else if self.native_audio_ok() {
            self.loaded_config.mic
        } else {
            Some(false)
        }
    }

    /// Whether the user can give another request after Skydive finishes one.
    /// Planner sessions still end, since `computer.stop` pauses the planner.
    pub(crate) fn accepts_follow_ups(&self) -> bool {
        // The microphone is on by default and in saved settings, so with a prompt
        // it only counts when requested for this run.
        let mic = self.mic()
            && (self.prompt().trim().is_empty() || self.mic || self.session_mic == Some(true));
        !self.planner_enabled() && (mic || self.bar || self.interactive || self.ui)
    }

    pub fn set_mic(&mut self, enabled: bool) {
        self.session_mic = Some(enabled);
    }

    pub fn mic_device(&self) -> Option<String> {
        match self.mic_device.as_deref() {
            Some(cli) => normalize_device_name(Some(cli)),
            None => normalize_device_name(self.loaded_config.mic_device.as_deref()),
        }
    }

    pub fn speaker_device(&self) -> Option<String> {
        match self.speaker_device.as_deref() {
            Some(cli) => normalize_device_name(Some(cli)),
            None => normalize_device_name(self.loaded_config.speaker_device.as_deref()),
        }
    }

    pub fn system_audio(&self) -> bool {
        if let Some(enabled) = self.session_system_audio {
            return enabled;
        }
        #[cfg(any(target_os = "linux", windows))]
        {
            if self.system_audio {
                true
            } else {
                self.native_audio_ok()
                    && self.mode.is_desktop()
                    && !self.planner_text_only()
                    && self.loaded_config.system_audio.unwrap_or(false)
            }
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = self;
            false
        }
    }

    pub fn set_system_audio(&mut self, enabled: bool) {
        self.session_system_audio = Some(enabled);
    }

    pub fn play_audio(&self) -> bool {
        if self.play_audio {
            true
        } else {
            self.native_audio_ok() && self.loaded_config.play_audio.unwrap_or(false)
        }
    }

    pub fn speak_labels(&self) -> bool {
        self.speak_labels || self.loaded_config.speak_labels.unwrap_or(false)
    }

    pub fn auto_connect(&self) -> bool {
        self.auto_connect || self.loaded_config.auto_connect.unwrap_or(false)
    }

    pub fn overlay(&self) -> bool {
        if let Some(enabled) = self.session_overlay {
            return enabled;
        }
        if self.no_overlay {
            false
        } else {
            self.loaded_config.overlay.unwrap_or(true)
        }
    }

    pub fn no_overlay(&self) -> bool {
        !self.overlay()
    }

    pub fn set_overlay(&mut self, enabled: bool) {
        self.session_overlay = Some(enabled);
    }

    pub fn share_hyprland_bindings(&self) -> bool {
        if let Some(enabled) = self.session_hyprland_bindings {
            return enabled;
        }
        if self.no_hyprland_bindings {
            false
        } else if self.hyprland_bindings {
            true
        } else {
            self.loaded_config.hyprland_bindings.unwrap_or(true)
        }
    }

    pub fn monitors(&self) -> Monitors {
        self.session_monitors
            .clone()
            .or_else(|| self.monitors.clone())
            .or_else(|| self.loaded_config.monitors.clone())
            .unwrap_or_default()
    }

    pub fn set_monitors(&mut self, monitors: Monitors) {
        self.session_monitors = Some(monitors);
    }

    pub fn set_share_hyprland_bindings(&mut self, enabled: bool) {
        self.session_hyprland_bindings = Some(enabled);
    }

    pub fn ios_view(&self) -> IosView {
        self.ios_view
            .or(self.loaded_config.ios_view)
            .unwrap_or_default()
    }

    pub fn ios_usb(&self) -> Option<bool> {
        if self.ios_usb {
            Some(true)
        } else {
            self.loaded_config.ios_usb
        }
    }

    pub fn ios_wda_bundle_id(&self) -> Option<String> {
        self.ios_wda_bundle_id
            .clone()
            .or_else(|| std::env::var("FREEFALL_IOS_WDA_BUNDLE_ID").ok())
            .or_else(|| self.loaded_config.ios_wda_bundle_id.clone())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    }

    pub(crate) fn can_pause_actions(&self) -> bool {
        self.bar && self.mode == Mode::Windows
    }

    pub(crate) fn ios_text_only(&self) -> bool {
        self.mode == Mode::Ios && self.ios_view() == IosView::Text
    }

    pub fn portal_input(&self) -> PortalInputMode {
        self.portal_input
            .or(self.loaded_config.portal_input)
            .unwrap_or_default()
    }

    pub fn typewriter_enabled(&self) -> bool {
        !self.no_typewriter && (self.typewriter || self.loaded_config.typewriter.unwrap_or(false))
    }

    pub fn webos_toasts_enabled(&self) -> bool {
        !self.no_webos_toasts && self.loaded_config.webos_toasts.unwrap_or(true)
    }

    pub fn task_memory_enabled(&self) -> bool {
        if self.mode.is_remote() || self.no_task_memory {
            false
        } else {
            self.task_memory || self.loaded_config.task_memory.unwrap_or(false)
        }
    }

    pub fn task_memory_cli_override(&self) -> Option<&'static str> {
        if self.task_memory {
            Some("--task-memory")
        } else if self.no_task_memory {
            Some("--no-task-memory")
        } else {
            None
        }
    }

    pub fn wake_word_enabled(&self) -> bool {
        if self.no_wake_word {
            false
        } else if self.wake_word {
            true
        } else if self.planner_text_only()
            || self.ui
            || self.interactive
            || self.audio_input.is_some()
            || self.transport() == Transport::Chrome
            || self.demo
            || self.probe
            || self.login
            || self.install_gnome_extension
            || self.check_update
            || self.update
        {
            false
        } else {
            self.loaded_config.resolved_wake_config().enabled
        }
    }

    pub fn wake_config(&self) -> WakeConfig {
        let mut cfg = self.loaded_config.resolved_wake_config();
        cfg.enabled = self.wake_word_enabled();
        if !self.wake_phrase.is_empty() {
            cfg.start_phrases = self
                .wake_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if !self.stop_phrase.is_empty() {
            cfg.stop_phrases = self
                .stop_phrase
                .iter()
                .map(|p| p.trim().to_owned())
                .collect();
        }
        if let Some(threshold) = self.wake_threshold {
            cfg.threshold = threshold;
        }
        if let Some(dir) = &self.wake_model_dir {
            cfg.model_dir = Some(dir.clone());
        }
        if self.no_wake_chimes {
            cfg.chimes = false;
        }
        cfg
    }

    pub fn bar_theme(&self) -> BarTheme {
        self.bar_theme
            .or(self.loaded_config.bar_theme)
            .unwrap_or_default()
    }

    pub fn bar_corner_radius(&self) -> u8 {
        self.loaded_config
            .bar_corner_radius
            .unwrap_or(crate::config::MAX_BAR_CORNER_RADIUS)
    }

    pub fn log_details(&self) -> bool {
        self.loaded_config.log_details.unwrap_or(false)
    }

    pub fn auto_update(&self) -> bool {
        if self.no_auto_update || crate::update::env_disables_auto_update() {
            false
        } else {
            self.loaded_config
                .auto_update
                .unwrap_or(crate::config::DEFAULT_AUTO_UPDATE)
        }
    }

    pub fn reasoning_effort(&self) -> &str {
        self.reasoning_effort
            .as_deref()
            .or(self.loaded_config.reasoning_effort.as_deref())
            .unwrap_or(DEFAULT_REASONING_EFFORT)
    }

    pub fn rtc_http_proxy(&self) -> Result<Option<SocketAddrV4>> {
        self.rtc_http_proxy_with(env::var("FREEFALL_RTC_HTTP_PROXY").ok())
    }

    fn rtc_http_proxy_with(&self, env: Option<String>) -> Result<Option<SocketAddrV4>> {
        self.rtc_http_proxy
            .clone()
            .or(env.filter(|value| !value.trim().is_empty()))
            .or_else(|| self.loaded_config.rtc_http_proxy.clone())
            .map(|value| parse_rtc_http_proxy(&value))
            .transpose()
    }

    pub fn fps(&self) -> f64 {
        self.fps.or(self.loaded_config.fps).unwrap_or(DEFAULT_FPS)
    }

    pub fn timeout_secs(&self) -> Option<f64> {
        self.timeout.or(self.loaded_config.timeout)
    }

    /// Seconds of inactivity before the bar disconnects. Other modes ignore the saved value.
    pub(crate) fn idle_timeout(&self) -> Option<u32> {
        self.idle_timeout
            .or(self.loaded_config.idle_timeout)
            .filter(|_| self.bar)
    }

    pub fn context(&self) -> Option<&str> {
        self.context
            .as_deref()
            .or(self.loaded_config.context.as_deref())
    }

    pub fn session_context(&self) -> Option<&str> {
        self.session_context
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn set_session_context(&mut self, context: Option<String>) {
        self.session_context = context
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
    }

    /// CLI flag names currently overriding persistent config values for this process.
    pub fn cli_config_override_flags(&self) -> Vec<&'static str> {
        [
            (self.bar_theme.is_some(), "--bar-theme"),
            (self.mic, "--mic"),
            (self.no_mic, "--no-mic"),
            (self.mic_device.is_some(), "--mic-device"),
            #[cfg(any(target_os = "linux", windows))]
            (self.system_audio, "--system-audio"),
            (self.no_overlay, "--no-overlay"),
            (self.hyprland_bindings, "--hyprland-bindings"),
            (self.no_hyprland_bindings, "--no-hyprland-bindings"),
            (self.portal_input.is_some(), "--portal-input"),
            (self.ios_view.is_some(), "--ios-view"),
            (self.ios_usb, "--ios-usb"),
            (self.ios_wda_bundle_id.is_some(), "--ios-wda-bundle-id"),
            (self.ios_wda_url.is_some(), "--ios-wda-url"),
            (self.ios_mjpeg_url.is_some(), "--ios-mjpeg-url"),
            (self.webos_url.is_some(), "--webos-url"),
            (self.webos_key.is_some(), "--webos-key"),
            (self.webos_mjpeg_url.is_some(), "--webos-mjpeg-url"),
            (self.no_webos_toasts, "--no-webos-toasts"),
            (self.monitors.is_some(), "--monitors"),
            (self.typewriter, "--typewriter"),
            (self.no_typewriter, "--no-typewriter"),
            (self.task_memory, "--task-memory"),
            (self.no_task_memory, "--no-task-memory"),
            (self.auto_connect, "--auto-connect"),
            (self.play_audio, "--play-audio"),
            (self.speaker_device.is_some(), "--speaker-device"),
            (self.speak_labels, "--speak-labels"),
            (self.reasoning_effort.is_some(), "--reasoning-effort"),
            (self.fps.is_some(), "--fps"),
            (self.timeout.is_some(), "--timeout"),
            (self.idle_timeout.is_some(), "--idle-timeout"),
            (self.context.is_some(), "--context"),
            (self.planner, "--planner"),
            (self.no_planner, "--no-planner"),
            (self.planner_mode.is_some(), "--planner-mode"),
            (self.planner_tools.is_some(), "--planner-tools"),
            (self.planner_brief.is_some(), "--planner-brief"),
            (self.planner_model.is_some(), "--planner-model"),
            (
                self.planner_reasoning_effort.is_some(),
                "--planner-reasoning-effort",
            ),
            (
                self.planner_service_tier.is_some(),
                "--planner-service-tier",
            ),
            (self.planner_interval.is_some(), "--planner-interval"),
            (
                self.planner_review_on_report.is_some(),
                "--planner-review-on-report",
            ),
            (
                self.planner_instructions.is_some(),
                "--planner-instructions",
            ),
            (self.wake_word, "--wake-word"),
            (self.no_wake_word, "--no-wake-word"),
            (!self.wake_phrase.is_empty(), "--wake-phrase"),
            (!self.stop_phrase.is_empty(), "--stop-phrase"),
            (self.wake_threshold.is_some(), "--wake-threshold"),
            (self.wake_model_dir.is_some(), "--wake-model-dir"),
            (self.no_wake_chimes, "--no-wake-chimes"),
        ]
        .into_iter()
        .filter_map(|(set, flag)| set.then_some(flag))
        .collect()
    }

    fn effective_config_dir(&self) -> Option<PathBuf> {
        match &self.config_dir_override {
            Some(dir) => dir.clone(),
            None => default_config_dir(),
        }
    }

    pub fn save_config_path(&self) -> Result<PathBuf> {
        let dir = self.effective_config_dir();
        resolve_save_path_in(dir.as_deref(), self.session_config.as_deref())
    }

    pub fn resolve_reload_path(&self) -> Option<PathBuf> {
        let dir = self.effective_config_dir();
        resolve_load_path_in(dir.as_deref(), self.session_config.as_deref())
    }

    pub(crate) fn save_review_change(&self, change: ReviewChange) -> Result<()> {
        let mut saved = self
            .resolve_reload_path()
            .map(|path| ConfigFile::load_from_path(&path))
            .transpose()?
            .unwrap_or_default();
        saved
            .planner
            .get_or_insert_default()
            .apply_review_change(change)?;
        saved.save_to_path(&self.save_config_path()?)
    }

    pub fn load_session_config(&mut self) -> Result<()> {
        let dir = default_config_dir();
        self.load_session_config_from(dir.as_deref())
    }

    pub fn load_session_config_in(&mut self, config_dir: Option<&Path>) -> Result<()> {
        self.config_dir_override = Some(config_dir.map(Path::to_path_buf));
        self.load_session_config_from(config_dir)
    }

    fn load_session_config_from(&mut self, config_dir: Option<&Path>) -> Result<()> {
        if self.login
            || self.reset_task_memory
            || self.probe
            || self.install_gnome_extension
            || self.check_update
            || self.update
        {
            return Ok(());
        }
        let Some(path) = resolve_load_path_in(config_dir, self.session_config.as_deref()) else {
            return Ok(());
        };
        let config = ConfigFile::load_from_path(&path)?;
        if self.demo {
            self.loaded_config.typewriter = config.typewriter;
            self.loaded_config.monitors = config.monitors;
            return Ok(());
        }
        self.loaded_config_path = Some(path);
        self.apply_config(&config);
        Ok(())
    }

    /// Apply a freshly edited `ConfigFile` onto live options (e.g. from `--bar` Settings).
    /// Explicit CLI flags retain precedence over `cfg`.
    pub fn apply_config(&mut self, cfg: &ConfigFile) {
        self.loaded_config = cfg.clone();
        self.actions = cfg.actions.clone();
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.mode.is_remote() || !(self.task_memory || self.reset_task_memory),
            "Task memory is available for desktop and sandbox sessions only"
        );
        if self.reset_task_memory {
            return Ok(());
        }
        self.planner_config().validate()?;
        if self.planner_prepare {
            ensure!(
                self.prompt.as_deref().is_some_and(|s| !s.trim().is_empty()),
                "--planner-prepare requires a goal via --prompt"
            );
            return Ok(());
        }
        ensure!(
            !self.planner || self.planner_enabled(),
            "--planner needs a typed goal via --prompt, --bar, --interactive or --ui"
        );
        let fps = self.fps();
        ensure!(
            fps > 0.0 && fps <= 30.0 && Duration::try_from_secs_f64(1.0 / fps).is_ok(),
            "Use a positive frame rate up to 30"
        );
        if let Some(seconds) = self.timeout_secs() {
            ensure!(
                Duration::try_from_secs_f64(seconds).is_ok_and(
                    |d| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some()
                ),
                "Use a positive, finite timeout"
            );
        }
        ensure!(!(self.demo && self.bar), "Choose either --demo or --bar");
        ensure!(
            !self.demo || (!self.probe && !self.ui && !self.interactive),
            "--demo cannot be combined with --probe, --ui, or --interactive"
        );
        ensure!(
            !self.bar || (!self.probe && !self.ui && !self.interactive),
            "--bar cannot be combined with --probe, --ui, or --interactive"
        );
        ensure!(
            !self.system_audio() || (self.mode.is_desktop() && self.transport() == Transport::Rust),
            "--system-audio requires --mode linux or --mode windows and the native Rust transport"
        );
        self.monitors().validate()?;
        self.rtc_http_proxy()?;
        if let Some(device) = &self.mic_device {
            validate_device_name(device)?;
        }
        if let Some(device) = &self.speaker_device {
            validate_device_name(device)?;
        }
        self.wake_config().validate()?;
        if self.wake_word {
            ensure!(
                !self.probe
                    && !self.login
                    && !self.demo
                    && !self.install_gnome_extension
                    && !self.check_update
                    && !self.update,
                "--wake-word cannot be combined with --probe, --login, --demo, --install-gnome-extension, --check-update, or --update"
            );
            ensure!(
                !self.ui && !self.interactive,
                "--wake-word cannot be combined with --ui or --interactive"
            );
            ensure!(
                self.transport() == Transport::Rust,
                "--wake-word requires --transport rust"
            );
        }
        if self.wake_word_enabled() && !self.bar && !self.print_context {
            ensure!(
                !self.ui && !self.interactive && self.transport() == Transport::Rust,
                "Wake-word mode requires --transport rust without --ui or --interactive"
            );
            ensure!(
                self.audio_input.is_none(),
                "Wake-word mode cannot be combined with --audio-input"
            );
        }
        ensure!(
            !self.ui || self.transport() == Transport::Chrome,
            "--ui requires --transport chrome"
        );
        if self.transport() == Transport::Chrome {
            ensure!(!self.interactive, "--interactive requires --transport rust");
            ensure!(
                !self.mic()
                    && !self.wake_word
                    && self.audio_input.is_none()
                    && self.audio_output.is_none()
                    && !self.play_audio(),
                "Headless audio flags require --transport rust"
            );
        }
        if let Some(path) = &self.audio_output {
            ensure!(!path.exists(), "Choose a new file for --audio-output");
        }
        #[cfg(not(windows))]
        if self.speak_labels() {
            ensure!(
                executable("espeak-ng").is_some(),
                "Local readback requires espeak-ng"
            );
        }
        #[cfg(not(windows))]
        if self.mic()
            || self.system_audio()
            || self.play_audio()
            || self.speak_labels()
            || (self.wake_word_enabled() && !self.bar && !self.print_context)
        {
            ensure!(
                executable("pacat").is_some(),
                "Install pacat for microphone, system audio or speaker access"
            );
        }
        Ok(())
    }

    pub fn transport(&self) -> Transport {
        self.transport.unwrap_or(if self.ui {
            Transport::Chrome
        } else {
            Transport::Rust
        })
    }

    pub fn limit(&self) -> Option<Duration> {
        self.timeout_secs()
            .map(Duration::from_secs_f64)
            .or_else(|| {
                (!self.ui && !self.bar && !self.wake_word_enabled())
                    .then_some(Duration::from_secs(35))
            })
    }

    pub(crate) fn demo(&self) -> bool {
        self.prompt.is_none()
            && self.mode == Mode::Sandbox
            && !self.demo
            && !self.bar
            && !self.ui
            && !self.interactive
            && self.session_mic.or(self.configured_mic()) != Some(true)
            && !self.wake_word_enabled()
            && self.audio_input.is_none()
    }

    pub fn set_prompt(&mut self, prompt: Option<String>) {
        self.prompt = prompt;
    }

    pub fn sandbox_task(&self) -> bool {
        self.demo() && self.steer_on_step2.is_empty()
    }

    pub fn prompt(&self) -> &str {
        if self.demo() {
            "Complete the on-screen task steps in order. Wait after ALL STEPS COMPLETE."
        } else {
            self.prompt.as_deref().unwrap_or_default()
        }
    }
}

pub(crate) fn default_data_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("share"))
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("share")))
    }
}

pub(crate) fn default_mic_available() -> bool {
    cfg!(windows) || executable("pacat").is_some()
}

#[cfg(unix)]
fn executable_in(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    env::split_paths(path_env?)
        .map(|dir| dir.join(name))
        .find(|path| {
            path.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

#[cfg(unix)]
pub fn executable(name: &str) -> Option<PathBuf> {
    executable_in(name, env::var_os("PATH").as_deref())
}

#[cfg(windows)]
pub fn executable(name: &str) -> Option<PathBuf> {
    let has_ext = Path::new(name).extension().is_some();
    let pathext = env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned());
    let exts: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|e| !e.is_empty())
        .collect();
    for dir in env::split_paths(&env::var_os("PATH")?) {
        if has_ext {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
            continue;
        }
        for ext in &exts {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        let plain = dir.join(name);
        if plain.is_file() {
            return Some(plain);
        }
    }
    None
}

#[cfg(any(windows, test))]
const WINDOWS_BROWSER_FAMILIES: &[(&str, &[&str])] = &[
    ("chrome", &["Google", "Chrome", "Application", "chrome.exe"]),
    ("chromium", &["Chromium", "Application", "chromium.exe"]),
    (
        "msedge",
        &["Microsoft", "Edge", "Application", "msedge.exe"],
    ),
];

fn dedup_push(paths: &mut Vec<PathBuf>, seen: &mut Vec<PathBuf>, path: PathBuf) {
    if !path.is_file() {
        return;
    }
    let key = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    let duplicate = seen.iter().any(|existing| {
        existing == &key
            || (cfg!(windows)
                && existing
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&key.to_string_lossy()))
    });
    if !duplicate {
        seen.push(key);
        paths.push(path);
    }
}

#[cfg(any(windows, test))]
fn resolve_browser_families<F>(
    families: &[(&str, &[&str])],
    install_roots: &[PathBuf],
    mut find_on_path: F,
) -> Vec<PathBuf>
where
    F: FnMut(&str) -> Option<PathBuf>,
{
    let mut paths = Vec::new();
    let mut seen = Vec::new();
    for &(name, rel_segments) in families {
        // Resolve by family first so Edge on PATH never masks Chrome, while
        // preferring a user's PATH entry over system installs within each family.
        if let Some(found) = find_on_path(name) {
            dedup_push(&mut paths, &mut seen, found);
        }
        for root in install_roots {
            let mut candidate = root.clone();
            for segment in rel_segments {
                candidate.push(segment);
            }
            dedup_push(&mut paths, &mut seen, candidate);
        }
    }
    paths
}

#[cfg(not(windows))]
fn browser_candidates_in(path_env: Option<&OsStr>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let mut seen = Vec::new();
    for name in [
        "google-chrome",
        "google-chrome-stable",
        "chromium",
        "chromium-browser",
    ] {
        if let Some(found) = executable_in(name, path_env) {
            dedup_push(&mut paths, &mut seen, found);
        }
    }
    paths
}

pub fn chrome() -> Option<PathBuf> {
    browser_candidates().into_iter().next()
}

pub(crate) fn browser_candidates() -> Vec<PathBuf> {
    #[cfg(windows)]
    {
        let roots: Vec<PathBuf> = ["PROGRAMFILES", "PROGRAMFILES(X86)", "LOCALAPPDATA"]
            .into_iter()
            .filter_map(|var| {
                env::var_os(var)
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .collect();
        resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, executable)
    }
    #[cfg(not(windows))]
    {
        browser_candidates_in(env::var_os("PATH").as_deref())
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn ydotool_socket() -> Option<PathBuf> {
    let path = Path::new("/run/ydotoold/socket");
    env::var_os("YDOTOOL_SOCKET")
        .map(PathBuf::from)
        .or_else(|| path.exists().then(|| path.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_memory_is_opt_in_and_reset_needs_no_session() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        assert!(!opts.task_memory_enabled() && !opts.reset_task_memory);
        assert!(
            Options::try_parse_from(["freefall", "--task-memory", "--no-task-memory"]).is_err()
        );
        let reset = "--reset-task-memory";
        for flag in [
            "--bar",
            "--task-memory",
            "--no-task-memory",
            "--login",
            "--install-gnome-extension",
        ] {
            assert!(Options::try_parse_from(["freefall", reset, flag]).is_err());
        }
        let mut opts = Options::parse_from([
            "freefall",
            reset,
            "--account",
            "Work",
            "--mode",
            "linux",
            "--session-config",
            "missing.toml",
        ]);
        opts.load_session_config()?;
        opts.validate()?;
        assert_eq!(opts.account.as_deref(), Some("Work"));
        assert_eq!(opts.mode, Mode::Linux);
        for mobile in [Mode::Android, Mode::Ios] {
            opts.mode = mobile;
            assert!(opts.validate().is_err());
            let mut explicit = Options::parse_from(["freefall", "--task-memory"]);
            explicit.mode = mobile;
            assert!(!explicit.task_memory_enabled());
            assert!(explicit.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn task_memory_config_supports_cli_overrides_and_mobile_fallback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "task_memory = true\n")?;

        let mut from_cfg = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--config",
            path.to_str().unwrap(),
        ]);
        from_cfg.load_session_config()?;
        from_cfg.validate()?;
        assert!(from_cfg.task_memory_enabled());
        assert_eq!(from_cfg.task_memory_cli_override(), None);

        let mut disabled = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--config",
            path.to_str().unwrap(),
            "--no-task-memory",
        ]);
        disabled.load_session_config()?;
        disabled.validate()?;
        assert!(!disabled.task_memory_enabled());
        assert_eq!(
            disabled.task_memory_cli_override(),
            Some("--no-task-memory")
        );
        assert!(
            disabled
                .cli_config_override_flags()
                .contains(&"--no-task-memory")
        );

        for mode in ["android", "ios"] {
            let mut mobile = Options::parse_from([
                "freefall",
                "--mode",
                mode,
                "--config",
                path.to_str().unwrap(),
            ]);
            mobile.load_session_config()?;
            mobile.validate()?;
            assert!(!mobile.task_memory_enabled());
        }

        std::fs::write(&path, "task_memory = false\n")?;
        let mut enabled = Options::parse_from([
            "freefall",
            "--mode",
            "linux",
            "--config",
            path.to_str().unwrap(),
            "--task-memory",
        ]);
        enabled.load_session_config()?;
        enabled.validate()?;
        assert!(enabled.task_memory_enabled());
        assert_eq!(enabled.task_memory_cli_override(), Some("--task-memory"));
        assert!(
            enabled
                .cli_config_override_flags()
                .contains(&"--task-memory")
        );
        Ok(())
    }

    #[test]
    fn session_file_supplies_context_and_hyprland_binding_override() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        let parse =
            || Options::parse_from(["freefall", "--session-config", path.to_str().unwrap()]);
        assert!(parse().load_session_config().is_err());

        // Hyprland bindings default to on when omitted from config and CLI.
        std::fs::write(&path, r#"{"context":"Speak briefly"}"#)?;
        let mut opts = parse();
        opts.load_session_config()?;
        assert_eq!(opts.context(), Some("Speak briefly"));
        assert!(opts.share_hyprland_bindings());

        // Config can disable Hyprland bindings, and CLI flags override config.
        std::fs::write(
            &path,
            r#"{"context":"Speak briefly","hyprland_bindings":false}"#,
        )?;
        let mut opts = parse();
        opts.load_session_config()?;
        assert!(!opts.share_hyprland_bindings());

        let mut forced_on = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--hyprland-bindings",
        ]);
        forced_on.load_session_config()?;
        assert!(forced_on.share_hyprland_bindings());

        std::fs::write(&path, r#"{"hyprland_bindings":true}"#)?;
        let mut forced_off = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--no-hyprland-bindings",
        ]);
        forced_off.load_session_config()?;
        assert!(!forced_off.share_hyprland_bindings());

        assert_eq!(opts.portal_input(), PortalInputMode::Auto);
        std::fs::write(&path, r#"{"portal_input":"dbus"}"#)?;
        let mut dbus = parse();
        dbus.load_session_config()?;
        assert_eq!(dbus.portal_input(), PortalInputMode::Dbus);
        let mut eis = Options::parse_from([
            "freefall",
            "--session-config",
            path.to_str().unwrap(),
            "--portal-input",
            "eis",
        ]);
        eis.load_session_config()?;
        assert_eq!(eis.portal_input(), PortalInputMode::Eis);

        opts.context = Some("Override".into());
        opts.load_session_config()?;
        assert_eq!(opts.context(), Some("Override"));
        std::fs::write(&path, r#"{"unknown_field":true}"#)?;
        assert!(parse().load_session_config().is_err());
        Ok(())
    }

    #[test]
    fn mic_defaults_on_for_native_desktop_sessions() {
        let desktop = Options::parse_from(["freefall", "--mode", "linux"]);
        assert_eq!(desktop.mic(), default_mic_available());
        assert!(!Options::parse_from(["freefall", "--mode", "linux", "--no-mic"]).mic());
        assert!(Options::try_parse_from(["freefall", "--mic", "--no-mic"]).is_err());
        assert!(!Options::parse_from(["freefall"]).mic());
        assert!(!Options::parse_from(["freefall", "--ui"]).mic());
        let mut opts = Options::parse_from(["freefall", "--mode", "linux"]);
        opts.loaded_config.mic = Some(false);
        assert!(!opts.mic());
    }

    #[test]
    fn prompt_runs_stay_open_only_for_a_microphone_requested_for_this_run() {
        let saved_mic = |args: &[&str]| {
            let mut opts = Options::parse_from([&["freefall", "--mode", "linux"], args].concat());
            opts.loaded_config.mic = Some(true);
            assert!(opts.mic());
            opts
        };
        assert!(saved_mic(&[]).accepts_follow_ups());
        assert!(!saved_mic(&["--prompt", "x"]).accepts_follow_ups());
        assert!(saved_mic(&["--prompt", "x", "--mic"]).accepts_follow_ups());

        // Headless wake-word sessions turn the microphone on themselves.
        let mut wake = saved_mic(&["--prompt", "x"]);
        wake.set_mic(true);
        assert!(wake.accepts_follow_ups());
    }

    #[test]
    fn rtc_http_proxy_prefers_cli_then_env_then_config() -> Result<()> {
        let config: SocketAddrV4 = "127.0.0.1:1080".parse()?;
        let env: SocketAddrV4 = "127.0.0.1:2080".parse()?;
        let mut opts = Options::parse_from(["freefall"]);
        assert_eq!(opts.rtc_http_proxy_with(None)?, None);
        opts.loaded_config.rtc_http_proxy = Some(config.to_string());
        assert_eq!(opts.rtc_http_proxy_with(None)?, Some(config));
        assert_eq!(opts.rtc_http_proxy_with(Some(" ".into()))?, Some(config));
        assert_eq!(
            opts.rtc_http_proxy_with(Some(format!("http://{env}")))?,
            Some(env)
        );
        assert!(
            opts.rtc_http_proxy_with(Some("10.1.1.1:80".into()))
                .is_err()
        );
        let mut cli = Options::parse_from(["freefall", "--rtc-http-proxy", "127.0.0.1:3080"]);
        cli.loaded_config.rtc_http_proxy = Some(config.to_string());
        assert_eq!(
            cli.rtc_http_proxy_with(Some(env.to_string()))?,
            Some("127.0.0.1:3080".parse()?)
        );
        Ok(())
    }

    #[test]
    fn planner_is_text_first_even_with_saved_audio_defaults() -> Result<()> {
        let mut cfg: ConfigFile = toml::from_str(
            r#"
            mic = true
            wake_word = true
            system_audio = true
            [planner]
            enabled = true
            meta_prompt = "Verify each milestone"
        "#,
        )?;
        let mut opts = Options::parse_from(["freefall", "--mode", "linux", "--bar"]);
        opts.apply_config(&cfg);
        assert!(opts.planner_enabled());
        assert_eq!(opts.planner_config().instructions, "Verify each milestone");
        assert!(!opts.mic() && !opts.system_audio() && !opts.wake_word_enabled());
        let mut ui = Options::parse_from(["freefall", "--ui"]);
        ui.apply_config(&cfg);
        assert!(!ui.browser_mic());

        let mut explicit = Options::parse_from(["freefall", "--bar", "--mic", "--wake-word"]);
        explicit.apply_config(&cfg);
        assert!(explicit.mic() && explicit.wake_word_enabled());
        assert!(!explicit.system_audio());
        #[cfg(any(target_os = "linux", windows))]
        {
            let system = Options::parse_from([
                "freefall",
                "--mode",
                "linux",
                "--interactive",
                "--planner",
                "--system-audio",
            ]);
            assert!(system.system_audio() && !system.mic());
        }
        cfg.planner.as_mut().unwrap().use_audio_settings = true;
        opts.apply_config(&cfg);
        ui.apply_config(&cfg);
        assert!(opts.mic() && opts.wake_word_enabled() && ui.browser_mic());
        #[cfg(any(target_os = "linux", windows))]
        assert!(opts.system_audio());
        let no_goal = Options::parse_from(["freefall", "--mode", "linux", "--planner"]);
        assert!(
            no_goal
                .validate()
                .unwrap_err()
                .to_string()
                .contains("typed goal")
        );
        Ok(())
    }

    #[test]
    fn planner_preparation_requires_an_explicit_goal_and_excludes_live_modes() -> Result<()> {
        for args in [
            vec!["freefall", "--planner-prepare"],
            vec!["freefall", "--planner-prepare", "--prompt", "   "],
        ] {
            assert!(
                Options::parse_from(args)
                    .validate()
                    .unwrap_err()
                    .to_string()
                    .contains("--prompt")
            );
        }
        let args = [
            "freefall",
            "--planner-prepare",
            "--prompt",
            "Plan an opening",
        ];
        let options = Options::try_parse_from(args)?;
        options.validate()?;
        assert_eq!(options.prompt(), "Plan an opening");
        assert_eq!(options.planner_config().tools, PlannerTools::Limited);
        assert!(!options.planner_enabled());
        for flag in [
            "--bar",
            "--ui",
            "--interactive",
            "--demo",
            "--print-context",
        ] {
            assert!(Options::try_parse_from(args.into_iter().chain([flag])).is_err());
        }
        Ok(())
    }

    #[test]
    fn planner_mode_requires_an_enabled_planner_and_respects_cli_precedence() -> Result<()> {
        let mut opts = Options::parse_from([
            "freefall",
            "--ui",
            "--planner-mode",
            "continuous",
            "--planner-tools",
            "full",
        ]);
        assert!(!opts.planner_enabled());
        assert_eq!(opts.planner_config().mode, PlannerMode::Continuous);
        assert!(opts.cli_config_override_flags().contains(&"--planner-mode"));
        assert!(
            opts.cli_config_override_flags()
                .contains(&"--planner-tools")
        );
        let file = Path::new("config.toml");
        let old = ConfigFile::parse_str("[planner]\nenabled = true", file)?;
        assert_eq!(old.planner.as_ref().unwrap().mode, PlannerMode::Step);
        assert_eq!(old.planner.as_ref().unwrap().tools, PlannerTools::Limited);
        opts.apply_config(&old);
        assert!(opts.planner_enabled());
        assert_eq!(opts.planner_config().mode, PlannerMode::Continuous);
        assert_eq!(opts.planner_config().tools, PlannerTools::Full);
        let saved = ConfigFile::parse_str(
            "[planner]\nenabled = true\nmode = 'continuous'\ntools = 'full'\nbrief = 'Saved plan'",
            file,
        )?;
        opts.apply_config(&saved);
        assert_eq!(opts.planner_config().brief, "Saved plan");
        let mut opts = Options::parse_from([
            "freefall",
            "--ui",
            "--planner-mode",
            "step",
            "--planner-tools",
            "limited",
            "--planner-brief",
            "Other plan",
        ]);
        opts.apply_config(&saved);
        assert_eq!(opts.planner_config().mode, PlannerMode::Step);
        assert_eq!(opts.planner_config().tools, PlannerTools::Limited);
        assert_eq!(opts.planner_config().brief, "Other plan");
        assert!(
            opts.cli_config_override_flags()
                .contains(&"--planner-brief")
        );
        assert!(ConfigFile::parse_str("[planner]\nmode = 'invalid'", file).is_err());
        Ok(())
    }

    #[test]
    fn planner_timing_edits_preserve_other_settings_and_do_not_save_cli_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut opts = Options::parse_from([
            "freefall",
            "--ui",
            "--planner",
            "--planner-interval",
            "10",
            "--planner-review-on-report",
            "false",
            "--planner-meta-prompt",
            "One time",
            "--planner-brief",
            "One session",
        ]);
        opts.load_session_config_in(Some(dir.path()))?;
        let active = opts.planner_config();
        assert_eq!(active.interval_seconds, 10);
        assert!(!active.review_on_report);
        assert_eq!(active.brief, "One session");
        let path = opts.save_config_path()?;
        opts.save_review_change(ReviewChange::IntervalSeconds(42))?;
        let mut saved = ConfigFile::load_from_path(&path)?;
        let planner = saved.planner.as_ref().unwrap();
        assert!(planner.brief.is_empty());
        assert!(!planner.enabled && planner.instructions.is_empty() && planner.review_on_report);
        assert_eq!(planner.interval_seconds, 42);
        saved.context = Some("Changed in another editor".into());
        saved.save_to_path(&path)?;
        opts.save_review_change(ReviewChange::ReviewOnReport(false))?;
        saved.planner.as_mut().unwrap().review_on_report = false;
        assert_eq!(ConfigFile::load_from_path(&path)?, saved);
        assert!(
            opts.save_review_change(ReviewChange::IntervalSeconds(4))
                .is_err()
        );
        assert_eq!(ConfigFile::load_from_path(&path)?, saved);
        Ok(())
    }

    #[test]
    fn defaults_do_not_prompt_on_microphone_or_manual_sessions() {
        let task = Options::parse_from(["freefall"]);
        assert_eq!(task.transport(), Transport::Rust);
        assert!(task.sandbox_task());
        assert_eq!(task.limit(), Some(Duration::from_secs(35)));
        assert!(!task.prompt().is_empty());
        for arg in ["--interactive", "--mic", "--ui"] {
            let opts = Options::parse_from(["freefall", arg]);
            assert!(!opts.sandbox_task());
            assert_eq!(opts.prompt(), "");
        }
        let ui = Options::parse_from(["freefall", "--ui"]);
        assert_eq!(ui.transport(), Transport::Chrome);
        assert_eq!(ui.limit(), None);
    }

    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn system_audio_is_an_opt_in_native_desktop_source() {
        for mode in ["linux", "windows"] {
            let args = ["freefall", "--mode", mode, "--system-audio"];
            let opts = Options::try_parse_from(args).unwrap();
            assert!(!opts.mic);
            assert!(opts.system_audio());
            assert!(opts.cli_config_override_flags().contains(&"--system-audio"));
            assert!(Options::try_parse_from(args.into_iter().chain(["--mic"])).is_ok());
            assert!(
                Options::try_parse_from(args.into_iter().chain(["--audio-input", "sample.wav"]))
                    .is_err()
            );
            assert!(
                Options::parse_from(args.into_iter().chain(["--ui"]))
                    .validate()
                    .is_err()
            );
        }
        assert!(
            Options::parse_from(["freefall", "--system-audio"])
                .validate()
                .is_err()
        );
        assert!(
            Options::parse_from(["freefall", "--mode", "android", "--system-audio"])
                .validate()
                .is_err()
        );
    }

    #[test]
    fn invalid_modes_and_clocks_are_rejected() {
        for args in [
            &["--ui", "--transport", "rust"][..],
            &["--planner-interval", "0"],
            &["--planner-interval", "3601"],
            &["--planner-model", "  "],
            &["--interactive", "--transport", "chrome"],
            &["--ui", "--audio-input", "song.wav"],
            &["--timeout", "NaN"],
            &["--timeout", "0"],
            &["--fps", "0"],
            &["--fps", "31"],
        ] {
            assert!(
                Options::parse_from(std::iter::once("freefall").chain(args.iter().copied()))
                    .validate()
                    .is_err()
            );
        }
        assert!(
            Options::try_parse_from(["freefall", "--mic", "--audio-input", "mic.wav"]).is_err()
        );
    }
    #[test]
    fn probe_doctor_and_login_flags_parse_cleanly() -> Result<()> {
        let probe = Options::try_parse_from(["freefall", "--probe"])?;
        assert!(probe.probe);
        assert!(!probe.login);
        probe.validate()?;

        let doctor = Options::try_parse_from(["freefall", "--doctor"])?;
        assert!(doctor.probe);
        assert!(!doctor.login);
        doctor.validate()?;

        let login = Options::try_parse_from(["freefall", "--login"])?;
        assert!(login.login);
        assert!(!login.probe);
        login.validate()?;

        let install = Options::try_parse_from(["freefall", "--install-gnome-extension"])?;
        assert!(install.install_gnome_extension);
        install.validate()?;
        assert!(
            Options::try_parse_from(["freefall", "--install-gnome-extension", "--demo"]).is_err()
        );

        assert!(Options::try_parse_from(["freefall", "--login", "--probe"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--doctor"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--demo"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--login", "--bar"]).is_err());
        Ok(())
    }

    #[test]
    fn idle_timeout_is_opt_in_and_independent_of_the_session_limit() {
        assert!(
            Options::parse_from(["freefall", "--bar"])
                .idle_timeout()
                .is_none()
        );
        assert!(Options::try_parse_from(["freefall", "--idle-timeout", "180"]).is_err());
        assert!(Options::try_parse_from(["freefall", "--bar", "--idle-timeout", "0"]).is_err());
        let opts = Options::parse_from([
            "freefall",
            "--bar",
            "--idle-timeout",
            "180",
            "--timeout",
            "600",
        ]);
        assert_eq!(opts.idle_timeout(), Some(180));
        assert_eq!(opts.limit(), Some(Duration::from_secs(600)));

        let saved = ConfigFile {
            idle_timeout: Some(300),
            ..Default::default()
        };
        for (args, expected) in [
            (&["freefall", "--bar"][..], Some(300)),
            (&["freefall", "--bar", "--idle-timeout", "60"], Some(60)),
            (&["freefall", "--ui"], None),
        ] {
            let mut opts = Options::parse_from(args);
            opts.apply_config(&saved);
            assert_eq!(opts.idle_timeout(), expected, "{args:?}");
        }
    }

    #[test]
    fn demo_and_bar_flags_validate_and_disable_sandbox_auto_prompt() {
        let demo = Options::parse_from(["freefall", "--demo"]);
        assert!(demo.demo);
        assert!(!demo.sandbox_task());
        assert_eq!(demo.prompt(), "");
        assert!(demo.validate().is_ok());

        let linux_demo = Options::parse_from(["freefall", "--mode", "linux", "--demo"]);
        assert!(linux_demo.validate().is_ok());

        let windows_demo = Options::parse_from(["freefall", "--mode", "windows", "--demo"]);
        assert!(windows_demo.validate().is_ok());

        let windows_bar = Options::parse_from(["freefall", "--mode", "windows", "--bar"]);
        assert!(windows_bar.validate().is_ok());

        let mut bar = Options::parse_from(["freefall", "--bar"]);
        assert!(bar.bar);
        assert_eq!(bar.transport(), Transport::Rust);
        assert_eq!(bar.limit(), None);
        assert!(!bar.sandbox_task());
        assert_eq!(bar.prompt(), "");
        assert!(bar.validate().is_ok());
        bar.set_prompt(Some("Highlight settings".into()));
        assert_eq!(bar.prompt(), "Highlight settings");

        for args in [
            &["--demo", "--bar"][..],
            &["--demo", "--ui"],
            &["--demo", "--interactive"],
            &["--demo", "--probe"],
            &["--bar", "--ui"],
            &["--bar", "--interactive"],
            &["--bar", "--probe"],
            &["--bar", "--transport", "chrome", "--mic"],
            &["--bar", "--transport", "chrome", "--wake-word"],
            &["--wake-word", "--demo"],
            &["--wake-word", "--ui"],
            &["--wake-word", "--interactive"],
            &["--wake-word", "--probe"],
            &["--wake-word", "--transport", "chrome"],
            &["--wake-threshold", "0.01"],
            &["--wake-threshold", "1.5"],
            &["--wake-phrase", "   "],
        ] {
            assert!(
                Options::parse_from(std::iter::once("freefall").chain(args.iter().copied()))
                    .validate()
                    .is_err(),
                "expected error for {args:?}"
            );
        }
        #[cfg(any(target_os = "linux", windows))]
        assert!(
            Options::parse_from([
                "freefall",
                "--bar",
                "--transport",
                "chrome",
                "--system-audio",
            ])
            .validate()
            .is_err()
        );
    }

    #[test]
    fn demo_respects_monitor_selection_without_enabling_capture_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::create_dir(dir.path().join("freefall"))?;
        let path = dir.path().join("freefall/config.toml");
        for (saved, cli, expected) in [
            ("focused", None, Monitors::Focused),
            ("all", None, Monitors::All),
            ("all", Some("focused"), Monitors::Focused),
        ] {
            std::fs::write(
                &path,
                format!("monitors = '{saved}'\nmic = true\nauto_connect = true\n"),
            )?;
            let mut opts = Options::parse_from(
                ["freefall", "--mode", "linux", "--demo"]
                    .into_iter()
                    .chain(cli.into_iter().flat_map(|v| ["--monitors", v])),
            );
            opts.load_session_config_in(Some(dir.path()))?;
            assert_eq!(opts.monitors(), expected);
            assert!(!opts.auto_connect());
            assert_eq!(opts.loaded_config.mic, None);
        }
        Ok(())
    }

    #[test]
    fn typewriter_flags_override_saved_defaults_in_sessions_and_demos() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");
        assert!(Options::try_parse_from(["freefall", "--typewriter", "--no-typewriter"]).is_err());
        for (cfg, flag, expected) in [
            (r#"{}"#, None, false),
            (r#"{"typewriter":true,"wake_word":true}"#, None, true),
            (r#"{"typewriter":true}"#, Some("--no-typewriter"), false),
            (r#"{"typewriter":false}"#, Some("--typewriter"), true),
        ] {
            std::fs::write(&path, cfg)?;
            for demo in [false, true] {
                let args = [
                    "freefall",
                    "--mode",
                    "linux",
                    "--config",
                    path.to_str().unwrap(),
                ];
                let mut opts = Options::try_parse_from(
                    args.into_iter().chain(flag).chain(demo.then_some("--demo")),
                )?;
                opts.load_session_config()?;
                assert_eq!(opts.typewriter_enabled(), expected);
                if demo {
                    assert!(!opts.wake_word_enabled());
                    opts.validate()?;
                }
            }
        }
        Ok(())
    }

    #[test]
    fn wake_word_defaults_off_and_respects_session_config_and_cli_overrides() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("session.json");

        // Off by default when omitted from CLI and config.
        let plain = Options::parse_from(["freefall", "--bar"]);
        assert!(!plain.wake_word_enabled());
        assert_eq!(
            plain.wake_config().start_phrases,
            vec![DEFAULT_WAKE_PHRASE.to_owned()]
        );
        assert_eq!(
            plain.wake_config().stop_phrases,
            vec![DEFAULT_STOP_PHRASE.to_owned()]
        );
        assert!(plain.wake_config().chimes);

        // Boolean shorthand in session.json turns it on by default.
        std::fs::write(&path, r#"{"wake_word": true}"#)?;
        let mut from_bool = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        from_bool.load_session_config()?;
        assert!(from_bool.wake_word_enabled());

        // --no-wake-word overrides session.json.
        let mut forced_off = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
            "--no-wake-word",
        ]);
        forced_off.load_session_config()?;
        assert!(!forced_off.wake_word_enabled());

        // Config-level wake_word: true does not break incompatible modes like --ui or --interactive.
        let mut ui_with_cfg = Options::parse_from([
            "freefall",
            "--ui",
            "--session-config",
            path.to_str().unwrap(),
        ]);
        ui_with_cfg.load_session_config()?;
        assert!(!ui_with_cfg.wake_word_enabled());
        ui_with_cfg.validate()?;

        // Full object form in session.json with CLI phrase/chime overrides.
        std::fs::write(
            &path,
            r#"{
              "wake_word": {
                "enabled": true,
                "start_phrases": ["wake computer"],
                "stop_phrases": ["sleep computer"],
                "threshold": 0.35,
                "chimes": false,
                "model_dir": "/tmp/custom-kws"
              }
            }"#,
        )?;
        let mut from_table =
            Options::parse_from(["freefall", "--session-config", path.to_str().unwrap()]);
        from_table.load_session_config()?;
        assert!(from_table.wake_word_enabled());
        assert!(!from_table.sandbox_task());
        assert_eq!(from_table.limit(), None);
        let cfg = from_table.wake_config();
        assert_eq!(cfg.start_phrases, vec!["wake computer"]);
        assert_eq!(cfg.stop_phrases, vec!["sleep computer"]);
        assert!((cfg.threshold - 0.35).abs() < 1e-6);
        assert!(!cfg.chimes);
        assert_eq!(cfg.model_dir, Some(PathBuf::from("/tmp/custom-kws")));

        let mut cli_override = Options::parse_from([
            "freefall",
            "--bar",
            "--session-config",
            path.to_str().unwrap(),
            "--wake-phrase",
            "hey freefall",
            "--stop-phrase",
            "stop freefall",
            "--wake-threshold",
            "0.4",
        ]);
        cli_override.load_session_config()?;
        let overridden = cli_override.wake_config();
        assert_eq!(overridden.start_phrases, vec!["hey freefall"]);
        assert_eq!(overridden.stop_phrases, vec!["stop freefall"]);
        assert!((overridden.threshold - 0.4).abs() < 1e-6);
        Ok(())
    }

    #[test]
    fn toml_config_supplies_all_defaults_and_cli_overrides_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("freefall");
        std::fs::create_dir_all(&freefall_dir)?;
        let json_path = freefall_dir.join("session.json");
        let toml_path = freefall_dir.join("config.toml");

        // Fallback to session.json when config.toml is absent.
        std::fs::write(&json_path, r#"{"context":"from json","bar_theme":"dark"}"#)?;
        let mut from_json = Options::parse_from(["freefall", "--bar"]);
        from_json.load_session_config_in(Some(dir.path()))?;
        assert_eq!(from_json.context(), Some("from json"));
        assert_eq!(from_json.bar_theme(), BarTheme::Dark);
        assert_eq!(from_json.bar_corner_radius(), 25);
        assert_eq!(
            from_json.loaded_config_path.as_deref(),
            Some(json_path.as_path())
        );

        // config.toml takes precedence over session.json and populates all configurable fields.
        std::fs::write(
            &toml_path,
            r#"
bar_theme = "dark"
bar_corner_radius = 0
mic = true
mic_device = "alsa_input.usb-Yeti"
system_audio = true
overlay = false
hyprland_bindings = false
portal_input = "dbus"
monitors = "all"
auto_connect = true
play_audio = true
speaker_device = "alsa_output.usb-DAC"
speak_labels = true
reasoning_effort = "high"
fps = 18.0
timeout = 90.0
context = "from toml"

[wake_word]
enabled = true
start_phrases = ["wake up"]
stop_phrases = ["shut down"]
threshold = 0.35
chimes = false

[actions.os]
description = "Show OS"
argv = ["uname", "-sm"]
"#,
        )?;
        let mut from_toml = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        from_toml.load_session_config_in(Some(dir.path()))?;
        assert_eq!(
            from_toml.loaded_config_path.as_deref(),
            Some(toml_path.as_path())
        );
        assert_eq!(from_toml.bar_theme(), BarTheme::Dark);
        assert_eq!(from_toml.bar_corner_radius(), 0);
        assert!(from_toml.mic());
        assert_eq!(
            from_toml.mic_device().as_deref(),
            Some("alsa_input.usb-Yeti")
        );
        #[cfg(any(target_os = "linux", windows))]
        assert!(from_toml.system_audio());
        let mut from_toml_windows = Options::parse_from(["freefall", "--bar", "--mode", "windows"]);
        from_toml_windows.load_session_config_in(Some(dir.path()))?;
        #[cfg(any(target_os = "linux", windows))]
        assert!(from_toml_windows.system_audio());
        let mut from_toml_sandbox = Options::parse_from(["freefall", "--bar"]);
        from_toml_sandbox.load_session_config_in(Some(dir.path()))?;
        assert!(!from_toml_sandbox.system_audio());
        assert!(from_toml.no_overlay());
        assert!(!from_toml.share_hyprland_bindings());
        assert_eq!(from_toml.portal_input(), PortalInputMode::Dbus);
        assert_eq!(from_toml.monitors(), Monitors::All);
        assert!(from_toml.auto_connect());
        assert!(from_toml.play_audio());
        assert_eq!(
            from_toml.speaker_device().as_deref(),
            Some("alsa_output.usb-DAC")
        );
        assert!(from_toml.speak_labels());
        assert_eq!(from_toml.reasoning_effort(), "high");
        assert!((from_toml.fps() - 18.0).abs() < 1e-6);
        assert_eq!(from_toml.timeout_secs(), Some(90.0));
        assert_eq!(from_toml.context(), Some("from toml"));
        assert!(from_toml.wake_word_enabled());
        assert_eq!(from_toml.actions.len(), 1);

        // CLI flags override config.toml (and --config works as an alias for --session-config).
        let mut overridden = Options::parse_from([
            "freefall",
            "--bar",
            "--config",
            toml_path.to_str().unwrap(),
            "--bar-theme",
            "light",
            "--reasoning-effort",
            "xlow",
            "--fps",
            "5",
            "--timeout",
            "20",
            "--context",
            "cli context",
            "--hyprland-bindings",
            "--portal-input",
            "eis",
            "--monitors",
            "focused",
            "--mic-device",
            "default",
            "--speaker-device",
            "alsa_output.hdmi",
            "--no-wake-word",
        ]);
        overridden.load_session_config()?;
        assert_eq!(overridden.bar_theme(), BarTheme::Light);
        assert_eq!(overridden.reasoning_effort(), "xlow");
        assert!((overridden.fps() - 5.0).abs() < 1e-6);
        assert_eq!(overridden.timeout_secs(), Some(20.0));
        assert_eq!(overridden.context(), Some("cli context"));
        assert!(overridden.share_hyprland_bindings());
        assert_eq!(overridden.portal_input(), PortalInputMode::Eis);
        assert_eq!(overridden.monitors(), Monitors::Focused);
        assert_eq!(overridden.mic_device(), None);
        assert_eq!(
            overridden.speaker_device().as_deref(),
            Some("alsa_output.hdmi")
        );
        assert!(!overridden.wake_word_enabled());

        // Config audio flags do not break Chrome --ui transport.
        let mut ui_opts =
            Options::parse_from(["freefall", "--ui", "--config", toml_path.to_str().unwrap()]);
        ui_opts.load_session_config()?;
        assert!(!ui_opts.mic());
        assert!(!ui_opts.play_audio());
        assert!(!ui_opts.system_audio());
        assert!(!ui_opts.wake_word_enabled());
        Ok(())
    }

    #[test]
    fn apply_config_preserves_explicit_cli_overrides_and_updates_non_overridden_fields() {
        let args = [
            "freefall",
            "--bar",
            "--mode",
            "linux",
            "--bar-theme",
            "light",
            "--mic",
            "--mic-device",
            "cli-mic",
            "--monitors",
            "all",
            "--no-typewriter",
            "--no-overlay",
            "--no-hyprland-bindings",
            "--portal-input",
            "eis",
            "--auto-connect",
            "--play-audio",
            "--speaker-device",
            "cli-speaker",
            "--speak-labels",
            "--reasoning-effort",
            "high",
            "--fps",
            "5",
            "--timeout",
            "20",
            "--context",
            "ONESHOT DO NOT SAVE",
            "--no-planner",
            "--no-wake-word",
            "--wake-phrase",
            "cli start",
            "--stop-phrase",
            "cli stop",
            "--wake-threshold",
            "0.42",
            "--wake-model-dir",
            "/tmp/cli-kws",
            "--no-wake-chimes",
            "--no-task-memory",
            #[cfg(any(target_os = "linux", windows))]
            "--system-audio",
        ];

        let mut opts = Options::parse_from(args);
        let mut updated = ConfigFile {
            bar_theme: Some(BarTheme::Dark),
            bar_corner_radius: Some(8),
            close_to_tray: None,
            log_details: Some(true),
            windows_show_hotkey: Some("Ctrl+Alt+F".into()),
            windows_stop_hotkey: Some("Ctrl+Alt+S".into()),
            auto_update: Some(false),
            mic: Some(false),
            mic_device: Some("config-mic".into()),
            system_audio: Some(false),
            overlay: Some(true),
            monitors: Some(Monitors::Focused),
            typewriter: Some(true),
            task_memory: Some(true),
            windows_input_grace_ms: Some(2500),
            hyprland_bindings: Some(true),
            portal_input: Some(PortalInputMode::Dbus),
            auto_connect: Some(false),
            play_audio: Some(false),
            speaker_device: Some("config-speaker".into()),
            speak_labels: Some(false),
            usage_reminders: Some(true),
            reasoning_effort: Some("low".into()),
            fps: Some(24.0),
            timeout: Some(180.0),
            idle_timeout: None,
            context: Some("permanent context".into()),
            planner: Some(PlannerConfig {
                enabled: true,
                use_audio_settings: true,
                ..Default::default()
            }),
            wake_word: None,
            rtc_http_proxy: None,
            ios_wda_url: None,
            ios_mjpeg_url: None,
            ios_usb: None,
            ios_wda_bundle_id: None,
            ios_view: None,
            webos_url: None,
            webos_key: None,
            webos_mjpeg_url: None,
            webos_toasts: None,
            windows_action_speed: None,
            actions: Actions::default(),
        };
        updated.set_wake_config(&WakeConfig {
            enabled: true,
            start_phrases: vec!["config start".into()],
            stop_phrases: vec!["config stop".into()],
            threshold: 0.25,
            chimes: true,
            model_dir: Some(PathBuf::from("/tmp/config-kws")),
        });
        updated.actions.insert(
            "os".into(),
            crate::actions::Action {
                description: "Show OS".into(),
                argv: vec!["uname".into()],
            },
        );

        opts.apply_config(&updated);

        // Every explicit CLI override must remain in force.
        assert_eq!(opts.bar_theme(), BarTheme::Light);
        assert!(opts.mic());
        assert_eq!(opts.mic_device().as_deref(), Some("cli-mic"));
        #[cfg(any(target_os = "linux", windows))]
        assert!(opts.system_audio());
        assert!(!opts.overlay());
        assert_eq!(opts.monitors(), Monitors::All);
        assert!(!opts.typewriter_enabled());
        assert!(!opts.task_memory_enabled());
        assert!(!opts.share_hyprland_bindings());
        assert_eq!(opts.portal_input(), PortalInputMode::Eis);
        assert!(opts.auto_connect());
        assert!(opts.play_audio());
        assert_eq!(opts.speaker_device().as_deref(), Some("cli-speaker"));
        assert!(opts.speak_labels());
        assert_eq!(opts.reasoning_effort(), "high");
        assert!((opts.fps() - 5.0).abs() < 1e-6);
        assert_eq!(opts.timeout_secs(), Some(20.0));
        assert_eq!(opts.context(), Some("ONESHOT DO NOT SAVE"));
        assert!(!opts.planner_enabled());
        assert!(!opts.wake_word_enabled());
        let wake = opts.wake_config();
        assert!(!wake.enabled);
        assert_eq!(wake.start_phrases, vec!["cli start"]);
        assert_eq!(wake.stop_phrases, vec!["cli stop"]);
        assert!((wake.threshold - 0.42).abs() < 1e-6);
        assert!(!wake.chimes);
        assert_eq!(wake.model_dir, Some(PathBuf::from("/tmp/cli-kws")));
        // Non-CLI config state (actions + loaded_config) still updates live.
        assert_eq!(opts.actions.len(), 1);
        assert_eq!(opts.loaded_config, updated);

        // Without CLI overrides, apply_config updates every configurable field live.
        let mut plain = Options::parse_from(["freefall", "--bar", "--mode", "linux"]);
        plain.apply_config(&updated);
        assert_eq!(plain.monitors(), Monitors::Focused);
        assert!(plain.typewriter_enabled());
        assert!(plain.task_memory_enabled());
        assert_eq!(plain.bar_theme(), BarTheme::Dark);
        assert_eq!(plain.bar_corner_radius(), 8);
        assert!(!plain.mic());
        assert_eq!(plain.mic_device().as_deref(), Some("config-mic"));
        assert_eq!(plain.speaker_device().as_deref(), Some("config-speaker"));
        assert!(plain.overlay());
        assert!(plain.share_hyprland_bindings());
        assert_eq!(plain.portal_input(), PortalInputMode::Dbus);
        assert_eq!(plain.reasoning_effort(), "low");
        assert!((plain.fps() - 24.0).abs() < 1e-6);
        assert_eq!(plain.timeout_secs(), Some(180.0));
        assert_eq!(plain.context(), Some("permanent context"));
        assert!(plain.planner_enabled());
        assert!(plain.wake_word_enabled());
        assert_eq!(plain.wake_config().start_phrases, vec!["config start"]);
    }

    #[test]
    fn monitors_parsing_round_trips_keywords_and_specific_selectors() -> Result<()> {
        assert_eq!("focused".parse::<Monitors>()?, Monitors::Focused);
        assert_eq!("PRIMARY".parse::<Monitors>()?, Monitors::Primary);
        assert_eq!("All".parse::<Monitors>()?, Monitors::All);
        assert_eq!("2".parse::<Monitors>()?, Monitors::Select("2".into()));
        assert_eq!(
            r" \\.\DISPLAY2 ".parse::<Monitors>()?,
            Monitors::Select(r"\\.\DISPLAY2".into())
        );
        assert_eq!(
            "Dell U2720Q".parse::<Monitors>()?,
            Monitors::Select("Dell U2720Q".into())
        );
        assert!("".parse::<Monitors>().is_err());
        assert!("   ".parse::<Monitors>().is_err());
        assert!("bad\nline".parse::<Monitors>().is_err());

        let mut opts =
            Options::parse_from(["freefall", "--mode", "windows", "--monitors", "DISPLAY2"]);
        assert_eq!(opts.monitors(), Monitors::Select("DISPLAY2".into()));
        opts.set_monitors(Monitors::All);
        assert_eq!(opts.monitors(), Monitors::All);

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        let cfg = ConfigFile {
            monitors: Some(Monitors::Select("DISPLAY2".into())),
            ..Default::default()
        };
        cfg.save_to_path(&path)?;
        let loaded = ConfigFile::load_from_path(&path)?;
        assert_eq!(loaded.monitors, Some(Monitors::Select("DISPLAY2".into())));
        Ok(())
    }

    #[test]
    fn transient_session_context_stays_separate_from_persistent_config() {
        let mut opts = Options::parse_from(["freefall", "--bar", "--context", "CLI context"]);
        assert_eq!(opts.session_context(), None);

        opts.set_session_context(Some("   \n  ".into()));
        assert_eq!(opts.session_context(), None);

        opts.set_session_context(Some("  Temporary task notes  ".into()));
        assert_eq!(opts.session_context(), Some("Temporary task notes"));
        assert_eq!(opts.context(), Some("CLI context"));

        let cfg = ConfigFile {
            context: Some("Saved default context".into()),
            ..Default::default()
        };
        opts.apply_config(&cfg);
        assert_eq!(opts.session_context(), Some("Temporary task notes"));
        assert_eq!(
            opts.loaded_config.context.as_deref(),
            Some("Saved default context")
        );

        opts.set_session_context(None);
        assert_eq!(opts.session_context(), None);
    }

    #[test]
    fn allow_multiple_and_update_defaults() {
        let opts = Options::parse_from(["freefall", "--bar"]);
        assert!(!opts.allow_multiple);

        let multi = Options::parse_from(["freefall", "--bar", "--allow-multiple"]);
        assert!(multi.allow_multiple);
        assert!(multi.bar);

        let check = Options::parse_from(["freefall", "--check-update"]);
        assert!(check.check_update);
        assert!(!check.update);
        assert!(check.validate().is_ok());

        let update = Options::parse_from(["freefall", "--update"]);
        assert!(update.update);
        assert!(!update.check_update);
        assert!(update.validate().is_ok());

        let mut no_auto = Options::parse_from(["freefall", "--bar", "--no-auto-update"]);
        assert!(!no_auto.auto_update());
        no_auto.apply_config(&ConfigFile {
            auto_update: Some(true),
            ..Default::default()
        });
        assert!(!no_auto.auto_update());

        let mut cfg_auto = Options::parse_from(["freefall", "--bar"]);
        cfg_auto.apply_config(&ConfigFile {
            auto_update: Some(false),
            ..Default::default()
        });
        assert!(!cfg_auto.auto_update());
    }

    #[cfg(unix)]
    #[test]
    fn unix_browser_candidates_deduplicate_symlinks_and_include_chromium_browser() -> Result<()> {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir()?;
        let opt = dir.path().join("opt");
        let bin1 = dir.path().join("bin1");
        let bin2 = dir.path().join("bin2");
        fs::create_dir_all(&opt)?;
        fs::create_dir_all(&bin1)?;
        fs::create_dir_all(&bin2)?;

        let write_exec = |path: &Path| -> Result<()> {
            fs::write(path, "#!/bin/sh\nexit 0\n")?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            Ok(())
        };

        let real_chrome = opt.join("google-chrome");
        write_exec(&real_chrome)?;
        let link_chrome = bin1.join("google-chrome");
        let link_stable = bin1.join("google-chrome-stable");
        symlink(&real_chrome, &link_chrome)?;
        symlink(&real_chrome, &link_stable)?;

        let chromium_browser = bin2.join("chromium-browser");
        write_exec(&chromium_browser)?;

        let path_env = env::join_paths([&bin1, &bin2])?;
        let candidates = browser_candidates_in(Some(path_env.as_os_str()));
        assert_eq!(candidates, vec![link_chrome, chromium_browser]);
        Ok(())
    }

    #[test]
    fn browser_families_prefer_path_within_family_without_edge_masking_chrome() -> Result<()> {
        // Keep extensionless lookup names so Windows PATHEXT (.cmd/.bat) continues to work.
        assert_eq!(
            WINDOWS_BROWSER_FAMILIES
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>(),
            vec!["chrome", "chromium", "msedge"]
        );

        let dir = tempfile::tempdir()?;
        let program_files = dir.path().join("ProgramFiles");
        let local_appdata = dir.path().join("LocalAppData");
        let path_dir = dir.path().join("PathBin");

        let sys_chrome = program_files
            .join("Google")
            .join("Chrome")
            .join("Application")
            .join("chrome.exe");
        let user_chrome = local_appdata
            .join("Google")
            .join("Chrome")
            .join("Application")
            .join("chrome.exe");
        let sys_edge = program_files
            .join("Microsoft")
            .join("Edge")
            .join("Application")
            .join("msedge.exe");
        let path_edge = path_dir.join("msedge.cmd");
        let path_chrome = path_dir.join("chrome.cmd");

        for file in [
            &sys_chrome,
            &user_chrome,
            &sys_edge,
            &path_edge,
            &path_chrome,
        ] {
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(file, b"stub")?;
        }

        let roots = vec![program_files.clone(), local_appdata.clone()];

        // Edge on PATH must never mask installed Chrome.
        let edge_only_on_path =
            resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, |name| {
                (name == "msedge").then(|| path_edge.clone())
            });
        assert_eq!(
            edge_only_on_path,
            vec![
                sys_chrome.clone(),
                user_chrome.clone(),
                path_edge.clone(),
                sys_edge.clone(),
            ]
        );

        // Within each family, a user's PATH entry comes before system installs.
        let chrome_and_edge_on_path =
            resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, |name| match name {
                "chrome" => Some(path_chrome.clone()),
                "msedge" => Some(path_edge.clone()),
                _ => None,
            });
        assert_eq!(
            chrome_and_edge_on_path,
            vec![
                path_chrome,
                sys_chrome.clone(),
                user_chrome.clone(),
                path_edge,
                sys_edge.clone(),
            ]
        );

        // A PATH entry pointing at the same binary as an install root is deduplicated.
        let deduped = resolve_browser_families(WINDOWS_BROWSER_FAMILIES, &roots, |name| {
            (name == "chrome").then(|| sys_chrome.clone())
        });
        assert_eq!(deduped, vec![sys_chrome, user_chrome, sys_edge]);
        Ok(())
    }

    #[test]
    fn ios_view_flag_overrides_config_and_only_affects_ios_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(&path, "ios_view = \"text\"\n")?;

        let mut from_cfg = Options::parse_from([
            "freefall",
            "--mode",
            "ios",
            "--config",
            path.to_str().unwrap(),
        ]);
        from_cfg.load_session_config()?;
        assert_eq!(from_cfg.ios_view(), IosView::Text);
        assert!(from_cfg.ios_text_only());
        assert!(!from_cfg.cli_config_override_flags().contains(&"--ios-view"));

        let mut overridden = Options::parse_from([
            "freefall",
            "--mode",
            "ios",
            "--config",
            path.to_str().unwrap(),
            "--ios-view",
            "window",
        ]);
        overridden.load_session_config()?;
        assert_eq!(overridden.ios_view(), IosView::Window);
        assert!(!overridden.ios_text_only());
        assert!(
            overridden
                .cli_config_override_flags()
                .contains(&"--ios-view")
        );

        for mode in ["sandbox", "linux", "windows", "android"] {
            let mut other = Options::parse_from([
                "freefall",
                "--mode",
                mode,
                "--config",
                path.to_str().unwrap(),
                "--ios-view",
                "text",
            ]);
            other.load_session_config()?;
            assert!(!other.ios_text_only(), "mode {mode} must ignore ios_view");
        }
        Ok(())
    }
}
