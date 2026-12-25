use std::{
    collections::BTreeMap,
    env,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicU8, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use image::{ImageFormat, RgbImage, RgbaImage, codecs::jpeg::JpegEncoder, imageops::FilterType};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::watch;

use super::ios::IosCapture;
#[cfg(target_os = "linux")]
use super::portal::{PortalCapture, PortalOpenResult};
use super::webos::WebosCapture;
#[cfg(windows)]
use super::win_capture::{MonitorTarget, WinCapturer};
use crate::{
    cursor::Cursor,
    frame::{FrameEncoding, VideoFrame},
    ink::{LabelChip, View},
    options::{Monitors, executable},
    process::{command, output, run},
    protocol::Screen,
    renderer::Renderer,
};

mod hyprland;
use hyprland::HyprlandTiles;

pub type Dimensions = Arc<RwLock<(u32, u32)>>;
type Rect = (i32, i32, u32, u32);

/// The smallest rectangle around every output.
#[cfg(any(target_os = "linux", test))]
fn bounding_rect(outputs: &[(String, Rect)]) -> Option<Rect> {
    let (left, top, right, bottom) = outputs
        .iter()
        .map(|(_, rect)| rect_edges(*rect))
        .reduce(|a, b| (a.0.min(b.0), a.1.min(b.1), a.2.max(b.2), a.3.max(b.3)))?;
    Some((
        i32::try_from(left).ok()?,
        i32::try_from(top).ok()?,
        u32::try_from(right - left).ok()?,
        u32::try_from(bottom - top).ok()?,
    ))
}

/// Left, top, right and bottom edges, widened so the sums cannot overflow.
#[cfg(any(target_os = "linux", test))]
fn rect_edges((x, y, w, h): Rect) -> (i64, i64, i64, i64) {
    let (x, y) = (i64::from(x), i64::from(y));
    (x, y, x + i64::from(w), y + i64::from(h))
}

const WAYLAND_CAPTURE_AUTO: u8 = 0;
const WAYLAND_CAPTURE_GRIM: u8 = 1;
const WAYLAND_CAPTURE_XCAP: u8 = 2;
const GRIM_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compositor {
    Hyprland,
    Sway,
    Niri,
    Umbriel,
    GnomeWayland,
    KdeWayland,
    GenericWayland,
    X11,
    Windows,
    None,
}

impl Compositor {
    pub fn is_wayland(self) -> bool {
        matches!(
            self,
            Self::Hyprland
                | Self::Sway
                | Self::Niri
                | Self::Umbriel
                | Self::GnomeWayland
                | Self::KdeWayland
                | Self::GenericWayland
        )
    }

    pub fn uses_wayland_layer_shell(self) -> bool {
        self.is_wayland() && self != Self::GnomeWayland
    }

    pub fn uses_portal(self) -> bool {
        matches!(self, Self::GnomeWayland | Self::KdeWayland)
    }
}

fn env_non_empty(key: &str) -> bool {
    env::var_os(key).is_some_and(|v| !v.is_empty())
}

fn env_string(key: &str) -> Option<String> {
    env::var(key).ok().filter(|v| !v.is_empty())
}

#[derive(Default)]
struct DisplayEnv<'a> {
    has_swaysock: bool,
    has_hyprland_sig: bool,
    has_hyprctl: bool,
    has_niri_socket: bool,
    has_niri: bool,
    has_umbriel_socket: bool,
    has_umbriel: bool,
    has_wayland_display: bool,
    has_x11_display: bool,
    xdg_current_desktop: Option<&'a str>,
    desktop_session: Option<&'a str>,
}

#[cfg(target_os = "linux")]
fn matching_sockets(display: &std::path::Path, ipc: &std::path::Path) -> Result<bool> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, UCred, connect, socket_with,
        sockopt::socket_peercred,
    };
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
        path::Path,
    };

    fn peer(path: &Path) -> Result<UCred> {
        // Setting O_NONBLOCK after connect would hang on a full listen queue.
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        connect(&fd, &SocketAddrUnix::new(path)?)?;
        Ok(socket_peercred(&fd)?)
    }

    let a = fs::metadata(display)?;
    let b = fs::metadata(ipc)?;
    if !a.file_type().is_socket()
        || !b.file_type().is_socket()
        || (a.dev(), a.ino()) == (b.dev(), b.ino())
    {
        return Ok(false);
    }

    let a = peer(display)?;
    let b = peer(ipc)?;
    Ok(a.pid.as_raw_nonzero().get() > 0 && a.pid == b.pid && a.uid == b.uid)
}

fn niri_socket_present() -> Option<bool> {
    let path = env::var_os("NIRI_SOCKET").filter(|path| !path.is_empty())?;
    #[cfg(target_os = "linux")]
    {
        use std::path::PathBuf;
        let Some(display) = env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty()) else {
            return Some(false);
        };
        if env::var_os("WAYLAND_SOCKET").is_some() {
            return Some(false);
        }
        let mut display = PathBuf::from(display);
        if !display.is_absolute() {
            let Some(dir) = env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty()) else {
                return Some(false);
            };
            display = PathBuf::from(dir).join(display);
        }
        Some(matching_sockets(&display, path.as_ref()).unwrap_or(false))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        Some(false)
    }
}

fn umbriel_socket_present() -> Option<bool> {
    let explicit = env::var_os("UMBRIEL_SOCKET").filter(|path| !path.is_empty());
    #[cfg(target_os = "linux")]
    {
        use std::path::PathBuf;
        let Some(display_os) = env::var_os("WAYLAND_DISPLAY").filter(|d| !d.is_empty()) else {
            return explicit.map(|_| false);
        };
        if env::var_os("WAYLAND_SOCKET").is_some() {
            return explicit.map(|_| false);
        }
        let mut display = PathBuf::from(&display_os);
        let dir = env::var_os("XDG_RUNTIME_DIR").filter(|d| !d.is_empty());
        if !display.is_absolute() {
            let Some(ref dir) = dir else {
                return explicit.map(|_| false);
            };
            display = PathBuf::from(dir).join(display);
        }
        let path = if let Some(path) = explicit {
            PathBuf::from(path)
        } else {
            let dir = dir?;
            let display_str = display_os.to_str()?;
            if display_str.contains('/') {
                return None;
            }
            let derived = PathBuf::from(dir).join(format!("umbriel-{display_str}.sock"));
            if !derived.exists() {
                return None;
            }
            derived
        };
        Some(matching_sockets(&display, &path).unwrap_or(false))
    }
    #[cfg(not(target_os = "linux"))]
    {
        explicit.map(|_| false)
    }
}

#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct DisplayInfo {
    pub compositor: Compositor,
    pub niri_socket: Option<bool>,
    pub umbriel_socket: Option<bool>,
}

pub(crate) fn current_compositor() -> Compositor {
    display_info().compositor
}

pub(crate) fn display_info() -> DisplayInfo {
    let niri_socket = niri_socket_present();
    let umbriel_socket = umbriel_socket_present();
    let compositor = detect_compositor(DisplayEnv {
        has_swaysock: env_non_empty("SWAYSOCK"),
        has_hyprland_sig: env_non_empty("HYPRLAND_INSTANCE_SIGNATURE"),
        has_hyprctl: executable("hyprctl").is_some(),
        has_niri_socket: niri_socket == Some(true),
        has_niri: executable("niri").is_some(),
        has_umbriel_socket: umbriel_socket == Some(true),
        has_umbriel: executable("umbriel").is_some(),
        has_wayland_display: env_non_empty("WAYLAND_DISPLAY"),
        has_x11_display: env_non_empty("DISPLAY"),
        xdg_current_desktop: env_string("XDG_CURRENT_DESKTOP").as_deref(),
        desktop_session: env_string("DESKTOP_SESSION").as_deref(),
    });
    DisplayInfo {
        compositor,
        niri_socket,
        umbriel_socket,
    }
}

fn desktop_matches(value: Option<&str>, needle: &str) -> bool {
    value.is_some_and(|raw| {
        raw.split(':').any(|part| {
            let trimmed = part.trim();
            trimmed.eq_ignore_ascii_case(needle)
                || trimmed
                    .to_ascii_lowercase()
                    .starts_with(&needle.to_ascii_lowercase())
        })
    })
}

fn detect_compositor(env: DisplayEnv<'_>) -> Compositor {
    let desktop = |name| {
        desktop_matches(env.xdg_current_desktop, name) || desktop_matches(env.desktop_session, name)
    };
    if env.has_swaysock {
        Compositor::Sway
    } else if env.has_hyprland_sig && env.has_hyprctl {
        Compositor::Hyprland
    } else if env.has_wayland_display && env.has_niri_socket && env.has_niri {
        Compositor::Niri
    } else if env.has_wayland_display && env.has_umbriel_socket && env.has_umbriel {
        Compositor::Umbriel
    } else if env.has_wayland_display {
        if desktop("gnome") {
            Compositor::GnomeWayland
        } else if desktop("kde") || desktop("plasma") {
            Compositor::KdeWayland
        } else {
            Compositor::GenericWayland
        }
    } else if env.has_x11_display {
        Compositor::X11
    } else {
        Compositor::None
    }
}

pub(crate) fn scale_screen(width: u32, height: u32) -> Result<Screen> {
    ensure!(
        (1..=65536).contains(&width) && (1..=65536).contains(&height),
        "Invalid monitor size"
    );
    let scaled_width = (f64::from(width) * 720.0 / f64::from(height)).round() as u32;
    ensure!(
        (2..=8192).contains(&scaled_width),
        "Unsupported display aspect ratio"
    );
    Ok(Screen {
        width: scaled_width.next_multiple_of(2),
        height: 720,
        ink: false,
    })
}

#[derive(Clone, Copy, Debug)]
struct MonitorGeometry {
    dimensions: (u32, u32),
    offset: (i32, i32),
    screen: Screen,
}

fn xcap_geometry(
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    scale_factor: f32,
    scale_to_pixels: bool,
) -> Result<MonitorGeometry> {
    let scale = if scale_to_pixels && scale_factor.is_finite() && scale_factor > 0.0 {
        f64::from(scale_factor)
    } else {
        1.0
    };
    let w = (f64::from(width) * scale).round() as u32;
    let h = (f64::from(height) * scale).round() as u32;
    let offset = (
        (f64::from(x) * scale).round() as i32,
        (f64::from(y) * scale).round() as i32,
    );
    let screen = scale_screen(w, h)?;
    Ok(MonitorGeometry {
        dimensions: (w, h),
        offset,
        screen,
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub enum OutputTransform {
    Normal,
    #[serde(rename = "90")]
    Rotate90,
    #[serde(rename = "180")]
    Rotate180,
    #[serde(rename = "270")]
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

pub(super) struct GrimOutput<'a> {
    compositor: Compositor,
    name: &'a str,
    offset: (i32, i32),
    dimensions: (u32, u32),
    screen: Screen,
    transform: OutputTransform,
}

/// One output of a capture that spans several outputs, in logical layout coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputRect {
    pub name: String,
    pub rect: Rect,
    pub focused: bool,
}

/// Metadata for an active Windows display in physical virtual-desktop coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowsMonitorInfo {
    pub index: usize,
    pub id: u32,
    pub device_name: String,
    pub friendly_name: String,
    pub rect: Rect,
    pub scale_percent: u32,
    pub is_primary: bool,
}

impl WindowsMonitorInfo {
    pub fn short_device_name(&self) -> &str {
        self.device_name
            .strip_prefix(r"\\.\")
            .unwrap_or(&self.device_name)
    }

    pub fn clean_friendly_name(&self) -> Option<&str> {
        let trimmed = self.friendly_name.trim();
        if trimmed.is_empty()
            || trimmed.starts_with("Unknown Monitor")
            || trimmed.eq_ignore_ascii_case("Generic PnP Monitor")
        {
            None
        } else {
            Some(trimmed)
        }
    }

    pub fn display_label(&self) -> String {
        let short = self.short_device_name();
        match self.clean_friendly_name() {
            Some(friendly) if !friendly.eq_ignore_ascii_case(short) => {
                format!("{short} ({friendly})")
            }
            _ => short.to_owned(),
        }
    }

    pub fn selector_value(&self) -> String {
        self.short_device_name().to_owned()
    }

    pub fn summary(&self) -> String {
        let (x, y, w, h) = self.rect;
        let primary = if self.is_primary { ", primary" } else { "" };
        format!(
            "#{} {} ({w}x{h} at ({x}, {y}), {}%{primary})",
            self.index,
            self.display_label(),
            self.scale_percent
        )
    }
}

pub(crate) fn normalize_windows_monitors(raw: Vec<WindowsMonitorInfo>) -> Vec<WindowsMonitorInfo> {
    let mut active: Vec<_> = raw
        .into_iter()
        .filter(|m| m.rect.2 > 0 && m.rect.3 > 0)
        .collect();
    active.sort_by(|a, b| {
        (!a.is_primary)
            .cmp(&(!b.is_primary))
            .then_with(|| a.rect.0.cmp(&b.rect.0))
            .then_with(|| a.rect.1.cmp(&b.rect.1))
            .then_with(|| a.device_name.cmp(&b.device_name))
    });
    for (i, monitor) in active.iter_mut().enumerate() {
        monitor.index = i + 1;
    }
    active
}

pub(crate) fn select_windows_monitors(
    monitors: &[WindowsMonitorInfo],
    selection: &Monitors,
) -> Result<Vec<WindowsMonitorInfo>> {
    ensure!(!monitors.is_empty(), "No monitor reported by xcap");
    match selection {
        Monitors::Focused | Monitors::Primary => {
            let target = monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first())
                .context("No monitor reported by xcap")?;
            Ok(vec![target.clone()])
        }
        Monitors::All => Ok(monitors.to_vec()),
        Monitors::Select(selector) => {
            let trimmed = selector.trim();
            ensure!(!trimmed.is_empty(), "Monitor selector cannot be empty");
            if let Some(found) = monitors
                .iter()
                .find(|m| m.device_name.eq_ignore_ascii_case(trimmed))
                .or_else(|| {
                    monitors
                        .iter()
                        .find(|m| m.short_device_name().eq_ignore_ascii_case(trimmed))
                })
                .or_else(|| {
                    monitors
                        .iter()
                        .find(|m| m.display_label().eq_ignore_ascii_case(trimmed))
                })
            {
                return Ok(vec![found.clone()]);
            }
            if trimmed.chars().all(|c| c.is_ascii_digit())
                && let Ok(index) = trimmed.parse::<usize>()
            {
                if let Some(found) = monitors.iter().find(|m| m.index == index) {
                    return Ok(vec![found.clone()]);
                }
                let available = monitors
                    .iter()
                    .map(WindowsMonitorInfo::summary)
                    .collect::<Vec<_>>()
                    .join("; ");
                bail!("Monitor index {index} out of range; available monitors: {available}");
            }
            // Two connected displays can have the same model name. Never
            // silently share the first one when the selector is ambiguous.
            let mut matches: Vec<_> = monitors
                .iter()
                .filter(|m| m.friendly_name.trim().eq_ignore_ascii_case(trimmed))
                .collect();
            if matches.is_empty() {
                let needle = trimmed.to_ascii_lowercase();
                matches.extend(monitors.iter().filter(|m| {
                    m.friendly_name.to_ascii_lowercase().contains(&needle)
                        || m.display_label().to_ascii_lowercase().contains(&needle)
                }));
            }
            match matches.as_slice() {
                [only] => Ok(vec![(*only).clone()]),
                [] => {
                    let available = monitors
                        .iter()
                        .map(WindowsMonitorInfo::summary)
                        .collect::<Vec<_>>()
                        .join("; ");
                    bail!("Windows monitor {trimmed:?} not found; available monitors: {available}");
                }
                many => {
                    let matched = many
                        .iter()
                        .map(|m| m.summary())
                        .collect::<Vec<_>>()
                        .join("; ");
                    bail!("Windows monitor selector {trimmed:?} is ambiguous; matches: {matched}");
                }
            }
        }
    }
}

struct WindowsCaptureTarget {
    device_name: String,
    #[cfg(windows)]
    rect: Rect,
    #[cfg(windows)]
    capturer: Mutex<WinCapturer>,
}

impl WindowsCaptureTarget {
    #[cfg_attr(not(windows), allow(unused_variables))]
    fn new(device_name: String, id: u32, rect: Rect) -> Self {
        Self {
            #[cfg(windows)]
            capturer: Mutex::new(WinCapturer::new(
                MonitorTarget {
                    id,
                    offset: (rect.0, rect.1),
                    dimensions: (rect.2, rect.3),
                },
                Some(device_name.clone()),
            )),
            #[cfg(windows)]
            rect,
            device_name,
        }
    }

    #[cfg(windows)]
    fn lock(&self) -> Result<std::sync::MutexGuard<'_, WinCapturer>> {
        self.capturer
            .lock()
            .map_err(|_| anyhow::anyhow!("Windows capture lock poisoned"))
    }
}

#[derive(Clone)]
pub struct Monitor {
    pub transform: OutputTransform,
    pub compositor: Compositor,
    pub output: Option<String>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    pub offset: (i32, i32),
    pub dimensions: Dimensions,
    pub screen: Screen,
    /// Outputs inside `logical_rect` when one capture spans several of them.
    pub outputs: Vec<OutputRect>,
    /// Live virtual-desktop origin for single-monitor Windows capture after display changes.
    windows_offset: Option<Arc<RwLock<(i32, i32)>>>,
    /// Windows display targets (one for single-monitor, multiple for `--monitors all`).
    windows_targets: Arc<[WindowsCaptureTarget]>,
    #[cfg(not(windows))]
    xcap: Option<xcap::Monitor>,
    #[cfg(target_os = "linux")]
    portal: Option<PortalCapture>,
    #[cfg(target_os = "linux")]
    pub(crate) x11: Option<Arc<super::x11::Desktop>>,
    hyprland_tiles: Option<Arc<Mutex<HyprlandTiles>>>,
    wayland_capture: Arc<AtomicU8>,
}

impl Monitor {
    pub(crate) fn default_for(compositor: Compositor) -> Self {
        Self {
            compositor,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: None,
            offset: (0, 0),
            dimensions: Arc::new(RwLock::new((1280, 720))),
            screen: Screen {
                width: 1280,
                height: 720,
                ink: false,
            },
            outputs: Vec::new(),
            windows_offset: None,
            windows_targets: Arc::default(),
            #[cfg(not(windows))]
            xcap: None,
            #[cfg(target_os = "linux")]
            portal: None,
            #[cfg(target_os = "linux")]
            x11: None,
            hyprland_tiles: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn from_portal(compositor: Compositor, opened: &PortalOpenResult) -> Self {
        let offset = opened.logical_rect.map_or((0, 0), |(x, y, _, _)| (x, y));
        Self {
            compositor,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: opened.logical_rect,
            offset,
            dimensions: Arc::new(RwLock::new(opened.dimensions)),
            screen: opened.screen,
            outputs: Vec::new(),
            windows_offset: None,
            windows_targets: Arc::default(),
            xcap: None,
            portal: Some(opened.capture.clone()),
            #[cfg(target_os = "linux")]
            x11: None,
            hyprland_tiles: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
        }
    }

    pub async fn detect(compositor: Compositor) -> Result<Self> {
        Self::detect_with(compositor, &Monitors::Focused).await
    }

    pub async fn detect_with(compositor: Compositor, monitors: &Monitors) -> Result<Self> {
        match compositor {
            Compositor::Hyprland => {
                let data = run("hyprctl", &["monitors", "-j"]).await?;
                Self::hyprland(&serde_json::from_str(&data)?, monitors)
            }
            Compositor::Niri => {
                let target = Self::focused_output().await?;
                if !target.is_null()
                    && let Some(output) = Self::niri(&target, None)?
                {
                    return Ok(Self::grim_output(output));
                }
                let data = run("niri", &["msg", "-j", "outputs"]).await?;
                Self::niri_outputs(&data)
            }
            Compositor::Umbriel => {
                let data = run("umbriel", &["outputs", "--json"]).await?;
                Self::umbriel(&serde_json::from_str(&data)?, monitors)
            }
            #[cfg(target_os = "linux")]
            Compositor::X11 => {
                let target = monitors.clone();
                let desktop =
                    tokio::task::spawn_blocking(move || super::x11::Desktop::open(&target))
                        .await??;
                let layout = &desktop.layout;
                let b = layout.bounds;
                println!(
                    "[LINUX] X11 {monitors} {}x{} at ({},{}) -> {}x{}",
                    b.width, b.height, b.x, b.y, layout.screen.width, layout.screen.height
                );
                Ok(Self {
                    offset: (b.x, b.y),
                    dimensions: Arc::new(RwLock::new(b.size())),
                    screen: layout.screen,
                    x11: Some(desktop),
                    ..Self::default_for(Compositor::X11)
                })
            }
            #[cfg(not(target_os = "linux"))]
            Compositor::X11 => {
                tokio::task::spawn_blocking(move || Self::detect_xcap_sync(Compositor::X11))
                    .await
                    .context("X11 monitor detection task failed")?
            }
            Compositor::GenericWayland => {
                match tokio::task::spawn_blocking(move || {
                    Self::detect_xcap_sync(Compositor::GenericWayland)
                })
                .await
                {
                    Ok(Ok(monitor)) => Ok(monitor),
                    _ => Ok(Self::default_for(Compositor::GenericWayland)),
                }
            }
            Compositor::GnomeWayland
            | Compositor::KdeWayland
            | Compositor::Sway
            | Compositor::Windows
            | Compositor::None => Ok(Self::default_for(compositor)),
        }
    }

    pub fn list_windows_sync() -> Result<Vec<WindowsMonitorInfo>> {
        let monitors = xcap::Monitor::all().context("Failed to enumerate monitors via xcap")?;
        let mut raw = Vec::with_capacity(monitors.len());
        for m in monitors {
            let Ok(width) = m.width() else { continue };
            let Ok(height) = m.height() else { continue };
            if width == 0 || height == 0 {
                continue;
            }
            let x = m.x().unwrap_or(0);
            let y = m.y().unwrap_or(0);
            let scale_factor = m.scale_factor().unwrap_or(1.0);
            let scale_percent = if scale_factor.is_finite() && scale_factor > 0.0 {
                (f64::from(scale_factor) * 100.0).round() as u32
            } else {
                100
            };
            let device_name = m.name().unwrap_or_else(|_| "unknown".to_owned());
            let friendly_name = m.friendly_name().unwrap_or_default();
            raw.push(WindowsMonitorInfo {
                index: 0,
                id: m.id().unwrap_or(0),
                device_name,
                friendly_name,
                rect: (x, y, width, height),
                scale_percent,
                is_primary: m.is_primary().unwrap_or(false),
            });
        }
        Ok(normalize_windows_monitors(raw))
    }

    #[cfg(windows)]
    pub async fn list_windows() -> Result<Vec<WindowsMonitorInfo>> {
        tokio::task::spawn_blocking(Self::list_windows_sync)
            .await
            .context("Windows monitor enumeration task failed")?
    }

    pub async fn detect_windows_with(monitors: &Monitors) -> Result<Self> {
        let selection = monitors.clone();
        tokio::task::spawn_blocking(move || {
            let list = Self::list_windows_sync()?;
            Self::from_windows_monitors(&list, &selection)
        })
        .await
        .context("Windows monitor detection task failed")?
    }

    pub(crate) fn from_windows_monitors(
        list: &[WindowsMonitorInfo],
        selection: &Monitors,
    ) -> Result<Self> {
        let normalized = normalize_windows_monitors(list.to_vec());
        let selected = select_windows_monitors(&normalized, selection)?;
        if selected.len() == 1 {
            let target = &selected[0];
            let (x, y, w, h) = target.rect;
            let screen = scale_screen(w, h)?;
            println!(
                "[WINDOWS] Windows monitor {}: {w}x{h} at ({x}, {y}) -> {}x{}",
                target.display_label(),
                screen.width,
                screen.height
            );
            return Ok(Self {
                compositor: Compositor::Windows,
                output: Some(target.device_name.clone()),
                transform: OutputTransform::Normal,
                logical_rect: Some((x, y, w, h)),
                offset: (x, y),
                dimensions: Arc::new(RwLock::new((w, h))),
                screen,
                outputs: Vec::new(),
                windows_offset: Some(Arc::new(RwLock::new((x, y)))),
                windows_targets: Arc::new([WindowsCaptureTarget::new(
                    target.device_name.clone(),
                    target.id,
                    target.rect,
                )]),
                #[cfg(not(windows))]
                xcap: None,
                #[cfg(target_os = "linux")]
                portal: None,
                #[cfg(target_os = "linux")]
                x11: None,
                hyprland_tiles: None,
                wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
            });
        }

        let edges = |(x, y, w, h): Rect| {
            let (x, y) = (i64::from(x), i64::from(y));
            (x, y, x + i64::from(w), y + i64::from(h))
        };
        let (left, top, right, bottom) = selected.iter().map(|m| edges(m.rect)).fold(
            (i64::MAX, i64::MAX, i64::MIN, i64::MIN),
            |(l, t, r, b), (x0, y0, x1, y1)| (l.min(x0), t.min(y0), r.max(x1), b.max(y1)),
        );
        let w = u32::try_from(right - left).context("Invalid Windows monitor layout")?;
        let h = u32::try_from(bottom - top).context("Invalid Windows monitor layout")?;
        let offset = (
            i32::try_from(left).context("Invalid Windows monitor layout")?,
            i32::try_from(top).context("Invalid Windows monitor layout")?,
        );
        let screen = scale_screen(w, h)?;
        let labels = selected
            .iter()
            .map(WindowsMonitorInfo::display_label)
            .collect::<Vec<_>>()
            .join("+");
        println!(
            "[WINDOWS] Windows monitors {labels}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        let outputs = selected
            .iter()
            .map(|m| OutputRect {
                name: m.display_label(),
                rect: m.rect,
                focused: m.is_primary,
            })
            .collect();
        let windows_targets = selected
            .iter()
            .map(|m| WindowsCaptureTarget::new(m.device_name.clone(), m.id, m.rect))
            .collect();
        Ok(Self {
            compositor: Compositor::Windows,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: Some((offset.0, offset.1, w, h)),
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
            outputs,
            windows_offset: None,
            windows_targets,
            #[cfg(not(windows))]
            xcap: None,
            #[cfg(target_os = "linux")]
            portal: None,
            #[cfg(target_os = "linux")]
            x11: None,
            hyprland_tiles: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
        })
    }

    pub(crate) fn windows_overlay_targets(&self) -> Vec<(Option<String>, Rect, Option<View>)> {
        if self.outputs.len() >= 2 {
            self.outputs
                .iter()
                .zip(self.views())
                .enumerate()
                .map(|(i, (output, (_, view)))| {
                    let device_name = self
                        .windows_targets
                        .get(i)
                        .map(|t| t.device_name.clone())
                        .or_else(|| Some(output.name.clone()));
                    (device_name, output.rect, Some(view))
                })
                .collect()
        } else {
            let (w, h) = *self.dimensions.read().unwrap();
            let offset = self
                .windows_offset
                .as_ref()
                .map_or(self.offset, |live| *live.read().unwrap());
            let device_name = self
                .windows_targets
                .first()
                .map(|t| t.device_name.clone())
                .or_else(|| self.output.clone());
            vec![(device_name, (offset.0, offset.1, w, h), None)]
        }
    }

    fn detect_xcap_sync(compositor: Compositor) -> Result<Self> {
        let monitors = xcap::Monitor::all().context("Failed to enumerate monitors via xcap")?;
        let target = monitors
            .iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .or_else(|| monitors.first())
            .context("No monitor reported by xcap")?
            .clone();
        let name = target.name().unwrap_or_else(|_| "unknown".to_owned());
        let width = target.width().context("Missing xcap monitor width")?;
        let height = target.height().context("Missing xcap monitor height")?;
        let x = target.x().unwrap_or(0);
        let y = target.y().unwrap_or(0);
        let scale_factor = target.scale_factor().unwrap_or(1.0);
        let MonitorGeometry {
            dimensions: (w, h),
            offset,
            screen,
        } = xcap_geometry(
            width,
            height,
            x,
            y,
            scale_factor,
            compositor == Compositor::X11,
        )?;
        let (tag, label) = match compositor {
            Compositor::Windows => ("WINDOWS", "Windows"),
            Compositor::X11 => ("LINUX", "X11"),
            _ => ("LINUX", "Wayland"),
        };
        println!(
            "[{tag}] {label} monitor {name}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        let windows_targets: Arc<[WindowsCaptureTarget]> =
            if cfg!(windows) || compositor == Compositor::Windows {
                Arc::new([WindowsCaptureTarget::new(
                    name,
                    target.id().unwrap_or(0),
                    (offset.0, offset.1, w, h),
                )])
            } else {
                Arc::default()
            };
        Ok(Self {
            compositor,
            output: None,
            transform: OutputTransform::Normal,
            logical_rect: None,
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
            outputs: Vec::new(),
            windows_offset: (compositor == Compositor::Windows)
                .then(|| Arc::new(RwLock::new(offset))),
            windows_targets,
            #[cfg(not(windows))]
            xcap: Some(target),
            #[cfg(target_os = "linux")]
            portal: None,
            #[cfg(target_os = "linux")]
            x11: None,
            hyprland_tiles: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_AUTO)),
        })
    }

    fn hyprland_rect(target: &Value) -> Result<(&str, Rect)> {
        let name = target["name"].as_str().context("Missing monitor name")?;
        let scale = target["scale"].as_f64().unwrap_or(1.0);
        ensure!(scale.is_finite() && scale > 0.0, "Invalid monitor scale");
        let dimension = |key: &str| -> Result<u32> {
            let d = (target[key].as_f64().context("Missing output size")? / scale).round() as u32;
            ensure!((1..=65536).contains(&d), "Invalid monitor size");
            Ok(d)
        };
        let (mut w, mut h) = (dimension("width")?, dimension("height")?);
        if target["transform"].as_u64().unwrap_or_default() % 2 == 1 {
            std::mem::swap(&mut w, &mut h);
        }
        let coordinate = |key: &str| -> Result<i32> {
            i32::try_from(target[key].as_i64().unwrap_or(0)).context("Invalid monitor position")
        };
        Ok((name, (coordinate("x")?, coordinate("y")?, w, h)))
    }

    fn hyprland(list: &Value, monitors: &Monitors) -> Result<Self> {
        let outputs = list.as_array().context("No Hyprland outputs")?;
        let target = outputs
            .iter()
            .find(|v| v["focused"] == true)
            .or_else(|| outputs.first())
            .context("No Hyprland monitor")?;
        let (name, (x, y, w, h)) = Self::hyprland_rect(target)?;
        match monitors {
            Monitors::Focused | Monitors::Primary => Ok(Self::grim_output(GrimOutput {
                compositor: Compositor::Hyprland,
                name,
                offset: (x, y),
                dimensions: (w, h),
                screen: scale_screen(w, h)?,
                transform: OutputTransform::Normal,
            })),
            Monitors::All => Self::hyprland_all(outputs, name),
            Monitors::Select(selector) => {
                let active: Vec<(&str, Rect)> = outputs
                    .iter()
                    .filter(|v| v["disabled"] != true)
                    .map(Self::hyprland_rect)
                    .collect::<Result<Vec<_>>>()?;
                let trimmed = selector.trim();
                let picked = active
                    .iter()
                    .find(|(out_name, _)| out_name.eq_ignore_ascii_case(trimmed))
                    .or_else(|| {
                        trimmed
                            .chars()
                            .all(|c| c.is_ascii_digit())
                            .then(|| trimmed.parse::<usize>().ok())
                            .flatten()
                            .and_then(|idx| idx.checked_sub(1).and_then(|i| active.get(i)))
                    });
                let Some((picked_name, (px, py, pw, ph))) = picked else {
                    let names: Vec<_> = active.iter().map(|(n, _)| *n).collect();
                    bail!(
                        "Hyprland monitor {trimmed:?} not found; available monitors: {}",
                        names.join(", ")
                    );
                };
                Ok(Self::grim_output(GrimOutput {
                    compositor: Compositor::Hyprland,
                    name: picked_name,
                    offset: (*px, *py),
                    dimensions: (*pw, *ph),
                    screen: scale_screen(*pw, *ph)?,
                    transform: OutputTransform::Normal,
                }))
            }
        }
    }

    fn umbriel_rect(target: &Value) -> Result<Option<(&str, Rect, bool)>> {
        if target["enabled"] == false {
            return Ok(None);
        }
        let name = target["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing Umbriel output name")?;
        let logical = target
            .get("logical_size")
            .and_then(Value::as_object)
            .context("Missing Umbriel output logical_size")?;
        let w = logical
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .context("Missing Umbriel output width")?;
        let h = logical
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .context("Missing Umbriel output height")?;
        if w == 0 || h == 0 {
            return Ok(None);
        }
        ensure!(
            (1..=65536).contains(&w) && (1..=65536).contains(&h),
            "Invalid Umbriel monitor size"
        );
        let pos = target.get("position").and_then(Value::as_object);
        let x = pos
            .and_then(|p| p.get("x"))
            .and_then(Value::as_i64)
            .map(|v| i32::try_from(v).context("Invalid Umbriel monitor position"))
            .transpose()?
            .unwrap_or(0);
        let y = pos
            .and_then(|p| p.get("y"))
            .and_then(Value::as_i64)
            .map(|v| i32::try_from(v).context("Invalid Umbriel monitor position"))
            .transpose()?
            .unwrap_or(0);
        let focused = target["focused"] == true;
        Ok(Some((name, (x, y, w, h), focused)))
    }

    fn umbriel(list: &Value, monitors: &Monitors) -> Result<Self> {
        let raw = list.as_array().context("No Umbriel outputs")?;
        let mut active: Vec<(&str, Rect, bool)> = Vec::new();
        for entry in raw {
            if let Some(parsed) = Self::umbriel_rect(entry)? {
                active.push(parsed);
            }
        }
        let (focused_name, (fx, fy, fw, fh), _) = active
            .iter()
            .find(|(_, _, focused)| *focused)
            .or_else(|| active.first())
            .copied()
            .context("No enabled Umbriel output")?;
        match monitors {
            Monitors::Focused | Monitors::Primary => Ok(Self::grim_output(GrimOutput {
                compositor: Compositor::Umbriel,
                name: focused_name,
                offset: (fx, fy),
                dimensions: (fw, fh),
                screen: scale_screen(fw, fh)?,
                transform: OutputTransform::Normal,
            })),
            Monitors::All => {
                if active.len() < 2 {
                    return Ok(Self::grim_output(GrimOutput {
                        compositor: Compositor::Umbriel,
                        name: focused_name,
                        offset: (fx, fy),
                        dimensions: (fw, fh),
                        screen: scale_screen(fw, fh)?,
                        transform: OutputTransform::Normal,
                    }));
                }
                let shown: Vec<(&str, Rect)> = active
                    .iter()
                    .map(|(name, rect, _)| (*name, *rect))
                    .collect();
                Self::layout(Compositor::Umbriel, &shown, focused_name)
            }
            Monitors::Select(selector) => {
                let trimmed = selector.trim();
                let picked = active
                    .iter()
                    .find(|(out_name, _, _)| out_name.eq_ignore_ascii_case(trimmed))
                    .or_else(|| {
                        trimmed
                            .chars()
                            .all(|c| c.is_ascii_digit())
                            .then(|| trimmed.parse::<usize>().ok())
                            .flatten()
                            .and_then(|idx| idx.checked_sub(1).and_then(|i| active.get(i)))
                    });
                let Some((picked_name, (px, py, pw, ph), _)) = picked else {
                    let names: Vec<_> = active.iter().map(|(n, _, _)| *n).collect();
                    bail!(
                        "Umbriel monitor {trimmed:?} not found; available monitors: {}",
                        names.join(", ")
                    );
                };
                Ok(Self::grim_output(GrimOutput {
                    compositor: Compositor::Umbriel,
                    name: picked_name,
                    offset: (*px, *py),
                    dimensions: (*pw, *ph),
                    screen: scale_screen(*pw, *ph)?,
                    transform: OutputTransform::Normal,
                }))
            }
        }
    }

    /// Map the bounding box of several outputs to one video frame.
    fn layout(compositor: Compositor, shown: &[(&str, Rect)], focused: &str) -> Result<Self> {
        let edges = |(x, y, w, h): Rect| {
            let (x, y) = (i64::from(x), i64::from(y));
            (x, y, x + i64::from(w), y + i64::from(h))
        };
        let (left, top, right, bottom) = shown.iter().map(|(_, rect)| edges(*rect)).fold(
            (i64::MAX, i64::MAX, i64::MIN, i64::MIN),
            |(l, t, r, b), (x0, y0, x1, y1)| (l.min(x0), t.min(y0), r.max(x1), b.max(y1)),
        );
        let w = u32::try_from(right - left).context("Invalid monitor layout")?;
        let h = u32::try_from(bottom - top).context("Invalid monitor layout")?;
        let offset = (
            i32::try_from(left).context("Invalid monitor layout")?,
            i32::try_from(top).context("Invalid monitor layout")?,
        );
        let names = shown.iter().map(|(n, _)| *n).collect::<Vec<_>>().join("+");
        let mut monitor = Self::grim_output(GrimOutput {
            compositor,
            name: &names,
            offset,
            dimensions: (w, h),
            screen: scale_screen(w, h)?,
            transform: OutputTransform::Normal,
        });
        monitor.output = None;
        monitor.outputs = shown
            .iter()
            .map(|(name, rect)| OutputRect {
                name: (*name).to_owned(),
                rect: *rect,
                focused: *name == focused,
            })
            .collect();
        Ok(monitor)
    }

    /// Where each output of a multi-output capture appears in the video.
    pub(crate) fn views(&self) -> Vec<(String, View)> {
        let Some((ux, uy, uw, uh)) = self.logical_rect else {
            return Vec::new();
        };
        let sx = self.screen.width as f32 / uw.max(1) as f32;
        let sy = self.screen.height as f32 / uh.max(1) as f32;
        self.outputs
            .iter()
            .map(|output| {
                let (x, y, w, h) = output.rect;
                let view = View {
                    x: (i64::from(x) - i64::from(ux)) as f32 * sx,
                    y: (i64::from(y) - i64::from(uy)) as f32 * sy,
                    width: w as f32 * sx,
                    height: h as f32 * sy,
                    status: output.focused,
                };
                (output.name.clone(), view)
            })
            .collect()
    }

    /// Give each output inside `logical_rect` its own view when the rectangle covers
    /// several outputs. KDE shares the whole workspace with RemoteDesktop and offers
    /// no monitor choice, so one overlay would otherwise stretch the workspace onto
    /// a single output.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn split_workspace(&mut self, outputs: &[(String, Rect)]) {
        let Some(stream) = self.logical_rect else {
            return;
        };
        // KDE omits a workspace stream's position, and fractional scaling can round its
        // size differently from the outputs. Match by size, as pointer mapping does.
        const ROUNDING: u32 = 2;
        let area = bounding_rect(outputs)
            .filter(|(_, _, w, h)| {
                w.abs_diff(stream.2) <= ROUNDING && h.abs_diff(stream.3) <= ROUNDING
            })
            .unwrap_or(stream);
        let (left, top, right, bottom) = rect_edges(area);
        let shown: Vec<&(String, Rect)> = outputs
            .iter()
            .filter(|(_, rect)| {
                let (x0, y0, x1, y1) = rect_edges(*rect);
                rect.2 > 0 && rect.3 > 0 && x0 >= left && y0 >= top && x1 <= right && y1 <= bottom
            })
            .collect();
        if shown.len() < 2 {
            return;
        }
        // Status text needs one view. KDE does not report focus, so use the output
        // at the workspace origin.
        let status = shown
            .iter()
            .position(|(_, rect)| (rect.0, rect.1) == (area.0, area.1))
            .unwrap_or(0);
        self.logical_rect = Some(area);
        self.outputs = shown
            .into_iter()
            .enumerate()
            .map(|(index, (name, rect))| OutputRect {
                name: name.clone(),
                rect: *rect,
                focused: index == status,
            })
            .collect();
    }

    /// Lay an offline preview out across every output, the way a KDE workspace
    /// share is laid out. Without a capture the canvas would otherwise be a fixed
    /// 16:9 frame that KWin stretches onto whichever output it picks.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn workspace_preview(
        compositor: Compositor,
        outputs: &[(String, Rect)],
    ) -> Result<Self> {
        let (x, y, width, height) = bounding_rect(outputs).context("No outputs to preview")?;
        let mut monitor = Self::default_for(compositor);
        monitor.logical_rect = Some((x, y, width, height));
        monitor.offset = (x, y);
        monitor.dimensions = Arc::new(RwLock::new((width, height)));
        monitor.screen = scale_screen(width, height)?;
        monitor.split_workspace(outputs);
        Ok(monitor)
    }

    pub(crate) fn describe_layout(&self) -> Option<String> {
        #[cfg(target_os = "linux")]
        if let Some(desktop) = &self.x11 {
            return Some(desktop.layout.model_context());
        }
        let views = self.views();
        if views.len() < 2 {
            return None;
        }
        let displays: Vec<_> = views
            .iter()
            .zip(&self.outputs)
            .map(|((name, v), output)| {
                let (x0, y0) = (v.x.round() as i64, v.y.round() as i64);
                let (x1, y1) = (
                    (v.x + v.width).round() as i64,
                    (v.y + v.height).round() as i64,
                );
                // KDE does not report focus; its status view is not a focused display.
                let focused = if output.focused && self.compositor != Compositor::KdeWayland {
                    if self.compositor == Compositor::Windows {
                        ", primary"
                    } else {
                        ", focused"
                    }
                } else {
                    ""
                };
                format!("{name} (x {x0}..{x1}, y {y0}..{y1}{focused})")
            })
            .collect();
        let gaps = if self.hyprland_tiles.is_some() {
            "Gaps and unavailable displays are black. Avoid targeting them."
        } else {
            "Black areas are outside every display."
        };
        Some(format!(
            "\nThe image shows {} displays in their physical arrangement: {}. {gaps}",
            displays.len(),
            displays.join("; ")
        ))
    }

    pub(super) async fn focused_output() -> Result<Value> {
        let data = run("niri", &["msg", "-j", "focused-output"]).await?;
        serde_json::from_str(&data).context("Invalid Niri focused output")
    }

    pub(super) fn niri_change(&self, target: &Value) -> Result<Option<Self>> {
        let output = Self::niri(target, None)?.context("Focused Niri output is disabled")?;
        Ok(self.niri_replacement(output))
    }

    pub(super) fn pinned_output<'a>(
        &self,
        outputs: &'a BTreeMap<String, Value>,
    ) -> Result<Option<GrimOutput<'a>>> {
        let name = self.output.as_deref().context("Missing Niri output name")?;
        match outputs.get(name) {
            Some(target) => Self::niri(target, Some(name)),
            None => Ok(None),
        }
    }

    pub(super) fn niri_replacement(&self, mut output: GrimOutput<'_>) -> Option<Self> {
        let (x, y) = output.offset;
        let (w, h) = output.dimensions;
        if self.output.as_deref() == Some(output.name)
            && self.logical_rect == Some((x, y, w, h))
            && self.transform == output.transform
        {
            return None;
        }
        output.screen = self.screen;
        Some(Self::grim_output(output))
    }

    fn niri_outputs(data: &str) -> Result<Self> {
        let outputs = serde_json::from_str(data)?;
        let first = Self::enabled_outputs(&outputs)?
            .into_iter()
            .next()
            .context("No enabled Niri output")?;
        Ok(Self::grim_output(first))
    }

    fn enabled_outputs(outputs: &BTreeMap<String, Value>) -> Result<Vec<GrimOutput<'_>>> {
        outputs
            .iter()
            .filter_map(|(name, output)| Self::niri(output, Some(name)).transpose())
            .collect()
    }

    pub(crate) fn niri_names(data: &str) -> Result<Vec<String>> {
        let outputs = serde_json::from_str(data)?;
        Ok(Self::enabled_outputs(&outputs)?
            .into_iter()
            .map(|output| output.name.to_owned())
            .collect())
    }

    fn niri<'a>(target: &'a Value, key: Option<&str>) -> Result<Option<GrimOutput<'a>>> {
        #[derive(Deserialize)]
        struct Logical {
            x: i32,
            y: i32,
            width: u32,
            height: u32,
            transform: OutputTransform,
        }
        let name = target["name"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context("Missing Niri output name")?;
        ensure!(
            key.is_none_or(|key| key == name),
            "Mismatched Niri output name"
        );
        let logical = target
            .get("logical")
            .context("Missing Niri logical geometry")?;
        if logical.is_null() {
            return Ok(None);
        }
        ensure!(logical.is_object(), "Invalid Niri logical geometry");
        let logical = Logical::deserialize(logical).context("Invalid Niri logical geometry")?;
        Ok(Some(GrimOutput {
            compositor: Compositor::Niri,
            name,
            offset: (logical.x, logical.y),
            dimensions: (logical.width, logical.height),
            screen: scale_screen(logical.width, logical.height)?,
            transform: logical.transform,
        }))
    }

    fn grim_output(output: GrimOutput<'_>) -> Self {
        let GrimOutput {
            compositor,
            name,
            offset,
            dimensions: (w, h),
            screen,
            transform,
        } = output;
        println!(
            "[LINUX] {compositor:?} monitor {name}: {w}x{h} at {offset:?} -> {}x{}",
            screen.width, screen.height
        );
        Self {
            compositor,
            transform,
            output: Some(name.to_owned()),
            logical_rect: Some((offset.0, offset.1, w, h)),
            offset,
            dimensions: Arc::new(RwLock::new((w, h))),
            screen,
            outputs: Vec::new(),
            windows_offset: None,
            windows_targets: Arc::default(),
            #[cfg(not(windows))]
            xcap: None,
            #[cfg(target_os = "linux")]
            portal: None,
            #[cfg(target_os = "linux")]
            x11: None,
            hyprland_tiles: None,
            wayland_capture: Arc::new(AtomicU8::new(WAYLAND_CAPTURE_GRIM)),
        }
    }

    fn has_xcap(&self) -> bool {
        #[cfg(not(windows))]
        {
            self.xcap.is_some()
        }
        #[cfg(windows)]
        {
            !self.windows_targets.is_empty()
        }
    }

    pub fn position(&self, cursor: Cursor) -> (i32, i32) {
        let (x, y) = cursor.scale(self.screen, *self.dimensions.read().unwrap());
        let offset = self
            .windows_offset
            .as_ref()
            .map_or(self.offset, |live| *live.read().unwrap());
        (x.saturating_add(offset.0), y.saturating_add(offset.1))
    }

    /// Inverse of `position`, clamped to the shared screen.
    #[cfg(any(windows, test))]
    pub(crate) fn cursor_at(&self, (x, y): (i32, i32)) -> Cursor {
        let (left, top) = self.position(Cursor { x: 0, y: 0 });
        let (width, height) = *self.dimensions.read().unwrap();
        let axis = |value: i32, origin: i32, pixels: u32, extent: u32| {
            let position = f64::from(value) - f64::from(origin);
            (position * f64::from(extent) / f64::from(pixels.max(1)))
                .round()
                .clamp(0.0, f64::from(extent.saturating_sub(1))) as u32
        };
        Cursor {
            x: axis(x, left, width, self.screen.width),
            y: axis(y, top, height, self.screen.height),
        }
    }
}

#[derive(Clone)]
pub struct DisplayTarget {
    pub(crate) epoch: u64,
    pub(crate) monitor: Arc<Monitor>,
}

pub(crate) enum CaptureTarget {
    Linux(DisplayTarget),
    Fixed,
}

impl CaptureTarget {
    pub(crate) fn epoch(&self) -> u64 {
        match self {
            Self::Linux(target) => target.epoch,
            Self::Fixed => 0,
        }
    }
}

type Display = tokio::sync::watch::Receiver<Option<DisplayTarget>>;

#[derive(Clone)]
pub(crate) enum Source {
    #[cfg(test)]
    Unavailable(Arc<std::sync::atomic::AtomicUsize>),
    Sandbox(Renderer),
    Linux(Display),
    Windows(Monitor),
    Android(Screen, Dimensions),
    Ios(IosCapture),
    Webos(WebosCapture),
}

pub(crate) const MAX_BANNER_CHARS: usize = 576;

fn is_bidi_control(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
    )
}

pub(crate) fn sanitize_banner_text(raw: &str) -> String {
    let mut out = String::new();
    for word in raw
        .split(|c: char| c.is_whitespace() || c.is_control() || is_bidi_control(c))
        .filter(|s| !s.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn bound_banner_text(raw: &str) -> Option<String> {
    let clean = sanitize_banner_text(raw);
    if clean.is_empty() {
        return None;
    }
    let mut chars = clean.chars();
    let bounded: String = chars.by_ref().take(MAX_BANNER_CHARS).collect();
    if chars.next().is_some() {
        Some(format!("{bounded}…"))
    } else {
        Some(bounded)
    }
}

struct CachedChip {
    canvas: (u32, u32),
    chip: Option<LabelChip>,
}

struct ActionBannerInner {
    text: String,
    color: &'static str,
    cached: Mutex<Option<CachedChip>>,
    #[cfg(test)]
    renders: std::sync::atomic::AtomicUsize,
}

#[derive(Clone)]
pub(crate) struct ActionBanner(Arc<ActionBannerInner>);

impl ActionBanner {
    pub(crate) fn new(text: &str, color: &'static str) -> Option<Self> {
        let text = bound_banner_text(text)?;
        Some(Self(Arc::new(ActionBannerInner {
            text,
            color,
            cached: Mutex::new(None),
            #[cfg(test)]
            renders: std::sync::atomic::AtomicUsize::new(0),
        })))
    }

    #[cfg(test)]
    pub(crate) fn text(&self) -> &str {
        &self.0.text
    }

    #[cfg(test)]
    fn render_count(&self) -> usize {
        self.0.renders.load(Ordering::Relaxed)
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn same_instance(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn blend_rgb(&self, target: &mut RgbImage) {
        let canvas = target.dimensions();
        if canvas.0 == 0 || canvas.1 == 0 {
            return;
        }
        let mut guard = self.0.cached.lock().unwrap();
        let need_render = guard.as_ref().is_none_or(|c| c.canvas != canvas);
        if need_render {
            #[cfg(test)]
            self.0.renders.fetch_add(1, Ordering::Relaxed);
            let chip = match crate::ink::render_label_chip(
                canvas.0,
                canvas.1,
                (36.0, 94.0),
                &self.0.text,
                28.0,
                self.0.color,
            ) {
                Ok(chip) => Some(chip),
                Err(e) => {
                    eprintln!("[ACTION] Could not render action banner: {e:#}");
                    None
                }
            };
            *guard = Some(CachedChip { canvas, chip });
        }
        if let Some(chip) = guard.as_ref().and_then(|c| c.chip.as_ref()) {
            chip.blend_rgb(target);
        }
    }

    fn composite_jpeg(&self, jpeg: Vec<u8>) -> Result<Vec<u8>> {
        let mut rgb = image::load_from_memory_with_format(&jpeg, ImageFormat::Jpeg)?.into_rgb8();
        self.blend_rgb(&mut rgb);
        let mut encoded = Vec::new();
        JpegEncoder::new_with_quality(&mut encoded, 80).encode_image(&rgb)?;
        Ok(encoded)
    }
}

type BannerState = (u64, Option<ActionBanner>);

#[derive(Clone, Copy)]
struct StaleCheck<'a> {
    banner: &'a watch::Sender<BannerState>,
    expected: u64,
}

impl StaleCheck<'_> {
    fn is_stale(self) -> bool {
        self.banner.borrow().0 != self.expected
    }
}

pub(crate) struct BannerWatch(watch::Receiver<BannerState>);

impl BannerWatch {
    pub(crate) fn revision(&mut self) -> u64 {
        self.0.borrow_and_update().0
    }

    pub(crate) async fn changed(&mut self) -> Result<()> {
        self.0.changed().await.context("Banner unavailable")
    }
}

#[derive(Clone)]
pub struct Capture {
    source: Source,
    banner: watch::Sender<BannerState>,
}

impl Capture {
    pub(crate) fn new(source: Source) -> Self {
        Self {
            source,
            banner: watch::Sender::new((0, None)),
        }
    }

    pub(crate) fn clear_banner(&self) -> u64 {
        let mut next = 0;
        self.banner.send_modify(|(revision, current)| {
            *revision += 1;
            *current = None;
            next = *revision;
        });
        next
    }

    pub(crate) fn has_banner(&self) -> bool {
        self.banner.borrow().1.is_some()
    }

    #[cfg(test)]
    pub(crate) fn banner_text(&self) -> Option<String> {
        self.banner.borrow().1.as_ref().map(|b| b.text().to_owned())
    }

    pub(crate) fn set_banner_if_unchanged(&self, expected: u64, banner: ActionBanner) -> bool {
        self.banner.send_if_modified(|(revision, current)| {
            if *revision != expected {
                return false;
            }
            *revision += 1;
            *current = Some(banner);
            true
        })
    }

    pub(crate) fn watch_banner(&self) -> BannerWatch {
        BannerWatch(self.banner.subscribe())
    }

    pub(crate) fn banner_revision(&self) -> u64 {
        self.banner.borrow().0
    }

    // A stalled WebRTC consumer may leave a button down without requesting a
    // new frame. Invalidate this session even while delivery is backpressured.
    #[cfg(target_os = "linux")]
    pub(crate) async fn x11_layout_changed(&self) -> Result<()> {
        let desktop = match &self.source {
            Source::Linux(rx) => rx.borrow().as_ref().and_then(|d| d.monitor.x11.clone()),
            _ => None,
        };
        let Some(desktop) = desktop else {
            return std::future::pending().await;
        };
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let desktop = desktop.clone();
            tokio::task::spawn_blocking(move || desktop.check()).await??;
        }
    }

    pub(crate) async fn display_changed(&mut self) -> Result<()> {
        if let Source::Linux(target) = &mut self.source {
            target.changed().await.context("Display unavailable")
        } else {
            std::future::pending().await
        }
    }

    pub(crate) fn current_epoch(&self) -> Option<u64> {
        match &self.source {
            Source::Linux(display) if display.is_closed() => None,
            Source::Linux(display) => display.borrow().as_ref().map(|target| target.epoch),
            _ => Some(0),
        }
    }

    pub(crate) async fn wait_target(&mut self) -> Result<CaptureTarget> {
        let Source::Linux(display) = &mut self.source else {
            return Ok(CaptureTarget::Fixed);
        };
        let target = display
            .wait_for(Option::is_some)
            .await
            .context("Display unavailable")?
            .clone()
            .unwrap();
        ensure!(!display.is_closed(), "Display unavailable");
        Ok(CaptureTarget::Linux(target))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn is_x11(&self) -> bool {
        matches!(
            &self.source,
            Source::Linux(target)
                if target.borrow().as_ref().is_some_and(|d| d.monitor.x11.is_some())
        )
    }

    pub(crate) fn layout(&self) -> Option<String> {
        match &self.source {
            Source::Linux(target) => target.borrow().as_ref()?.monitor.describe_layout(),
            Source::Windows(monitor) => monitor.describe_layout(),
            _ => None,
        }
    }

    pub(crate) fn niri_output(&self) -> Result<Option<String>> {
        let Source::Linux(target) = &self.source else {
            return Ok(None);
        };
        ensure!(!target.is_closed(), "Display unavailable");
        let current = target.borrow();
        let monitor = &current.as_ref().context("Display unavailable")?.monitor;
        Ok(monitor
            .output
            .clone()
            .filter(|_| monitor.compositor == Compositor::Niri))
    }

    pub async fn jpeg(&self) -> Result<Vec<u8>> {
        Ok(self
            .frame(FrameEncoding::Jpeg)
            .await?
            .into_jpeg_bytes()?
            .to_vec())
    }

    pub fn mirror_window_open(&self) -> bool {
        match &self.source {
            Source::Ios(ios) => ios.mirror_window_open(),
            Source::Webos(webos) => webos.mirror_window_open(),
            _ => false,
        }
    }

    pub(crate) async fn frame(&self, encoding: FrameEncoding) -> Result<VideoFrame> {
        let target = match &self.source {
            Source::Linux(display) => {
                ensure!(!display.is_closed(), "Display unavailable");
                CaptureTarget::Linux(display.borrow().clone().context("Display unavailable")?)
            }
            _ => CaptureTarget::Fixed,
        };
        let banner = self.banner.borrow().1.clone();
        self.source
            .frame(&target, banner, None, encoding)
            .await?
            .context("Empty frame")
    }

    pub(crate) async fn frame_target(
        &self,
        target: &CaptureTarget,
        expected: u64,
        encoding: FrameEncoding,
    ) -> Result<Option<VideoFrame>> {
        let banner = self.banner.borrow().1.clone();
        self.source
            .frame(
                target,
                banner,
                Some(StaleCheck {
                    banner: &self.banner,
                    expected,
                }),
                encoding,
            )
            .await
    }
}

impl Source {
    async fn frame(
        &self,
        target: &CaptureTarget,
        banner: Option<ActionBanner>,
        stale: Option<StaleCheck<'_>>,
        encoding: FrameEncoding,
    ) -> Result<Option<VideoFrame>> {
        let is_stale = || stale.is_some_and(StaleCheck::is_stale);
        let (data, format, screen, dimensions) = match self {
            #[cfg(test)]
            Self::Unavailable(attempts) => {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("No display")
            }
            Self::Sandbox(renderer) => match encoding {
                FrameEncoding::NativeRaw => {
                    let mut rgb = renderer.raw_frame().await?;
                    if is_stale() {
                        return Ok(None);
                    }
                    if let Some(banner) = banner {
                        rgb = tokio::task::spawn_blocking(move || {
                            banner.blend_rgb(&mut rgb);
                            rgb
                        })
                        .await?;
                        if is_stale() {
                            return Ok(None);
                        }
                    }
                    return Ok(Some(VideoFrame::from_rgb_image(rgb)?));
                }
                FrameEncoding::Jpeg => {
                    let jpeg = renderer.frame().await?;
                    if is_stale() {
                        return Ok(None);
                    }
                    let Some(banner) = banner else {
                        return Ok(Some(VideoFrame::jpeg(jpeg)));
                    };
                    let composited =
                        tokio::task::spawn_blocking(move || banner.composite_jpeg(jpeg)).await??;
                    return Ok((!is_stale()).then(|| VideoFrame::jpeg(composited)));
                }
            },
            Self::Linux(_) => {
                let CaptureTarget::Linux(target) = target else {
                    bail!("Missing Linux display target");
                };
                let monitor = &target.monitor;
                match monitor.compositor {
                    Compositor::None => {
                        bail!("Wayland display required (or X11 DISPLAY) for Linux capture");
                    }
                    Compositor::Sway
                    | Compositor::Hyprland
                    | Compositor::Niri
                    | Compositor::Umbriel => {
                        return capture_grim(monitor, banner, stale, encoding).await;
                    }
                    Compositor::GnomeWayland | Compositor::KdeWayland => {
                        #[cfg(target_os = "linux")]
                        {
                            let portal = monitor.portal.as_ref().context(
                                "XDG Desktop Portal PipeWire capture session not initialized",
                            )?;
                            let frame = portal
                                .frame(monitor.screen, monitor.dimensions.clone(), banner, encoding)
                                .await?;
                            return Ok((!is_stale()).then_some(frame));
                        }
                        #[cfg(not(target_os = "linux"))]
                        bail!("Wayland portal capture is only supported on Linux");
                    }
                    #[cfg(target_os = "linux")]
                    Compositor::X11 => {
                        let desktop = monitor.x11.clone().context("Missing X11 layout")?;
                        let frame = tokio::task::spawn_blocking(move || {
                            let image = desktop.capture()?;
                            let frame = prepare_frame_from_rgba(
                                &image,
                                desktop.layout.screen,
                                None,
                                banner.as_ref(),
                                encoding,
                            )?;
                            desktop.check()?;
                            Ok::<_, anyhow::Error>(frame)
                        })
                        .await??;
                        return Ok((!is_stale()).then_some(frame));
                    }
                    #[cfg(not(target_os = "linux"))]
                    Compositor::X11 => {
                        let frame = capture_xcap(monitor, banner, encoding).await?;
                        return Ok((!is_stale()).then_some(frame));
                    }
                    Compositor::Windows => {
                        let frame = capture_xcap(monitor, banner, encoding).await?;
                        return Ok((!is_stale()).then_some(frame));
                    }
                    Compositor::GenericWayland => {
                        #[cfg(target_os = "linux")]
                        if let Some(portal) = &monitor.portal {
                            let frame = portal
                                .frame(monitor.screen, monitor.dimensions.clone(), banner, encoding)
                                .await?;
                            return Ok((!is_stale()).then_some(frame));
                        }
                        return capture_generic_wayland(monitor, banner, stale, encoding).await;
                    }
                }
            }
            Self::Windows(monitor) => {
                let frame = capture_xcap(monitor, banner, encoding).await?;
                return Ok((!is_stale()).then_some(frame));
            }
            Self::Android(screen, dimensions) => {
                let bytes = output(
                    command("adb").args(["exec-out", "screencap", "-p"]),
                    Duration::from_secs(3),
                )
                .await?;
                if is_stale() {
                    return Ok(None);
                }
                (bytes, ImageFormat::Png, *screen, Some(dimensions.clone()))
            }
            Self::Ios(ios) => {
                let frame = ios.frame(banner, encoding).await?;
                return Ok((!is_stale()).then_some(frame));
            }
            Self::Webos(webos) => {
                let frame = webos.frame(banner, encoding).await?;
                return Ok((!is_stale()).then_some(frame));
            }
        };
        let frame = tokio::task::spawn_blocking(move || {
            convert_frame(data, format, screen, dimensions, banner.as_ref(), encoding)
        })
        .await??;
        Ok((!is_stale()).then_some(frame))
    }
}

fn grim_command() -> tokio::process::Command {
    let mut cmd = command("grim");
    cmd.args(["-c", "-t", "jpeg", "-q", "75"]);
    cmd
}

async fn capture_grim(
    monitor: &Monitor,
    banner: Option<ActionBanner>,
    stale: Option<StaleCheck<'_>>,
    encoding: FrameEncoding,
) -> Result<Option<VideoFrame>> {
    ensure!(
        env_non_empty("WAYLAND_DISPLAY"),
        "Wayland display required for Linux capture"
    );
    if let Some(tiles) = &monitor.hyprland_tiles {
        return monitor
            .capture_hyprland_tiles(tiles, banner, stale, encoding)
            .await;
    }
    let mut cmd = grim_command();
    let scale = || monitor.screen.height as f64 / monitor.dimensions.read().unwrap().1 as f64;
    if let Some(output) = &monitor.output {
        cmd.arg("-o").arg(output).arg("-s").arg(scale().to_string());
    } else if let Some((x, y, w, h)) = monitor.logical_rect.filter(|_| !monitor.outputs.is_empty())
    {
        cmd.arg("-g")
            .arg(format!("{x},{y} {w}x{h}"))
            .arg("-s")
            .arg(scale().to_string());
    }
    let bytes = output(cmd.arg("-"), GRIM_TIMEOUT).await?;
    if stale.is_some_and(StaleCheck::is_stale) {
        return Ok(None);
    }
    let screen = monitor.screen;
    let dimensions = (monitor.output.is_none() && monitor.outputs.is_empty())
        .then(|| monitor.dimensions.clone());
    let frame = tokio::task::spawn_blocking(move || {
        convert_frame(
            bytes,
            ImageFormat::Jpeg,
            screen,
            dimensions,
            banner.as_ref(),
            encoding,
        )
    })
    .await??;
    Ok(Some(frame))
}

pub(crate) fn output_video_bounds(
    logical_rect: Rect,
    screen: Screen,
    rect: Rect,
) -> Option<(u32, u32, u32, u32)> {
    let (ux, uy, uw, uh) = logical_rect;
    if uw == 0 || uh == 0 || screen.width == 0 || screen.height == 0 {
        return None;
    }
    let sx = f64::from(screen.width) / f64::from(uw);
    let sy = f64::from(screen.height) / f64::from(uh);
    let (x, y, w, h) = rect;
    let x0 = ((i64::from(x) - i64::from(ux)) as f64 * sx)
        .round()
        .clamp(0.0, f64::from(screen.width)) as u32;
    let y0 = ((i64::from(y) - i64::from(uy)) as f64 * sy)
        .round()
        .clamp(0.0, f64::from(screen.height)) as u32;
    let x1 = ((i64::from(x) + i64::from(w) - i64::from(ux)) as f64 * sx)
        .round()
        .clamp(0.0, f64::from(screen.width)) as u32;
    let y1 = ((i64::from(y) + i64::from(h) - i64::from(uy)) as f64 * sy)
        .round()
        .clamp(0.0, f64::from(screen.height)) as u32;
    (x1 > x0 && y1 > y0).then_some((x0, y0, x1 - x0, y1 - y0))
}

fn composite_multi_monitor_rgb<T>(
    screen: Screen,
    logical_rect: Rect,
    outputs: impl IntoIterator<Item = (Rect, T)>,
    mut draw: impl FnMut(T, Screen, &mut RgbImage, (u32, u32)) -> Result<()>,
) -> Result<RgbImage> {
    ensure!(
        screen.width > 0 && screen.height > 0,
        "Invalid capture screen dimensions"
    );
    let mut canvas = RgbImage::new(screen.width, screen.height);
    let mut drew_any = false;
    let mut last_err = None;
    for (rect, output) in outputs {
        let Some((x, y, width, height)) = output_video_bounds(logical_rect, screen, rect) else {
            continue;
        };
        let tile = Screen {
            width,
            height,
            ..screen
        };
        match draw(output, tile, &mut canvas, (x, y)) {
            Ok(()) => drew_any = true,
            Err(err) => last_err = Some(err),
        }
    }
    // Keep holes and disconnected monitors black. Never reuse a previous image.
    if !drew_any {
        return Err(last_err
            .unwrap_or_else(|| anyhow::anyhow!("No monitor image fit inside layout bounds")));
    }
    Ok(canvas)
}

async fn capture_xcap(
    monitor: &Monitor,
    banner: Option<ActionBanner>,
    encoding: FrameEncoding,
) -> Result<VideoFrame> {
    let screen = monitor.screen;
    let dimensions = monitor.dimensions.clone();
    #[cfg(not(windows))]
    {
        let xcap_monitor = monitor
            .xcap
            .clone()
            .context("No xcap monitor available for screen capture")?;
        tokio::task::spawn_blocking(move || {
            let image = xcap_monitor
                .capture_image()
                .context("xcap monitor capture failed")?;
            prepare_frame_from_rgba(&image, screen, Some(dimensions), banner.as_ref(), encoding)
        })
        .await?
    }
    #[cfg(windows)]
    {
        let targets = monitor.windows_targets.clone();
        let live_offset = monitor.windows_offset.clone();
        let logical_rect = monitor.logical_rect;
        tokio::task::spawn_blocking(move || {
            use image::GenericImage;
            match targets.as_ref() {
                [] => bail!("No Windows monitor available for screen capture"),
                [target] => {
                    let captured =
                        target
                            .lock()?
                            .capture_frame(screen, banner.as_ref(), encoding)?;
                    *dimensions.write().unwrap() = captured.dimensions;
                    if let Some(offset_lock) = live_offset {
                        *offset_lock.write().unwrap() = captured.offset;
                    }
                    Ok(captured.frame)
                }
                targets => {
                    let rgb = composite_multi_monitor_rgb(
                        screen,
                        logical_rect.context("Missing multi-monitor layout bounds")?,
                        targets.iter().map(|target| (target.rect, target)),
                        |target, tile, canvas, (x, y)| {
                            let mut capturer = target.lock()?;
                            let image = capturer.capture_tile(tile, target.rect)?;
                            canvas.copy_from(image, x, y)?;
                            Ok(())
                        },
                    )?;
                    finish_rgb_frame(rgb, banner.as_ref(), encoding)
                }
            }
        })
        .await?
    }
}

async fn capture_generic_wayland(
    monitor: &Monitor,
    banner: Option<ActionBanner>,
    stale: Option<StaleCheck<'_>>,
    encoding: FrameEncoding,
) -> Result<Option<VideoFrame>> {
    ensure!(
        env_non_empty("WAYLAND_DISPLAY"),
        "Wayland display required for Linux capture"
    );
    let is_stale = || stale.is_some_and(StaleCheck::is_stale);
    match monitor.wayland_capture.load(Ordering::Relaxed) {
        WAYLAND_CAPTURE_GRIM => capture_grim(monitor, banner, stale, encoding).await,
        WAYLAND_CAPTURE_XCAP => {
            let frame = capture_xcap(monitor, banner, encoding).await?;
            Ok((!is_stale()).then_some(frame))
        }
        _ => {
            if executable("grim").is_some() {
                match capture_grim(monitor, banner.clone(), stale, encoding).await {
                    Ok(frame) => {
                        monitor
                            .wayland_capture
                            .store(WAYLAND_CAPTURE_GRIM, Ordering::Relaxed);
                        return Ok(frame);
                    }
                    Err(grim_err) => {
                        if monitor.has_xcap() {
                            match capture_xcap(monitor, banner, encoding).await {
                                Ok(frame) => {
                                    monitor
                                        .wayland_capture
                                        .store(WAYLAND_CAPTURE_XCAP, Ordering::Relaxed);
                                    return Ok((!is_stale()).then_some(frame));
                                }
                                Err(xcap_err) => {
                                    bail!(
                                        "Wayland capture failed via grim ({grim_err:#}) and xcap ({xcap_err:#})"
                                    );
                                }
                            }
                        }
                        return Err(grim_err);
                    }
                }
            }
            if monitor.has_xcap() {
                let frame = capture_xcap(monitor, banner, encoding).await?;
                monitor
                    .wayland_capture
                    .store(WAYLAND_CAPTURE_XCAP, Ordering::Relaxed);
                Ok((!is_stale()).then_some(frame))
            } else {
                bail!(
                    "Wayland capture unavailable: install grim (wlroots) or run with XDG Desktop Portal / xcap support"
                );
            }
        }
    }
}

fn rgba_to_rgb(image: &RgbaImage) -> RgbImage {
    let (width, height) = image.dimensions();
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for &[r, g, b, _] in image.as_raw().as_chunks::<4>().0 {
        rgb.extend_from_slice(&[r, g, b]);
    }
    RgbImage::from_raw(width, height, rgb).expect("RGB buffer matches RGBA dimensions")
}

fn encode_rgb_jpeg(rgb: &RgbImage, quality: u8) -> Result<Vec<u8>> {
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(rgb)?;
    Ok(jpeg)
}

pub(super) fn resize_rgba_to_rgb(image: &RgbaImage, screen: Screen) -> Result<RgbImage> {
    let source = image.dimensions();
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    Ok(if source == (screen.width, screen.height) {
        rgba_to_rgb(image)
    } else {
        let resized =
            image::imageops::resize(image, screen.width, screen.height, FilterType::Triangle);
        rgba_to_rgb(&resized)
    })
}

fn finish_rgb_frame(
    mut rgb: RgbImage,
    banner: Option<&ActionBanner>,
    encoding: FrameEncoding,
) -> Result<VideoFrame> {
    if let Some(banner) = banner {
        banner.blend_rgb(&mut rgb);
    }
    match encoding {
        FrameEncoding::NativeRaw => VideoFrame::from_rgb_image(rgb),
        FrameEncoding::Jpeg => Ok(VideoFrame::jpeg(encode_rgb_jpeg(&rgb, 80)?)),
    }
}

#[cfg(any(not(windows), test))]
pub(crate) fn prepare_frame_from_rgba(
    image: &RgbaImage,
    screen: Screen,
    dimensions: Option<Dimensions>,
    banner: Option<&ActionBanner>,
    encoding: FrameEncoding,
) -> Result<VideoFrame> {
    let frame = finish_rgb_frame(resize_rgba_to_rgb(image, screen)?, banner, encoding)?;
    if let Some(size) = dimensions {
        *size.write().unwrap() = image.dimensions();
    }
    Ok(frame)
}

#[cfg(test)]
pub(crate) fn encode_rgba(
    image: RgbaImage,
    screen: Screen,
    dimensions: Option<Dimensions>,
    banner: Option<&ActionBanner>,
) -> Result<Vec<u8>> {
    Ok(
        prepare_frame_from_rgba(&image, screen, dimensions, banner, FrameEncoding::Jpeg)?
            .into_jpeg_bytes()?
            .to_vec(),
    )
}

fn capture_dimensions(data: &[u8], format: ImageFormat) -> Result<(u32, u32)> {
    let source =
        image::ImageReader::with_format(std::io::Cursor::new(data), format).into_dimensions()?;
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    Ok(source)
}

fn decode_rgb(data: &[u8], format: ImageFormat, screen: Screen) -> Result<RgbImage> {
    let image = image::load_from_memory_with_format(data, format)?;
    Ok(
        if (image.width(), image.height()) == (screen.width, screen.height) {
            image.into_rgb8()
        } else {
            image
                .resize_exact(screen.width, screen.height, FilterType::Triangle)
                .into_rgb8()
        },
    )
}

pub(crate) fn convert_frame(
    data: Vec<u8>,
    format: ImageFormat,
    screen: Screen,
    dimensions: Option<Dimensions>,
    banner: Option<&ActionBanner>,
    encoding: FrameEncoding,
) -> Result<VideoFrame> {
    let source = capture_dimensions(&data, format)?;
    let frame = if banner.is_none()
        && format == ImageFormat::Jpeg
        && source == (screen.width, screen.height)
        && data.ends_with(&[0xff, 0xd9])
    {
        VideoFrame::jpeg(data)
    } else {
        finish_rgb_frame(decode_rgb(&data, format, screen)?, banner, encoding)?
    };
    if let Some(size) = dimensions {
        *size.write().unwrap() = source;
    }
    Ok(frame)
}

#[cfg(test)]
fn convert(
    data: Vec<u8>,
    format: ImageFormat,
    screen: Screen,
    dimensions: Option<Dimensions>,
    banner: Option<&ActionBanner>,
) -> Result<Vec<u8>> {
    Ok(convert_frame(
        data,
        format,
        screen,
        dimensions,
        banner,
        FrameEncoding::Jpeg,
    )?
    .into_jpeg_bytes()?
    .to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[cfg(unix)]
    async fn action_desktop() -> Result<crate::backend::Backend> {
        use crate::{
            backend::{Backend, Input, Windows},
            options::Options,
        };
        use clap::Parser;

        let mut desktop = Backend::open(&Options::parse_from(["freefall", "--ui"])).await?;
        desktop.input = Input::Windows(Box::new(Windows::new(Monitor::default_for(
            Compositor::Windows,
        ))));
        Ok(desktop)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn local_clear_invalidates_an_in_flight_action() -> Result<()> {
        let mut desktop = action_desktop().await?;
        let dir = tempfile::tempdir()?;
        let release = dir.path().join("release");
        desktop.actions = serde_json::from_value(json!({
            "list": {"description":"List", "argv":["sh","-c",
                r#"while [ ! -f "$1" ]; do sleep 0.01; done; echo windows"#, "list", release]}
        }))?;
        let capture = desktop.capture.clone();
        let plain = capture.jpeg().await?;
        let list = json!({"type":"computer.text","text":"@ff list"});
        let mut action = std::pin::pin!(desktop.execute(&list));
        assert!(futures_util::poll!(&mut action).is_pending());
        capture.clear_banner();
        std::fs::write(release, "")?;
        action.await?;
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn only_wait_and_sleep_preserve_action_output() -> Result<()> {
        let mut desktop = action_desktop().await?;
        desktop.actions = serde_json::from_value(json!({
            "list": {"description":"List", "argv":["sh","-c","echo windows"]}
        }))?;
        let capture = desktop.capture.clone();
        let plain = capture.jpeg().await?;
        let list = json!({"type":"computer.text","text":"@ff list"});
        desktop.execute(&list).await?;
        for kind in ["computer.wait", "computer.sleep"] {
            desktop.execute(&json!({"type":kind,"ms":0})).await?;
            assert!(capture.jpeg().await? != plain);
        }
        desktop.execute(&json!({"type":"computer.stop"})).await?;
        assert!(capture.jpeg().await? == plain);
        desktop.execute(&list).await?;
        desktop.reset().await?;
        assert!(capture.jpeg().await? == plain);
        Ok(())
    }

    fn landscape_and_portrait() -> Vec<(String, Rect)> {
        vec![
            ("DP-1".to_owned(), (0, 0, 2560, 1440)),
            ("HDMI-A-1".to_owned(), (2560, 0, 1080, 1920)),
        ]
    }

    fn assert_unstretched(monitor: &Monitor, outputs: &[(String, Rect)]) {
        let views = monitor.views();
        assert_eq!(views.len(), outputs.len());
        for ((name, view), (_, (_, _, w, h))) in views.iter().zip(outputs) {
            let (sx, sy) = (*w as f32 / view.width, *h as f32 / view.height);
            assert!(
                (sx - sy).abs() / sy < 0.01,
                "{name} is stretched: {sx} x {sy}"
            );
        }
    }

    #[test]
    fn kde_workspace_stream_gets_one_unstretched_view_per_output() -> Result<()> {
        let mut monitor = Monitor::default_for(Compositor::KdeWayland);
        monitor.logical_rect = Some((0, 0, 3640, 1920));
        monitor.screen = scale_screen(3640, 1920)?;
        monitor.split_workspace(&landscape_and_portrait());

        assert_unstretched(&monitor, &landscape_and_portrait());
        let views = monitor.views();
        assert_eq!(views[1].1.x.round(), 961.0);
        assert!(views[0].1.status && !views[1].1.status);

        let layout = monitor.describe_layout().context("layout")?;
        assert!(layout.contains("2 displays"), "{layout}");
        assert!(!layout.contains("focused"), "{layout}");
        Ok(())
    }

    #[test]
    fn kde_offline_preview_spans_every_output_unstretched() -> Result<()> {
        let outputs = landscape_and_portrait();
        let preview = Monitor::workspace_preview(Compositor::KdeWayland, &outputs)?;
        assert_eq!(preview.logical_rect, Some((0, 0, 3640, 1920)));
        assert_eq!((preview.screen.width, preview.screen.height), (1366, 720));
        assert_unstretched(&preview, &outputs);

        let portrait = vec![("HDMI-A-1".to_owned(), (2560, 0, 1080, 1920))];
        let single = Monitor::workspace_preview(Compositor::KdeWayland, &portrait)?;
        assert!(single.outputs.is_empty());
        assert_eq!(single.logical_rect, Some((2560, 0, 1080, 1920)));
        let aspect = single.screen.width as f32 / single.screen.height as f32;
        assert!((aspect - 1080.0 / 1920.0).abs() < 0.01, "{aspect}");

        assert!(Monitor::workspace_preview(Compositor::KdeWayland, &[]).is_err());
        Ok(())
    }

    #[test]
    fn kde_workspace_without_a_position_or_exact_size_is_still_split() -> Result<()> {
        // KDE leaves out the origin, and fractional scaling can be a pixel or two off.
        let outputs = vec![
            ("DP-1".to_owned(), (-2048, 100, 2048, 1152)),
            ("HDMI-A-1".to_owned(), (0, 0, 1080, 1920)),
        ];
        let mut monitor = Monitor::default_for(Compositor::KdeWayland);
        monitor.logical_rect = Some((0, 0, 3127, 1919));
        monitor.screen = scale_screen(3127, 1919)?;
        monitor.split_workspace(&outputs);
        assert_eq!(monitor.logical_rect, Some((-2048, 0, 3128, 1920)));
        assert_unstretched(&monitor, &outputs);
        assert_eq!(monitor.views().iter().filter(|(_, v)| v.status).count(), 1);
        Ok(())
    }

    #[test]
    fn single_output_portal_stream_keeps_one_overlay() {
        let mut monitor = Monitor::default_for(Compositor::KdeWayland);
        monitor.logical_rect = Some((2560, 0, 1080, 1920));
        monitor.split_workspace(&landscape_and_portrait());
        assert!(monitor.outputs.is_empty());

        let mut unknown = Monitor::default_for(Compositor::KdeWayland);
        unknown.split_workspace(&landscape_and_portrait());
        assert!(unknown.outputs.is_empty());
    }

    #[test]
    fn banner_sanitizes_control_bidi_and_maliciously_long_text() -> Result<()> {
        for empty in ["", "   \n\t  ", "\0\x07\x1b", "\u{202E}\u{2066}\u{200F}"] {
            assert!(ActionBanner::new(empty, "cyan").is_none());
        }
        let malicious = format!("\0\u{202E}@ff evil\x07\n{}\0tail", "X".repeat(100 * 1024));
        let banner = ActionBanner::new(&malicious, "orange").context("expected banner")?;
        assert!(
            !banner
                .text()
                .chars()
                .any(|c| c.is_control() || is_bidi_control(c))
        );
        assert_eq!(banner.text().chars().count(), MAX_BANNER_CHARS + 1);
        assert!(banner.text().ends_with('…'));
        let screen = scale_screen(1280, 720)?;
        let image = RgbaImage::from_pixel(1280, 720, image::Rgba([20, 24, 32, 255]));
        let jpeg = encode_rgba(image, screen, None, Some(&banner))?;
        assert!(jpeg.starts_with(&[0xff, 0xd8]));
        Ok(())
    }

    #[test]
    fn banner_chip_is_cached_and_blended_before_encoding() -> Result<()> {
        let banner = ActionBanner::new("@ff os • Linux x86_64", "cyan").context("banner")?;
        let screen = scale_screen(1280, 720)?;
        let plain_rgba = RgbaImage::from_pixel(1280, 720, image::Rgba([16, 20, 28, 255]));
        let plain_jpeg = encode_rgba(plain_rgba.clone(), screen, None, None)?;

        let mut last = Vec::new();
        for _ in 0..3 {
            last = encode_rgba(plain_rgba.clone(), screen, None, Some(&banner))?;
        }
        assert_eq!(banner.render_count(), 1);
        assert!(last != plain_jpeg);
        let decoded = image::load_from_memory(&last)?.into_rgb8();
        assert!(
            image::imageops::crop_imm(&decoded, 36, 94, 240, 65)
                .to_image()
                .pixels()
                .any(|p| p[1] > 145 && p[2] > 145 && p[0] < 100)
        );

        // Changing canvas dimensions invalidates the cached chip once.
        let small = Screen {
            width: 640,
            height: 360,
            ink: true,
        };
        let _ = encode_rgba(plain_rgba, small, None, Some(&banner))?;
        assert_eq!(banner.render_count(), 2);

        // `convert` preserves exact JPEG bytes when no banner is active and blends when set.
        assert_eq!(
            convert(plain_jpeg.clone(), ImageFormat::Jpeg, screen, None, None)?,
            plain_jpeg
        );
        let with_banner = convert(
            plain_jpeg.clone(),
            ImageFormat::Jpeg,
            screen,
            None,
            Some(&banner),
        )?;
        assert!(with_banner != plain_jpeg);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_overlay_rejects_local_actions_without_setting_banner() -> Result<()> {
        let mut desktop = action_desktop().await?;
        desktop.renderer = None;
        desktop.screen.ink = false;
        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("ran");
        desktop.actions = serde_json::from_value(json!({
            "touch": {"description":"Touch marker", "argv":["sh","-c",r#"touch "$1"; echo hi"#, "touch", marker]}
        }))?;
        let plain = desktop.capture.jpeg().await?;
        let err = desktop
            .execute(&json!({"type":"computer.text","text":"@ff touch"}))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("overlay"));
        assert!(!marker.exists());
        assert!(!desktop.capture.has_banner());
        assert!(desktop.capture.jpeg().await? == plain);
        Ok(())
    }

    #[test]
    fn monitor_coordinates_use_focused_output_scale_and_signed_offsets() -> Result<()> {
        let monitor = Monitor::hyprland(
            &json!([{"name":"other"},{"focused":true,"name":"DP-2","width":4300,"height":1800,"scale":1.25,"x":-3440,"y":-120}]),
            &Monitors::Focused,
        )?;
        assert_eq!(monitor.output.as_deref(), Some("DP-2"));
        assert_eq!(monitor.screen.width, 1720);
        assert_eq!(monitor.position(Cursor { x: 550, y: 330 }), (-2340, 540));
        assert_eq!(monitor.cursor_at((-2340, 540)), Cursor { x: 550, y: 330 });
        let far = Cursor {
            x: monitor.screen.width - 1,
            y: monitor.screen.height - 1,
        };
        assert_eq!(
            monitor.cursor_at((i32::MIN, i32::MIN)),
            Cursor { x: 0, y: 0 }
        );
        assert_eq!(monitor.cursor_at((i32::MAX, i32::MAX)), far);
        Ok(())
    }

    #[test]
    fn all_hyprland_monitors_share_one_signed_layout() -> Result<()> {
        let list = json!([
            {"focused":true,"name":"DP-1","width":3440,"height":1440,"scale":1.0,"x":0,"y":0},
            {"name":"HDMI-A-1","width":2880,"height":1620,"scale":1.5,"x":760,"y":-1080},
            {"name":"DP-3","width":1920,"height":1080,"x":0,"y":0,"mirrorOf":"DP-1"},
            {"name":"DP-4","width":1920,"height":1080,"x":9000,"y":0,"disabled":true},
        ]);
        let focused = Monitor::hyprland(&list, &Monitors::Focused)?;
        assert_eq!(focused.output.as_deref(), Some("DP-1"));
        assert!(focused.outputs.is_empty() && focused.describe_layout().is_none());

        let all = Monitor::hyprland(&list, &Monitors::All)?;
        assert_eq!(all.output, None);
        assert_eq!(all.logical_rect, Some((0, -1080, 3440, 2520)));
        assert_eq!((all.screen.width, all.screen.height), (984, 720));
        let views = all.views();
        let names: Vec<_> = views.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["DP-1", "HDMI-A-1"]);
        let (lower, upper) = (views[0].1, views[1].1);
        assert!(lower.status && !upper.status);
        assert_eq!((upper.y, upper.height), (0.0, lower.y));
        assert!((lower.y - 1080.0 * 720.0 / 2520.0).abs() < 1e-3);

        let center = |v: View| Cursor {
            x: (v.x + v.width / 2.0).round() as u32,
            y: (v.y + v.height / 2.0).round() as u32,
        };
        let (x, y) = all.position(center(upper));
        assert!((x - 1720).abs() <= 3 && (y + 540).abs() <= 3, "{x},{y}");
        assert_eq!(all.cursor_at((x, y)), center(upper));
        let (x, y) = all.position(center(lower));
        assert_eq!(all.cursor_at((x, y)), center(lower));
        assert!((x - 1720).abs() <= 3 && (y - 720).abs() <= 3, "{x},{y}");

        let layout = all.describe_layout().context("layout")?;
        assert!(
            layout.contains("DP-1 (x 0..984, y 309..720, focused)"),
            "{layout}"
        );
        assert!(
            layout.contains("HDMI-A-1 (x 217..767, y 0..309)"),
            "{layout}"
        );

        let single = json!([{"focused":true,"name":"DP-1","width":1920,"height":1080}]);
        assert!(
            Monitor::hyprland(&single, &Monitors::All)?
                .outputs
                .is_empty()
        );
        Ok(())
    }

    #[test]
    fn niri_uses_signed_logical_geometry_without_rescaling_or_rotating() -> Result<()> {
        let output = json!({"name":"DP-1", "logical":{
            "x":-1080, "y":-120, "width":1080, "height":1920, "scale":1.5, "transform":"90"
        }});
        let monitor = Monitor::grim_output(Monitor::niri(&output, None)?.unwrap());
        assert_eq!(monitor.transform, OutputTransform::Rotate90);
        assert_eq!(monitor.output.as_deref(), Some("DP-1"));
        assert_eq!(monitor.logical_rect, Some((-1080, -120, 1080, 1920)));
        assert_eq!(*monitor.dimensions.read().unwrap(), (1080, 1920));
        assert_eq!((monitor.screen.width, monitor.screen.height), (406, 720));
        assert_eq!(monitor.position(Cursor { x: 203, y: 360 }), (-540, 840));
        Ok(())
    }

    #[test]
    fn niri_switch_preserves_stream_and_checks_every_target_property() -> Result<()> {
        let mut target = json!({"name":"DP-1", "logical":{
            "x":0, "y":0, "width":1920, "height":1080, "transform":"Normal"
        }});
        let first = Monitor::grim_output(Monitor::niri(&target, None)?.unwrap());
        assert!(first.niri_change(&target)?.is_none());
        for invalid in [
            Value::Null,
            json!({"name":"DP-1","logical":null}),
            json!({}),
        ] {
            assert!(first.niri_change(&invalid).is_err());
        }
        target["name"] = json!("DP-2");
        let second = first.niri_change(&target)?.unwrap();
        target["logical"]["transform"] = json!("90");
        let rotated = second.niri_change(&target)?.unwrap();
        assert_eq!(rotated.transform, OutputTransform::Rotate90);
        target["logical"]["x"] = json!(-1080);
        let moved = rotated.niri_change(&target)?.unwrap();
        target["logical"]["width"] = json!(1080);
        target["logical"]["height"] = json!(1920);
        let portrait = moved.niri_change(&target)?.unwrap();
        assert_eq!((portrait.screen.width, portrait.screen.height), (1280, 720));
        assert_eq!(portrait.position(Cursor { x: 640, y: 360 }), (-540, 960));
        Ok(())
    }

    #[test]
    fn niri_fallback_skips_disabled_outputs_and_validates_geometry() -> Result<()> {
        let mut outputs = json!({
            "HDMI-A-1":{"name":"HDMI-A-1","logical":{"x":1920,"y":0,"width":1920,"height":1080,"transform":"Normal"}},
            "DP-2":{"name":"DP-2","logical":{"x":0,"y":0,"width":1920,"height":1080,"transform":"Normal"}},
            "DP-1":{"name":"DP-1","logical":null}
        });
        assert_eq!(
            Monitor::niri_outputs(&outputs.to_string())?
                .output
                .as_deref(),
            Some("DP-2")
        );
        for invalid in [
            json!({"logical":outputs["HDMI-A-1"]["logical"]}),
            json!({"name":"DP-2"}),
            json!({"name":"DP-2","logical":false}),
            json!({"logical":null}),
            json!({"name":"","logical":null}),
            json!({"name":"DP-2","logical":[0,0,1920,1080,"Normal"]}),
            json!({"name":"DP-1","logical":null}),
            json!({"name":"DP-1","logical":outputs["HDMI-A-1"]["logical"]}),
        ] {
            outputs["DP-2"] = invalid;
            assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        }
        outputs["DP-2"] = json!({"name":"DP-2","logical":null});
        assert_eq!(
            Monitor::niri_outputs(&outputs.to_string())?.offset,
            (1920, 0)
        );
        outputs["DP-2"]["logical"] = outputs["HDMI-A-1"]["logical"].clone();
        outputs["HDMI-A-1"]["logical"]["transform"] = json!("unknown");
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        outputs["HDMI-A-1"]["logical"]["transform"] = json!("Normal");
        outputs["HDMI-A-1"]["logical"]["width"] = json!(0);
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        outputs["DP-2"]["logical"] = Value::Null;
        outputs["HDMI-A-1"]["logical"] = Value::Null;
        assert!(Monitor::niri_outputs(&outputs.to_string()).is_err());
        Ok(())
    }

    #[test]
    fn adb_frames_are_rgb_jpegs_and_bad_captures_never_reuse_the_previous_frame() -> Result<()> {
        let dims = Arc::new(RwLock::new((0, 0)));
        let screen = Screen {
            width: 54,
            height: 120,
            ink: false,
        };
        let image = image::RgbaImage::from_pixel(108, 240, image::Rgba([255, 120, 20, 255]));
        let mut data = std::io::Cursor::new(Vec::new());
        image.write_to(&mut data, ImageFormat::Png)?;
        let jpeg = convert(
            data.into_inner(),
            ImageFormat::Png,
            screen,
            Some(dims.clone()),
            None,
        )?;
        assert_eq!(*dims.read().unwrap(), (108, 240));
        assert_eq!(
            image::load_from_memory(&jpeg)?.to_rgb8().dimensions(),
            (54, 120)
        );
        assert!(convert(vec![], ImageFormat::Png, screen, Some(dims), None).is_err());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn niri_requires_distinct_live_sockets_from_the_same_process() -> Result<()> {
        use std::{
            os::unix::{fs::symlink, net::UnixListener},
            process::Command,
        };

        if let Ok(desktop) = env::var("FREEFALL_SOCKET_TEST") {
            let _display = UnixListener::bind("display")?;
            let _ipc = matches!(desktop.as_str(), "niri" | "inherited")
                .then(|| UnixListener::bind("ipc"))
                .transpose()?;
            let expected = match desktop.as_str() {
                "GNOME" => Compositor::GnomeWayland,
                "KDE" => Compositor::KdeWayland,
                "inherited" => Compositor::GenericWayland,
                _ => Compositor::Niri,
            };
            assert_eq!(current_compositor(), expected);
            return Ok(());
        }

        for desktop in ["niri", "GNOME", "KDE", "inherited"] {
            let dir = tempfile::tempdir()?;
            let exe = env::current_exe()?;
            symlink(&exe, dir.path().join("niri"))?;
            let mut child = Command::new(exe);
            child
                .args(["--exact", std::thread::current().name().unwrap()])
                .current_dir(dir.path())
                .env_clear()
                .env("FREEFALL_SOCKET_TEST", desktop)
                .env("PATH", dir.path())
                .env("XDG_CURRENT_DESKTOP", desktop)
                .env("NIRI_SOCKET", "ipc")
                .env("WAYLAND_DISPLAY", dir.path().join("display"));
            if desktop == "inherited" {
                child.env("WAYLAND_SOCKET", "");
            }
            let _ipc = matches!(desktop, "GNOME" | "KDE")
                .then(|| UnixListener::bind(dir.path().join("ipc")))
                .transpose()?;
            assert!(child.status()?.success());
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn niri_rejects_dead_aliased_and_backlogged_sockets() -> Result<()> {
        use std::os::unix::net::{UnixListener, UnixStream};
        let dir = tempfile::tempdir()?;
        let display = dir.path().join("display");
        let ipc = dir.path().join("ipc");
        let _display = UnixListener::bind(&display)?;
        std::fs::hard_link(&display, &ipc)?;
        assert!(!matching_sockets(&display, &ipc)?);
        let dead = dir.path().join("dead");
        // A parallel fork can keep a dropped listener connectable until exec.
        tokio::net::UnixSocket::new_stream()?.bind(&dead)?;
        assert!(matching_sockets(&display, &dead).is_err());
        let full = dir.path().join("full");
        let socket = tokio::net::UnixSocket::new_stream()?;
        socket.bind(&full)?;
        let _listener = socket.listen(0)?;
        let _pending = UnixStream::connect(&full)?;
        assert!(matching_sockets(&display, &full).is_err());
        Ok(())
    }

    #[test]
    fn compositor_detection_prioritizes_sockets_then_desktops() {
        let wayland = DisplayEnv {
            has_wayland_display: true,
            ..Default::default()
        };
        let niri = DisplayEnv {
            has_niri: true,
            has_niri_socket: true,
            ..wayland
        };
        let hypr = DisplayEnv {
            has_hyprland_sig: true,
            has_hyprctl: true,
            ..niri
        };
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_swaysock: true,
                ..hypr
            }),
            Compositor::Sway
        );
        assert_eq!(detect_compositor(hypr), Compositor::Hyprland);
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_wayland_display: false,
                has_x11_display: true,
                ..niri
            }),
            Compositor::X11
        );
        assert_eq!(detect_compositor(niri), Compositor::Niri);
        let umbriel = DisplayEnv {
            has_umbriel: true,
            has_umbriel_socket: true,
            ..wayland
        };
        assert_eq!(detect_compositor(umbriel), Compositor::Umbriel);
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_umbriel: false,
                has_umbriel_socket: true,
                xdg_current_desktop: Some("umbriel"),
                ..wayland
            }),
            Compositor::GenericWayland
        );
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_umbriel: true,
                has_umbriel_socket: false,
                xdg_current_desktop: Some("umbriel"),
                ..wayland
            }),
            Compositor::GenericWayland
        );
        for (xdg_current_desktop, desktop_session) in [(Some("niri"), None), (None, Some("Niri"))] {
            let desktop = DisplayEnv {
                xdg_current_desktop,
                desktop_session,
                has_niri: true,
                ..wayland
            };
            assert_eq!(
                detect_compositor(DisplayEnv {
                    has_niri: false,
                    has_niri_socket: true,
                    ..desktop
                }),
                Compositor::GenericWayland
            );
            assert_eq!(
                detect_compositor(DisplayEnv {
                    has_wayland_display: false,
                    ..desktop
                }),
                Compositor::None
            );
            assert_eq!(detect_compositor(desktop), Compositor::GenericWayland);
        }
        for (xdg_current_desktop, desktop_session, expected) in [
            (Some("ubuntu:GNOME"), None, Compositor::GnomeWayland),
            (None, Some("gnome-wayland"), Compositor::GnomeWayland),
            (Some("KDE"), None, Compositor::KdeWayland),
            (Some("Plasma"), None, Compositor::KdeWayland),
            (None, Some("plasmawayland"), Compositor::KdeWayland),
            (None, None, Compositor::GenericWayland),
        ] {
            assert_eq!(
                detect_compositor(DisplayEnv {
                    xdg_current_desktop,
                    desktop_session,
                    has_niri: true,
                    ..wayland
                }),
                expected
            );
        }
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_hyprland_sig: true,
                has_x11_display: true,
                ..wayland
            }),
            Compositor::GenericWayland
        );
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_x11_display: true,
                xdg_current_desktop: Some("GNOME"),
                ..Default::default()
            }),
            Compositor::X11
        );
        assert_eq!(detect_compositor(DisplayEnv::default()), Compositor::None);
        assert!(Compositor::Niri.is_wayland());
        assert!(!Compositor::Niri.uses_portal());
        assert!(Compositor::Umbriel.is_wayland());
        assert!(!Compositor::Umbriel.uses_portal());
        assert!(Compositor::Sway.is_wayland());
        assert!(Compositor::Hyprland.is_wayland());
        assert!(Compositor::GnomeWayland.is_wayland());
        assert!(Compositor::KdeWayland.is_wayland());
        assert!(Compositor::GenericWayland.is_wayland());
        assert!(Compositor::GnomeWayland.uses_portal());
        assert!(Compositor::KdeWayland.uses_portal());
        assert!(!Compositor::Hyprland.uses_portal());
        assert!(!Compositor::X11.is_wayland());
        assert!(!Compositor::None.is_wayland());
        assert!(Compositor::Hyprland.uses_wayland_layer_shell());
        assert!(Compositor::Sway.uses_wayland_layer_shell());
        assert!(Compositor::Niri.uses_wayland_layer_shell());
        assert!(Compositor::Umbriel.uses_wayland_layer_shell());
        assert!(Compositor::KdeWayland.uses_wayland_layer_shell());
        assert!(Compositor::GenericWayland.uses_wayland_layer_shell());
        assert!(!Compositor::GnomeWayland.uses_wayland_layer_shell());
        assert!(!Compositor::X11.uses_wayland_layer_shell());
        assert!(!Compositor::Windows.uses_wayland_layer_shell());
        assert!(!Compositor::None.uses_wayland_layer_shell());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn umbriel_requires_distinct_live_sockets_from_the_same_process() -> Result<()> {
        use std::{
            os::unix::{fs::symlink, net::UnixListener},
            process::Command,
        };

        if let Ok(mode) = env::var("FREEFALL_UMBRIEL_SOCKET_TEST") {
            let _display = UnixListener::bind("wayland-0")?;
            let _ipc = match mode.as_str() {
                "explicit" | "inherited" => Some(UnixListener::bind("ipc")?),
                "derived" => Some(UnixListener::bind("umbriel-wayland-0.sock")?),
                _ => None,
            };
            let expected = match mode.as_str() {
                "explicit" | "derived" => Compositor::Umbriel,
                _ => Compositor::GenericWayland,
            };
            assert_eq!(current_compositor(), expected);
            return Ok(());
        }

        for mode in ["explicit", "derived", "foreign", "inherited"] {
            let dir = tempfile::tempdir()?;
            let exe = env::current_exe()?;
            symlink(&exe, dir.path().join("umbriel"))?;
            let mut child = Command::new(exe);
            child
                .args(["--exact", std::thread::current().name().unwrap()])
                .current_dir(dir.path())
                .env_clear()
                .env("FREEFALL_UMBRIEL_SOCKET_TEST", mode)
                .env("PATH", dir.path())
                .env("XDG_RUNTIME_DIR", dir.path())
                .env("XDG_CURRENT_DESKTOP", "umbriel")
                .env("WAYLAND_DISPLAY", "wayland-0");
            if matches!(mode, "explicit" | "foreign" | "inherited") {
                child.env("UMBRIEL_SOCKET", dir.path().join("ipc"));
            }
            if mode == "inherited" {
                child.env("WAYLAND_SOCKET", "");
            }
            let _foreign = (mode == "foreign")
                .then(|| UnixListener::bind(dir.path().join("ipc")))
                .transpose()?;
            assert!(child.status()?.success(), "mode {mode} failed");
        }
        Ok(())
    }

    #[test]
    fn umbriel_outputs_select_focused_all_named_and_skip_disabled() -> Result<()> {
        let outputs = json!([
            {
                "name": "HDMI-A-1",
                "enabled": false,
                "focused": false,
                "position": {"x": 0, "y": 0},
                "logical_size": {"width": 0, "height": 0},
                "transform": "normal"
            },
            {
                "name": "DP-1",
                "enabled": true,
                "focused": false,
                "position": {"x": 0, "y": 0},
                "logical_size": {"width": 1920, "height": 1080},
                "transform": "normal"
            },
            {
                "name": "DP-2",
                "enabled": true,
                "focused": true,
                "position": {"x": 1920, "y": 0},
                "logical_size": {"width": 2560, "height": 1440},
                "transform": "90"
            }
        ]);

        let focused = Monitor::umbriel(&outputs, &Monitors::Focused)?;
        assert_eq!(focused.compositor, Compositor::Umbriel);
        assert_eq!(focused.output.as_deref(), Some("DP-2"));
        assert_eq!(focused.offset, (1920, 0));
        assert_eq!(*focused.dimensions.read().unwrap(), (2560, 1440));
        assert_eq!(focused.screen.width, 1280);
        assert_eq!(focused.screen.height, 720);
        assert_eq!(focused.transform, OutputTransform::Normal);

        let all = Monitor::umbriel(&outputs, &Monitors::All)?;
        assert_eq!(all.compositor, Compositor::Umbriel);
        assert_eq!(all.output, None);
        assert_eq!(all.offset, (0, 0));
        assert_eq!(*all.dimensions.read().unwrap(), (4480, 1440));
        assert_eq!(all.outputs.len(), 2);
        assert_eq!(all.outputs[0].name, "DP-1");
        assert!(!all.outputs[0].focused);
        assert_eq!(all.outputs[1].name, "DP-2");
        assert!(all.outputs[1].focused);

        let by_name = Monitor::umbriel(&outputs, &Monitors::Select("dp-1".into()))?;
        assert_eq!(by_name.output.as_deref(), Some("DP-1"));
        assert_eq!(*by_name.dimensions.read().unwrap(), (1920, 1080));

        let by_index = Monitor::umbriel(&outputs, &Monitors::Select("1".into()))?;
        assert_eq!(by_index.output.as_deref(), Some("DP-1"));

        assert!(Monitor::umbriel(&outputs, &Monitors::Select("DP-9".into())).is_err());
        assert!(Monitor::umbriel(&json!([]), &Monitors::Focused).is_err());
        Ok(())
    }

    #[test]
    fn xcap_geometry_scales_aspect_ratio_even_widths_and_signed_offsets() -> Result<()> {
        let geom = xcap_geometry(1366, 768, -1366, -120, 1.0, true)?;
        assert_eq!(geom.dimensions, (1366, 768));
        assert_eq!(geom.offset, (-1366, -120));
        assert_eq!((geom.screen.width, geom.screen.height), (1282, 720));
        assert_eq!(geom.screen.width % 2, 0);

        let hidpi = xcap_geometry(1920, 1080, -1920, 0, 2.0, true)?;
        assert_eq!(hidpi.dimensions, (3840, 2160));
        assert_eq!(hidpi.offset, (-3840, 0));
        assert_eq!((hidpi.screen.width, hidpi.screen.height), (1280, 720));

        let wayland = xcap_geometry(2560, 1600, -2560, 40, 1.5, false)?;
        assert_eq!(wayland.dimensions, (2560, 1600));
        assert_eq!(wayland.offset, (-2560, 40));
        assert_eq!((wayland.screen.width, wayland.screen.height), (1152, 720));

        assert!(xcap_geometry(0, 720, 0, 0, 1.0, true).is_err());
        assert!(xcap_geometry(1, 65536, 0, 0, 1.0, true).is_err());
        Ok(())
    }

    #[test]
    fn encode_rgba_produces_rgb_jpeg_and_updates_dimensions() -> Result<()> {
        let dims = Arc::new(RwLock::new((0, 0)));
        let screen = scale_screen(1920, 1080)?;
        let image = RgbaImage::from_pixel(320, 180, image::Rgba([40, 160, 220, 255]));
        let jpeg = encode_rgba(image, screen, Some(dims.clone()), None)?;
        assert_eq!(*dims.read().unwrap(), (320, 180));
        let decoded = image::load_from_memory(&jpeg)?.to_rgb8();
        assert_eq!(decoded.dimensions(), (1280, 720));
        Ok(())
    }

    #[test]
    fn native_raw_avoids_jpeg_roundtrip_while_preserving_grim_passthrough_and_chrome_jpeg()
    -> Result<()> {
        use crate::frame::RawPixelFormat;

        let dims = Arc::new(RwLock::new((0, 0)));
        let screen = Screen {
            width: 64,
            height: 32,
            ink: true,
        };
        let rgba = RgbaImage::from_pixel(64, 32, image::Rgba([12, 134, 245, 255]));
        let raw = prepare_frame_from_rgba(
            &rgba,
            screen,
            Some(dims.clone()),
            None,
            FrameEncoding::NativeRaw,
        )?;
        assert_eq!(*dims.read().unwrap(), (64, 32));
        match raw {
            VideoFrame::Raw {
                format: RawPixelFormat::Rgb24,
                width: 64,
                height: 32,
                data,
            } => {
                // Exact RGB pixels with zero lossy JPEG quantization.
                assert_eq!(data.len(), 64 * 32 * 3);
                assert!(
                    data.as_chunks::<3>()
                        .0
                        .iter()
                        .all(|&px| px == [12, 134, 245])
                );
            }
            other => bail!("expected exact RGB24 raw frame, got {other:?}"),
        }

        // Chrome mode still produces JPEG from RGBA.
        let chrome = prepare_frame_from_rgba(&rgba, screen, None, None, FrameEncoding::Jpeg)?;
        assert!(chrome.is_jpeg());

        // `convert_frame` keeps grim JPEG pass-through when no banner is active and size matches.
        let plain_jpeg = encode_rgba(rgba, screen, None, None)?;
        let passthrough = convert_frame(
            plain_jpeg.clone(),
            ImageFormat::Jpeg,
            screen,
            None,
            None,
            FrameEncoding::NativeRaw,
        )?;
        assert_eq!(passthrough, VideoFrame::jpeg(plain_jpeg.clone()));

        // When a banner is composited or source is PNG (Android), NativeRaw emits raw RGB24
        // instead of re-encoding back to JPEG.
        let banner = ActionBanner::new("@ff check • ok", "cyan").context("banner")?;
        let composited = convert_frame(
            plain_jpeg,
            ImageFormat::Jpeg,
            screen,
            None,
            Some(&banner),
            FrameEncoding::NativeRaw,
        )?;
        assert!(composited.is_raw());

        let png_img = RgbaImage::from_pixel(128, 64, image::Rgba([10, 200, 90, 255]));
        let mut png_bytes = std::io::Cursor::new(Vec::new());
        png_img.write_to(&mut png_bytes, ImageFormat::Png)?;
        let android_raw = convert_frame(
            png_bytes.into_inner(),
            ImageFormat::Png,
            screen,
            None,
            None,
            FrameEncoding::NativeRaw,
        )?;
        assert!(matches!(
            android_raw,
            VideoFrame::Raw {
                format: RawPixelFormat::Rgb24,
                width: 64,
                height: 32,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn capture_remains_clone_send_sync() {
        fn assert_traits<T: Clone + Send + Sync>() {}
        assert_traits::<Capture>();
        assert_traits::<Monitor>();
    }

    fn sample_windows_monitors() -> Vec<WindowsMonitorInfo> {
        vec![
            WindowsMonitorInfo {
                index: 0,
                id: 202,
                device_name: r"\\.\DISPLAY2".into(),
                friendly_name: "LG UltraGear".into(),
                rect: (-1920, 540, 1920, 1080),
                scale_percent: 100,
                is_primary: false,
            },
            WindowsMonitorInfo {
                index: 0,
                id: 101,
                device_name: r"\\.\DISPLAY1".into(),
                friendly_name: "Dell U2720Q".into(),
                rect: (0, 0, 3840, 2160),
                scale_percent: 150,
                is_primary: true,
            },
            WindowsMonitorInfo {
                index: 0,
                id: 303,
                device_name: r"\\.\DISPLAY3".into(),
                friendly_name: "Generic PnP Monitor".into(),
                rect: (640, -1440, 2560, 1440),
                scale_percent: 125,
                is_primary: false,
            },
        ]
    }

    #[test]
    fn windows_duplicate_monitor_models_require_a_specific_display() -> Result<()> {
        let mut monitors = normalize_windows_monitors(sample_windows_monitors());
        monitors[0].friendly_name = "Same Panel".into();
        monitors[1].friendly_name = "Same Panel Pro".into();
        let model = Monitors::Select("same panel".into());
        assert_eq!(
            select_windows_monitors(&monitors, &model)?,
            [monitors[0].clone()]
        );
        monitors[1].friendly_name = "SAME PANEL".into();
        let err = select_windows_monitors(&monitors, &model).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("ambiguous") && msg.contains("DISPLAY1") && msg.contains("DISPLAY2"));
        for selector in ["2", "DISPLAY2"] {
            let selected = select_windows_monitors(&monitors, &Monitors::Select(selector.into()))?;
            assert_eq!(selected, [monitors[1].clone()]);
        }
        Ok(())
    }

    #[test]
    fn windows_monitor_selection_matches_primary_index_device_and_friendly_name() -> Result<()> {
        let raw = sample_windows_monitors();
        let normalized = normalize_windows_monitors(raw.clone());
        assert_eq!(normalized.len(), 3);
        // Primary is always index 1, followed by left-to-right, top-to-bottom.
        assert_eq!(normalized[0].device_name, r"\\.\DISPLAY1");
        assert_eq!(normalized[0].index, 1);
        assert_eq!(normalized[1].device_name, r"\\.\DISPLAY2");
        assert_eq!(normalized[1].index, 2);
        assert_eq!(normalized[2].device_name, r"\\.\DISPLAY3");
        assert_eq!(normalized[2].index, 3);
        assert_eq!(normalized[0].display_label(), "DISPLAY1 (Dell U2720Q)");
        assert_eq!(normalized[2].display_label(), "DISPLAY3");

        for selection in [
            Monitors::Focused,
            Monitors::Primary,
            Monitors::Select("1".into()),
        ] {
            let mon = Monitor::from_windows_monitors(&raw, &selection)?;
            assert_eq!(mon.output.as_deref(), Some(r"\\.\DISPLAY1"));
            assert_eq!(mon.offset, (0, 0));
            assert_eq!(*mon.dimensions.read().unwrap(), (3840, 2160));
            assert!(mon.outputs.is_empty());
            assert!(mon.describe_layout().is_none());
        }

        for selector in [
            r"\\.\DISPLAY2",
            "display2",
            "LG UltraGear",
            "ultragear",
            "2",
        ] {
            let mon = Monitor::from_windows_monitors(&raw, &Monitors::Select(selector.into()))?;
            assert_eq!(mon.output.as_deref(), Some(r"\\.\DISPLAY2"), "{selector}");
            assert_eq!(mon.offset, (-1920, 540));
            assert_eq!(mon.logical_rect, Some((-1920, 540, 1920, 1080)));
            assert_eq!(mon.position(Cursor { x: 0, y: 0 }), (-1920, 540));
            assert_eq!(mon.position(Cursor::center(mon.screen)), (-960, 1080));
            let overlay_targets = mon.windows_overlay_targets();
            assert_eq!(overlay_targets.len(), 1);
            assert_eq!(overlay_targets[0].0.as_deref(), Some(r"\\.\DISPLAY2"));
            assert_eq!(overlay_targets[0].1, (-1920, 540, 1920, 1080));
            assert!(overlay_targets[0].2.is_none());
        }

        let err = Monitor::from_windows_monitors(&raw, &Monitors::Select("9".into()))
            .err()
            .context("expected out of range error")?;
        assert!(err.to_string().contains("DISPLAY1"));

        let missing = Monitor::from_windows_monitors(&raw, &Monitors::Select("nonexistent".into()))
            .err()
            .context("expected missing monitor error")?;
        assert!(missing.to_string().contains("not found"));

        let ambiguous = Monitor::from_windows_monitors(&raw, &Monitors::Select("DISPLAY".into()))
            .err()
            .context("expected ambiguous error")?;
        assert!(ambiguous.to_string().contains("ambiguous"));
        Ok(())
    }

    #[tokio::test]
    async fn windows_all_monitors_layout_compositing_overlay_targets_and_context() -> Result<()> {
        use crate::options::Options;
        use clap::Parser;

        let raw = sample_windows_monitors();
        let all = Monitor::from_windows_monitors(&raw, &Monitors::All)?;
        assert_eq!(all.output, None);
        assert_eq!(all.offset, (-1920, -1440));
        assert_eq!(all.logical_rect, Some((-1920, -1440, 5760, 3600)));
        assert_eq!(*all.dimensions.read().unwrap(), (5760, 3600));
        assert_eq!((all.screen.width, all.screen.height), (1152, 720));

        let targets = all.windows_overlay_targets();
        assert_eq!(targets.len(), 3);
        assert_eq!(targets[0].0.as_deref(), Some(r"\\.\DISPLAY1"));
        assert_eq!(targets[0].1, (0, 0, 3840, 2160));
        assert!(targets[0].2.expect("primary view").status);
        assert_eq!(targets[1].0.as_deref(), Some(r"\\.\DISPLAY2"));
        assert_eq!(targets[1].1, (-1920, 540, 1920, 1080));
        assert!(!targets[1].2.expect("left view").status);
        assert_eq!(targets[2].0.as_deref(), Some(r"\\.\DISPLAY3"));
        assert_eq!(targets[2].1, (640, -1440, 2560, 1440));
        assert!(!targets[2].2.expect("top view").status);

        let layout = all.describe_layout().context("expected layout")?;
        assert!(layout.contains("DISPLAY1 (Dell U2720Q)"), "{layout}");
        assert!(layout.contains(", primary)"), "{layout}");
        assert!(layout.contains("DISPLAY2 (LG UltraGear)"), "{layout}");
        assert!(layout.contains("DISPLAY3 (x"), "{layout}");

        // Capture::layout and Screen::prepare_session include the Windows multi-monitor layout.
        let capture = Capture::new(Source::Windows(all.clone()));
        assert_eq!(capture.layout().as_deref(), Some(layout.as_str()));
        let opts = Options::parse_from(["freefall", "--mode", "windows", "--monitors", "all"]);
        let session = all.screen.prepare_session(&opts, &capture).await?;
        let context = session["context"].as_str().context("session context")?;
        assert!(context.contains("DISPLAY1 (Dell U2720Q)"), "{context}");
        assert!(
            context.contains("Black areas are outside every display"),
            "{context}"
        );

        // Multi-monitor compositing places each display at its exact video bounds and leaves dead zones black.
        let captures = vec![
            (
                (0, 0, 3840, 2160),
                RgbaImage::from_pixel(32, 18, image::Rgba([220, 40, 40, 255])),
            ),
            (
                (-1920, 540, 1920, 1080),
                RgbaImage::from_pixel(32, 18, image::Rgba([40, 220, 40, 255])),
            ),
            (
                (640, -1440, 2560, 1440),
                RgbaImage::from_pixel(32, 18, image::Rgba([40, 80, 220, 255])),
            ),
        ];
        let composite = composite_multi_monitor_rgb(
            all.screen,
            all.logical_rect.unwrap(),
            captures,
            |rgba, tile, canvas, (x, y)| {
                use image::GenericImage;
                canvas.copy_from(&resize_rgba_to_rgb(&rgba, tile)?, x, y)?;
                Ok(())
            },
        )?;
        // Top-left dead zone (-1920, -1440) has no monitor -> pure black.
        assert_eq!(*composite.get_pixel(10, 10), image::Rgb([0, 0, 0]));
        // Center of DISPLAY1 (primary, red): x = 384..1152, y = 288..720 -> (768, 504)
        assert_eq!(*composite.get_pixel(768, 504), image::Rgb([220, 40, 40]));
        // Center of DISPLAY2 (left, green): x = 0..384, y = 396..612 -> (192, 504)
        assert_eq!(*composite.get_pixel(192, 504), image::Rgb([40, 220, 40]));
        // Center of DISPLAY3 (top, blue): x = 512..1024, y = 0..288 -> (768, 144)
        assert_eq!(*composite.get_pixel(768, 144), image::Rgb([40, 80, 220]));

        let VideoFrame::Jpeg(jpeg) = finish_rgb_frame(composite, None, FrameEncoding::Jpeg)? else {
            panic!("Expected JPEG");
        };
        assert!(jpeg.starts_with(&[0xff, 0xd8]));

        // Single-monitor --monitors all degrades cleanly to single-monitor mode.
        let single = vec![raw[1].clone()];
        let mon = Monitor::from_windows_monitors(&single, &Monitors::All)?;
        assert!(mon.outputs.is_empty());
        assert!(mon.describe_layout().is_none());
        Ok(())
    }

    #[test]
    fn windows_multi_monitor_keeps_missing_tiles_black_and_allows_odd_tile_widths() -> Result<()> {
        use image::GenericImage;
        let screen = Screen {
            width: 10,
            height: 4,
            ink: false,
        };
        let layout = (-5, 0, 10, 4);
        let outputs = [((-5, 0, 5, 4), true), ((0, 0, 5, 4), false)];
        let draw = |available, tile: Screen, canvas: &mut RgbImage, (x, y)| {
            ensure!(available, "display disconnected");
            assert_eq!((tile.width, tile.height), (5, 4));
            canvas.copy_from(&RgbImage::from_pixel(5, 4, image::Rgb([1, 2, 3])), x, y)?;
            Ok(())
        };
        let rgb = composite_multi_monitor_rgb(screen, layout, outputs, draw)?;
        let VideoFrame::Raw { data, .. } = finish_rgb_frame(rgb, None, FrameEncoding::NativeRaw)?
        else {
            panic!("Expected raw RGB");
        };
        for row in data.as_chunks::<30>().0 {
            assert_eq!(row[..15], [1, 2, 3].repeat(5));
            assert_eq!(row[15..], [0; 15]);
        }
        let err = composite_multi_monitor_rgb(screen, layout, [outputs[1]], draw).unwrap_err();
        assert_eq!(err.to_string(), "display disconnected");
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires an interactive Windows desktop, captures frames in memory only"]
    async fn windows_multi_monitor_capture_smoke() -> Result<()> {
        // Exercise the multi-output path even on a laptop. Add a disconnected
        // tile to the right of the real outputs and verify it stays black.
        let mut monitors = Monitor::list_windows_sync()?;
        let right = monitors
            .iter()
            .map(|m| m.rect.0 + m.rect.2 as i32)
            .max()
            .context("No active Windows monitors")?;
        let missing = (right, 0, 641, 480);
        monitors.push(WindowsMonitorInfo {
            index: 0,
            id: 0,
            device_name: "freefall-disconnected".into(),
            friendly_name: String::new(),
            rect: missing,
            scale_percent: 100,
            is_primary: false,
        });
        let all = Monitor::from_windows_monitors(&monitors, &Monitors::All)?;
        let (x, y, w, h) = output_video_bounds(all.logical_rect.unwrap(), all.screen, missing)
            .context("Disconnected display should occupy a visible tile")?;
        let VideoFrame::Raw {
            width,
            height,
            data,
            ..
        } = capture_xcap(&all, None, FrameEncoding::NativeRaw).await?
        else {
            panic!("Expected raw RGB");
        };
        assert_eq!((width, height), (all.screen.width, all.screen.height));
        for row in y..y + h {
            let start = ((row * width + x) * 3) as usize;
            assert!(data[start..start + w as usize * 3].iter().all(|v| *v == 0));
        }
        let VideoFrame::Jpeg(bytes) = capture_xcap(&all, None, FrameEncoding::Jpeg).await? else {
            panic!("Expected JPEG");
        };
        let decoded = image::load_from_memory(&bytes)?;
        assert_eq!((decoded.width(), decoded.height()), (width, height));
        Ok(())
    }

    #[test]
    fn hyprland_selects_specific_monitor_by_name_or_index() -> Result<()> {
        let list = json!([
            {"focused":true,"name":"DP-1","width":3440,"height":1440,"scale":1.0,"x":0,"y":0},
            {"name":"HDMI-A-1","width":2880,"height":1620,"scale":1.5,"x":760,"y":-1080},
        ]);
        let by_name = Monitor::hyprland(&list, &Monitors::Select("hdmi-a-1".into()))?;
        assert_eq!(by_name.output.as_deref(), Some("HDMI-A-1"));
        assert_eq!(by_name.offset, (760, -1080));
        let by_index = Monitor::hyprland(&list, &Monitors::Select("2".into()))?;
        assert_eq!(by_index.output.as_deref(), Some("HDMI-A-1"));
        assert!(Monitor::hyprland(&list, &Monitors::Select("DP-9".into())).is_err());
        Ok(())
    }
}
