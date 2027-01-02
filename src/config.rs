//! Persistent user configuration (`config.toml` with legacy `session.json` fallback).
use std::{
    env,
    io::Write,
    net::SocketAddrV4,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    actions::Actions,
    audio_devices::validate_device_name,
    options::{BarTheme, IosView, Monitors, PortalInputMode, WakeConfig},
};

pub const CONFIG_TOML_NAME: &str = "config.toml";
pub const LEGACY_JSON_NAME: &str = "session.json";
pub const REASONING_EFFORTS: &[&str] = &["none", "xlow", "low", "medium", "high", "xhigh"];
pub const DEFAULT_REASONING_EFFORT: &str = "low";
/// The quiet period used when the opt-in Windows input pause is switched on.
pub const SUGGESTED_INPUT_GRACE_MS: u64 = 1500;
pub const DEFAULT_FPS: f64 = 10.0;
pub const DEFAULT_MIC: bool = true;
pub const DEFAULT_AUTO_UPDATE: bool = true;
/// Half the collapsed bar height, also the default for fully rounded ends.
pub const MAX_BAR_CORNER_RADIUS: u8 = 25;
pub const PLANNER_INTERVAL: std::ops::RangeInclusive<u64> = 5..=3600;

/// How quickly the Windows backend performs pointer, click and typing commands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionSpeed {
    Deliberate,
    Balanced,
    #[default]
    Fast,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum PlannerMode {
    #[default]
    Step,
    Continuous,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum PlannerTools {
    #[default]
    Limited,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewChange {
    IntervalSeconds(u64),
    ReviewOnReport(bool),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PlannerConfig {
    pub enabled: bool,
    pub mode: PlannerMode,
    pub tools: PlannerTools,
    pub model: String,
    pub interval_seconds: u64,
    pub review_on_report: bool,
    pub use_audio_settings: bool,
    pub reasoning_effort: String,
    /// `fast` (sent as `priority`) or another Codex service tier; empty uses the default.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub service_tier: String,
    #[serde(alias = "meta_prompt", skip_serializing_if = "String::is_empty")]
    pub instructions: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub brief: String,
}

impl Default for PlannerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: PlannerMode::default(),
            tools: PlannerTools::default(),
            model: "gpt-6.3-astra".into(),
            interval_seconds: 15,
            review_on_report: true,
            use_audio_settings: false,
            reasoning_effort: "low".into(),
            service_tier: String::new(),
            instructions: String::new(),
            brief: String::new(),
        }
    }
}

impl PlannerConfig {
    pub fn apply_review_change(&mut self, change: ReviewChange) -> Result<()> {
        match change {
            ReviewChange::IntervalSeconds(seconds) => {
                Self::validate_interval(seconds)?;
                self.interval_seconds = seconds;
            }
            ReviewChange::ReviewOnReport(enabled) => self.review_on_report = enabled,
        }
        Ok(())
    }

    fn validate_interval(seconds: u64) -> Result<()> {
        ensure!(
            PLANNER_INTERVAL.contains(&seconds),
            "Use a planner interval between 5 and 3600 seconds"
        );
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.model.is_empty()
                && self.model.len() <= 128
                && !self
                    .model
                    .chars()
                    .any(|c| c.is_control() || c.is_whitespace()),
            "Use a non-empty planner model name without spaces"
        );
        ensure!(
            is_identifier(&self.reasoning_effort),
            "Use a planner reasoning_effort such as low, medium, high or xhigh"
        );
        ensure!(
            self.service_tier.is_empty() || is_identifier(&self.service_tier),
            "Use a planner service_tier such as fast, or leave it empty"
        );
        Self::validate_interval(self.interval_seconds)
    }

    /// The Codex `service_tier` request value, if any.
    pub fn request_service_tier(&self) -> Option<&str> {
        match self.service_tier.as_str() {
            "" | "default" => None,
            "fast" => Some("priority"),
            tier => Some(tier),
        }
    }
}

fn is_identifier(value: &str) -> bool {
    (1..=32).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigFormat {
    Toml,
    Json,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WakeWordTable {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub start_phrases: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_phrases: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threshold: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chimes: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_dir: Option<PathBuf>,
}

impl From<&WakeConfig> for WakeWordTable {
    fn from(cfg: &WakeConfig) -> Self {
        let threshold = (f64::from(cfg.threshold) * 1000.0).round() / 1000.0;
        Self {
            enabled: Some(cfg.enabled),
            start_phrases: Some(cfg.start_phrases.clone()),
            stop_phrases: Some(cfg.stop_phrases.clone()),
            threshold: Some(threshold),
            chimes: Some(cfg.chimes),
            model_dir: cfg
                .model_dir
                .as_ref()
                .filter(|p| !p.as_os_str().is_empty())
                .cloned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum WakeWordSetting {
    Flag(bool),
    Table(WakeWordTable),
}

impl WakeWordSetting {
    pub fn into_wake_config(self) -> WakeConfig {
        let mut wake = WakeConfig::default();
        match self {
            Self::Flag(enabled) => wake.enabled = enabled,
            Self::Table(table) => {
                if let Some(enabled) = table.enabled {
                    wake.enabled = enabled;
                }
                if let Some(phrases) = table.start_phrases {
                    wake.start_phrases = phrases.into_iter().map(|p| p.trim().to_owned()).collect();
                }
                if let Some(phrases) = table.stop_phrases {
                    wake.stop_phrases = phrases.into_iter().map(|p| p.trim().to_owned()).collect();
                }
                if let Some(threshold) = table.threshold {
                    wake.threshold = threshold as f32;
                }
                if let Some(chimes) = table.chimes {
                    wake.chimes = chimes;
                }
                if let Some(model_dir) = table.model_dir
                    && !model_dir.as_os_str().is_empty()
                {
                    wake.model_dir = Some(model_dir);
                }
            }
        }
        wake
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ConfigFile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar_theme: Option<BarTheme>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bar_corner_radius: Option<u8>,
    /// Retired: closing the bar always quits. Still parsed so existing files load.
    #[serde(skip_serializing)]
    pub close_to_tray: Option<bool>,
    /// Show each command and protocol event in the control bar's log.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_details: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_show_hotkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_stop_hotkey: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub overlay: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typewriter: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_memory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_input_grace_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hyprland_bindings: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub portal_input: Option<PortalInputMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitors: Option<Monitors>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_connect: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub play_audio: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speaker_device: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speak_labels: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage_reminders: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timeout: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wake_word: Option<WakeWordSetting>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub planner: Option<PlannerConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtc_http_proxy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ios_wda_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ios_mjpeg_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ios_usb: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ios_wda_bundle_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ios_view: Option<IosView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webos_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webos_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webos_mjpeg_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub webos_toasts: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub windows_action_speed: Option<ActionSpeed>,
    #[serde(skip_serializing_if = "Actions::is_empty")]
    pub(crate) actions: Actions,
}

impl ConfigFile {
    pub(crate) fn input_grace(&self) -> Duration {
        Duration::from_millis(self.windows_input_grace_ms.unwrap_or_default())
    }

    pub fn resolved_wake_config(&self) -> WakeConfig {
        self.wake_word
            .clone()
            .map(WakeWordSetting::into_wake_config)
            .unwrap_or_default()
    }

    pub fn set_wake_config(&mut self, cfg: &WakeConfig) {
        self.wake_word = Some(WakeWordSetting::Table(WakeWordTable::from(cfg)));
    }

    pub fn validate(&self) -> Result<()> {
        self.actions.validate()?;
        if let Some(radius) = self.bar_corner_radius {
            ensure!(
                radius <= MAX_BAR_CORNER_RADIUS,
                "Use bar_corner_radius between 0 and {MAX_BAR_CORNER_RADIUS}"
            );
        }
        if let Some(effort) = &self.reasoning_effort {
            ensure!(
                REASONING_EFFORTS.contains(&effort.as_str()),
                "Use reasoning_effort of none, xlow, low, medium, high, or xhigh"
            );
        }
        if let Some(ms) = self.windows_input_grace_ms {
            ensure!(
                ms <= 10000,
                "Use windows_input_grace_ms between 0 and 10000"
            );
        }
        if let Some(fps) = self.fps {
            ensure!(
                fps.is_finite()
                    && fps > 0.0
                    && fps <= 30.0
                    && Duration::try_from_secs_f64(1.0 / fps).is_ok(),
                "Use a positive frame rate up to 30"
            );
        }
        if let Some(seconds) = self.timeout {
            ensure!(
                Duration::try_from_secs_f64(seconds).is_ok_and(
                    |d| !d.is_zero() && std::time::Instant::now().checked_add(d).is_some()
                ),
                "Use a positive, finite timeout"
            );
        }
        ensure!(
            self.idle_timeout != Some(0),
            "Use a positive idle_timeout, or remove it to turn it off"
        );
        if let Some(monitors) = &self.monitors {
            monitors.validate()?;
        }
        if let Some(device) = &self.mic_device {
            validate_device_name(device)?;
        }
        if let Some(device) = &self.speaker_device {
            validate_device_name(device)?;
        }
        self.resolved_wake_config().validate()?;
        if let Some(planner) = &self.planner {
            planner.validate()?;
        }
        if let Some(proxy) = &self.rtc_http_proxy {
            parse_rtc_http_proxy(proxy)?;
        }
        Ok(())
    }

    pub fn parse_str(content: &str, path: &Path) -> Result<Self> {
        let parsed = match explicit_format(path) {
            Some(ConfigFormat::Json) => serde_json::from_str::<Self>(content)
                .with_context(|| format!("Parsing JSON config {}", path.display()))?,
            Some(ConfigFormat::Toml) => toml::from_str::<Self>(content)
                .with_context(|| format!("Parsing TOML config {}", path.display()))?,
            None => {
                if content.trim_start().starts_with('{') {
                    serde_json::from_str::<Self>(content)
                        .or_else(|_| toml::from_str::<Self>(content))
                        .with_context(|| format!("Parsing {}", path.display()))?
                } else {
                    toml::from_str::<Self>(content)
                        .or_else(|_| serde_json::from_str::<Self>(content))
                        .with_context(|| format!("Parsing {}", path.display()))?
                }
            }
        };
        parsed.validate()?;
        Ok(parsed)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let content =
            std::fs::read_to_string(path).with_context(|| format!("Reading {}", path.display()))?;
        Self::parse_str(&content, path)
    }

    pub fn to_formatted_string(&self, format: ConfigFormat) -> Result<String> {
        self.validate()?;
        match format {
            ConfigFormat::Toml => {
                let mut out =
                    toml::to_string_pretty(self).context("Serializing configuration as TOML")?;
                if !out.is_empty() && !out.ends_with('\n') {
                    out.push('\n');
                }
                Ok(out)
            }
            ConfigFormat::Json => {
                let mut out = serde_json::to_string_pretty(self)
                    .context("Serializing configuration as JSON")?;
                out.push('\n');
                Ok(out)
            }
        }
    }

    /// Atomically validate and write this config to `path`.
    pub fn save_to_path(&self, path: &Path) -> Result<()> {
        let format = save_format_for_path(path);
        let rendered = self.to_formatted_string(format)?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Creating config directory {}", parent.display()))?;
        let mut temp = NamedTempFile::new_in(parent)
            .with_context(|| format!("Creating temporary file in {}", parent.display()))?;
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

pub fn default_config_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".config"))
            })
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
    }
}

/// Directory for ephemeral per-user state files (`$XDG_STATE_HOME/freefall` on Unix,
/// `%LOCALAPPDATA%\freefall` on Windows).
pub fn default_state_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("state"))
            })
            .map(|dir| dir.join("freefall"))
    }
    #[cfg(not(windows))]
    {
        env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state")))
            .map(|dir| dir.join("freefall"))
    }
}

pub fn default_toml_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join("freefall").join(CONFIG_TOML_NAME))
}

pub fn legacy_json_path() -> Option<PathBuf> {
    default_config_dir().map(|dir| dir.join("freefall").join(LEGACY_JSON_NAME))
}

pub fn resolve_load_path_in(config_dir: Option<&Path>, explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    let dir = config_dir?.join("freefall");
    let toml_path = dir.join(CONFIG_TOML_NAME);
    if toml_path.symlink_metadata().is_ok() {
        return Some(toml_path);
    }
    let json_path = dir.join(LEGACY_JSON_NAME);
    if json_path.symlink_metadata().is_ok() {
        return Some(json_path);
    }
    None
}

pub fn resolve_load_path(explicit: Option<&Path>) -> Option<PathBuf> {
    resolve_load_path_in(default_config_dir().as_deref(), explicit)
}

/// Target file for automatic writes: explicit `--config`/`--session-config` if provided,
/// otherwise `$XDG_CONFIG_HOME/freefall/config.toml` (or `%APPDATA%\freefall\config.toml`).
pub fn resolve_save_path_in(config_dir: Option<&Path>, explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    config_dir
        .map(|dir| dir.join("freefall").join(CONFIG_TOML_NAME))
        .context("Could not determine configuration directory")
}

pub fn resolve_save_path(explicit: Option<&Path>) -> Result<PathBuf> {
    resolve_save_path_in(default_config_dir().as_deref(), explicit)
}

pub fn explicit_format(path: &Path) -> Option<ConfigFormat> {
    let ext = path.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("json") {
        Some(ConfigFormat::Json)
    } else if ext.eq_ignore_ascii_case("toml") {
        Some(ConfigFormat::Toml)
    } else {
        None
    }
}

pub fn save_format_for_path(path: &Path) -> ConfigFormat {
    explicit_format(path).unwrap_or(ConfigFormat::Toml)
}

pub fn display_path(path: &Path) -> String {
    #[cfg(not(windows))]
    if let Some(home) = env::var_os("HOME")
        && let Ok(rel) = path.strip_prefix(Path::new(&home))
    {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}

/// Split a command string into argv tokens with basic single/double-quote support.
pub fn parse_argv(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\'
                    && let Some(&next) = chars.peek()
                    && matches!(next, '"' | '\\')
                {
                    current.push(chars.next().unwrap());
                } else {
                    current.push(ch);
                }
            }
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_token = true;
                    } else {
                        bail!("Trailing backslash in command");
                    }
                }
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
            Some(_) => unreachable!(),
        }
    }
    if quote.is_some() {
        bail!("Unclosed quote in command");
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

/// Format an argv slice into a single editable command line that round-trips via `parse_argv`.
pub fn format_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.is_empty()
                || arg
                    .chars()
                    .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'))
            {
                let escaped = arg.replace('\\', "\\\\").replace('"', "\\\"");
                format!("\"{escaped}\"")
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parse the loopback HTTP CONNECT proxy used for native ICE-TCP.
pub fn parse_rtc_http_proxy(value: &str) -> Result<SocketAddrV4> {
    let value = value.trim();
    let addr = value.strip_prefix("http://").unwrap_or(value);
    let addr = addr.strip_suffix('/').unwrap_or(addr);
    let proxy = addr
        .parse::<SocketAddrV4>()
        .ok()
        .filter(|proxy| proxy.ip().is_loopback() && proxy.port() != 0)
        .with_context(|| {
            format!(
                "Use a loopback HTTP proxy such as 127.0.0.1:8080 for the RTC proxy, not {value:?}"
            )
        })?;
    Ok(proxy)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Action;

    #[test]
    fn toml_and_json_round_trip_all_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut cfg = ConfigFile {
            bar_theme: Some(BarTheme::Dark),
            bar_corner_radius: Some(12),
            close_to_tray: None,
            log_details: Some(true),
            windows_show_hotkey: Some("Ctrl+Alt+F".into()),
            windows_stop_hotkey: Some("Ctrl+Alt+S".into()),
            auto_update: Some(false),
            mic: Some(true),
            mic_device: Some("alsa_input.usb-Blue_Yeti-00.mono-fallback".into()),
            system_audio: Some(true),
            overlay: Some(false),
            typewriter: Some(true),
            task_memory: Some(true),
            windows_input_grace_ms: Some(2500),
            hyprland_bindings: Some(false),
            portal_input: Some(PortalInputMode::Dbus),
            monitors: Some(Monitors::All),
            auto_connect: Some(true),
            play_audio: Some(true),
            speaker_device: Some("alsa_output.pci-0000_00_1f.3.analog-stereo".into()),
            speak_labels: Some(true),
            usage_reminders: Some(true),
            reasoning_effort: Some("medium".into()),
            fps: Some(15.0),
            timeout: Some(120.0),
            idle_timeout: Some(180),
            context: Some("Be brief.".into()),
            wake_word: None,
            planner: Some(PlannerConfig {
                enabled: true,
                mode: PlannerMode::Continuous,
                tools: PlannerTools::Full,
                instructions: "Keep the queue moving.".into(),
                brief: "Review urgent items first.".into(),
                ..Default::default()
            }),
            rtc_http_proxy: Some("127.0.0.1:8080".into()),
            ios_wda_url: Some("http://127.0.0.1:8100".into()),
            ios_mjpeg_url: Some("off".into()),
            ios_usb: Some(true),
            ios_wda_bundle_id: Some("ai.railbird.WebDriverAgentRunner.xctrunner".into()),
            ios_view: Some(IosView::Text),
            webos_url: Some("192.168.0.67".into()),
            webos_key: Some("test-key".into()),
            webos_mjpeg_url: Some("off".into()),
            webos_toasts: Some(false),
            windows_action_speed: Some(ActionSpeed::Balanced),
            actions: Actions::default(),
        };
        cfg.set_wake_config(&WakeConfig {
            enabled: true,
            start_phrases: vec!["hey freefall".into(), "ok freefall".into()],
            stop_phrases: vec!["stop freefall".into()],
            threshold: 0.35,
            chimes: false,
            model_dir: Some(PathBuf::from("/tmp/kws")),
        });
        cfg.actions.insert(
            "workspace 10".into(),
            Action {
                description: "Switch to workspace 10".into(),
                argv: vec![
                    "hyprctl".into(),
                    "dispatch".into(),
                    "workspace".into(),
                    "10".into(),
                ],
            },
        );

        let toml_path = dir.path().join("config.toml");
        cfg.save_to_path(&toml_path)?;
        let raw_toml = std::fs::read_to_string(&toml_path)?;
        assert!(raw_toml.contains("bar_theme = \"dark\""));
        assert!(raw_toml.contains("task_memory = true"));
        assert!(raw_toml.contains("mic_device = \"alsa_input.usb-Blue_Yeti-00.mono-fallback\""));
        assert!(
            raw_toml.contains("speaker_device = \"alsa_output.pci-0000_00_1f.3.analog-stereo\"")
        );
        assert!(raw_toml.contains("portal_input = \"dbus\""));
        assert!(raw_toml.contains("monitors = \"all\""));
        assert!(raw_toml.contains("threshold = 0.35"));
        assert!(raw_toml.contains("[actions.\"workspace 10\"]"));
        assert!(raw_toml.contains("rtc_http_proxy = \"127.0.0.1:8080\""));
        let loaded_toml = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(loaded_toml, cfg);

        let json_path = dir.path().join("session.json");
        cfg.save_to_path(&json_path)?;
        let loaded_json = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(loaded_json, cfg);
        Ok(())
    }

    #[test]
    fn bar_corner_radius_requires_whole_logical_pixels_within_the_bar() -> Result<()> {
        let path = Path::new("config.toml");
        for radius in [0, 12, 25] {
            let cfg = ConfigFile::parse_str(&format!("bar_corner_radius = {radius}"), path)?;
            assert_eq!(cfg.bar_corner_radius, Some(radius));
        }
        for invalid in ["-1", "26", "9999999999", "1.5", "nan", "inf"] {
            let input = format!("bar_corner_radius = {invalid}");
            assert!(ConfigFile::parse_str(&input, path).is_err(), "{input}");
        }
        Ok(())
    }

    #[test]
    fn invalid_config_values_are_rejected() {
        let bad_effort = ConfigFile {
            reasoning_effort: Some("extreme".into()),
            ..Default::default()
        };
        assert!(bad_effort.validate().is_err());

        let bad_fps = ConfigFile {
            fps: Some(0.0),
            ..Default::default()
        };
        assert!(bad_fps.validate().is_err());

        let bad_timeout = ConfigFile {
            timeout: Some(-5.0),
            ..Default::default()
        };
        assert!(bad_timeout.validate().is_err());

        let bad_idle_timeout = ConfigFile {
            idle_timeout: Some(0),
            ..Default::default()
        };
        assert!(bad_idle_timeout.validate().is_err());

        let bad_mic_device = ConfigFile {
            mic_device: Some("bad\ndevice".into()),
            ..Default::default()
        };
        assert!(bad_mic_device.validate().is_err());

        let bad_speaker_device = ConfigFile {
            speaker_device: Some("bad\0speaker".into()),
            ..Default::default()
        };
        assert!(bad_speaker_device.validate().is_err());

        for planner in [
            PlannerConfig {
                reasoning_effort: String::new(),
                ..Default::default()
            },
            PlannerConfig {
                service_tier: "Fast mode".into(),
                ..Default::default()
            },
        ] {
            assert!(planner.validate().is_err(), "{planner:?}");
        }

        for bad in [
            "10.0.0.2:8080",
            "127.0.0.1:0",
            "localhost:8080",
            "https://127.0.0.1:8080",
            "",
        ] {
            let bad_proxy = ConfigFile {
                rtc_http_proxy: Some(bad.into()),
                ..Default::default()
            };
            assert!(bad_proxy.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn planner_fast_tier_is_sent_as_priority() {
        let tier = |service_tier: &str| {
            PlannerConfig {
                service_tier: service_tier.into(),
                ..Default::default()
            }
            .request_service_tier()
            .map(str::to_owned)
        };
        assert_eq!(tier(""), None);
        assert_eq!(tier("default"), None);
        assert_eq!(tier("fast").as_deref(), Some("priority"));
        assert_eq!(tier("ultrafast").as_deref(), Some("ultrafast"));
    }

    #[test]
    fn rtc_http_proxy_accepts_plain_and_http_url_forms() -> Result<()> {
        let expected: SocketAddrV4 = "127.0.0.1:8080".parse()?;
        for value in [
            "127.0.0.1:8080",
            " http://127.0.0.1:8080/ ",
            "http://127.0.0.1:8080",
        ] {
            assert_eq!(parse_rtc_http_proxy(value)?, expected);
        }
        assert_eq!(
            parse_rtc_http_proxy("127.0.0.2:3128")?,
            "127.0.0.2:3128".parse::<SocketAddrV4>()?
        );
        Ok(())
    }

    #[test]
    fn argv_parser_and_formatter_round_trip() -> Result<()> {
        let cases = [
            vec!["hyprctl", "dispatch", "workspace", "10"],
            vec!["sh", "-c", "echo \"hello world\""],
            vec!["notify-send", "Title with spaces", "a\\b"],
        ];
        for case in cases {
            let expected: Vec<String> = case.into_iter().map(String::from).collect();
            let formatted = format_argv(&expected);
            let parsed = parse_argv(&formatted)?;
            assert_eq!(parsed, expected);
        }
        assert!(parse_argv("echo \"unclosed").is_err());
        assert!(parse_argv("echo trailing\\").is_err());
        Ok(())
    }

    #[test]
    fn xdg_discovery_prefers_config_toml_and_falls_back_to_session_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let freefall_dir = dir.path().join("freefall");
        let toml_path = freefall_dir.join(CONFIG_TOML_NAME);
        let json_path = freefall_dir.join(LEGACY_JSON_NAME);

        // Neither file exists yet.
        assert_eq!(resolve_load_path_in(Some(dir.path()), None), None);
        assert_eq!(resolve_save_path_in(Some(dir.path()), None)?, toml_path);

        // Legacy session.json is picked up as fallback.
        std::fs::create_dir_all(&freefall_dir)?;
        std::fs::write(&json_path, r#"{"context":"from json"}"#)?;
        assert_eq!(
            resolve_load_path_in(Some(dir.path()), None),
            Some(json_path.clone())
        );
        // Saves still target config.toml by default.
        assert_eq!(resolve_save_path_in(Some(dir.path()), None)?, toml_path);

        // Once config.toml exists, it takes precedence over session.json.
        std::fs::write(&toml_path, "context = \"from toml\"\n")?;
        assert_eq!(
            resolve_load_path_in(Some(dir.path()), None),
            Some(toml_path.clone())
        );

        // Explicit path always wins for both load and save.
        let custom = dir.path().join("custom.json");
        assert_eq!(
            resolve_load_path_in(Some(dir.path()), Some(&custom)),
            Some(custom.clone())
        );
        assert_eq!(
            resolve_save_path_in(Some(dir.path()), Some(&custom))?,
            custom
        );
        Ok(())
    }

    #[test]
    fn extensionless_config_parses_both_toml_and_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_no_ext = dir.path().join("myconfig");
        std::fs::write(&toml_no_ext, "bar_theme = \"dark\"\nfps = 12.0\n")?;
        let parsed = ConfigFile::load_from_path(&toml_no_ext)?;
        assert_eq!(parsed.bar_theme, Some(BarTheme::Dark));
        assert_eq!(parsed.fps, Some(12.0));

        let json_no_ext = dir.path().join("myjson");
        std::fs::write(&json_no_ext, r#"{"bar_theme":"dark","fps":15}"#)?;
        let parsed = ConfigFile::load_from_path(&json_no_ext)?;
        assert_eq!(parsed.bar_theme, Some(BarTheme::Dark));
        assert_eq!(parsed.fps, Some(15.0));
        Ok(())
    }

    #[test]
    fn retired_close_to_tray_still_loads_and_is_dropped_on_save() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "close_to_tray = true\nmic = true\n")?;
        ConfigFile::load_from_path(&path)?.save_to_path(&path)?;
        let saved = std::fs::read_to_string(&path)?;
        assert!(saved.contains("mic = true"));
        assert!(!saved.contains("close_to_tray"));
        Ok(())
    }

    #[test]
    fn auto_update_round_trips_in_toml_and_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let toml_path = dir.path().join("config.toml");
        let cfg = ConfigFile {
            auto_update: Some(false),
            ..ConfigFile::default()
        };
        cfg.save_to_path(&toml_path)?;
        let reloaded = ConfigFile::load_from_path(&toml_path)?;
        assert_eq!(reloaded.auto_update, Some(false));

        let json_path = dir.path().join("session.json");
        std::fs::write(&json_path, r#"{"auto_update":true}"#)?;
        let parsed = ConfigFile::load_from_path(&json_path)?;
        assert_eq!(parsed.auto_update, Some(true));
        Ok(())
    }

    #[test]
    fn ios_view_rejects_unknown_values() {
        let err = ConfigFile::parse_str("ios_view = \"floating\"\n", Path::new("config.toml"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("floating"), "{err:#}");
    }
}
