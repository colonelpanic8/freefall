//! Capture runs independently of the serial input queue, including during long drags.
mod android;
pub(crate) mod bindings;
pub(crate) mod capture;
mod ios;
mod keys;
mod linux;
#[cfg(target_os = "linux")]
pub(crate) mod portal;
pub(crate) mod takeover;
pub mod webos;
#[cfg(any(windows, test))]
pub(crate) mod win_capture;
mod windows;
#[cfg(target_os = "linux")]
pub(crate) mod x11;
#[cfg(target_os = "linux")]
pub use x11::list as list_x11_displays;
#[cfg(windows)]
pub fn list_windows_displays() -> Result<()> {
    for monitor in Monitor::list_windows_sync()? {
        println!("{}", monitor.summary());
    }
    Ok(())
}

use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::time::sleep;

use crate::{
    actions::Actions,
    ink::{Tone, is_drawing, is_reply},
    mirror::{self, Mirror},
    options::{Mode, Options},
    overlay::{OutputTarget, WinOverlayTarget},
    protocol::Screen,
    renderer::{Renderer, StatusKind},
    sandbox,
};
use android::Android;
pub use capture::{Capture, OutputTransform};
use capture::{Compositor, Monitor, Source, current_compositor};
use ios::{Ios, IosCapture};
use linux::Linux;
use webos::{Webos, WebosCapture, WebosClient, WebosConfig};
use windows::Windows;

/// Input device permissions granted by an XDG Desktop Portal RemoteDesktop session.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PortalGrants {
    pub pointer: bool,
    pub keyboard: bool,
}

impl PortalGrants {
    pub(crate) const NONE: Self = Self {
        pointer: false,
        keyboard: false,
    };

    pub(crate) fn any(self) -> bool {
        self.pointer || self.keyboard
    }
}

enum Input {
    Sandbox,
    Linux(Box<Linux>),
    Windows(Box<Windows>),
    Android(Android),
    Ios(Ios),
    Webos(Webos),
}

pub struct Backend {
    pub screen: Screen,
    pub capture: Capture,
    pub renderer: Option<Renderer>,
    input: Input,
    actions: Actions,
    pub step: u8,
}

async fn open_linux_overlay(
    monitor: &Monitor,
    opts: &Options,
    typewriter: bool,
) -> Result<Option<Renderer>> {
    #[cfg(target_os = "linux")]
    if monitor.compositor == Compositor::X11 {
        let desktop = monitor.x11.clone().context("Missing X11 layout")?;
        return match Renderer::x11(desktop, opts).await {
            Ok(renderer) => {
                println!("[OVERLAY] X11 click-through overlay ready");
                Ok(Some(renderer))
            }
            Err(e) if opts.demo => Err(e.context("X11 overlay failed")),
            Err(e) => {
                eprintln!("[OVERLAY] X11 unavailable: {e:#}");
                Ok(None)
            }
        };
    }
    #[cfg(not(target_os = "linux"))]
    let _ = opts;
    Ok(open_wayland_overlay(monitor, typewriter).await)
}

#[cfg(target_os = "linux")]
async fn wayland_outputs() -> Option<Vec<crate::overlay::LogicalOutput>> {
    match tokio::task::spawn_blocking(crate::overlay::logical_outputs).await {
        Ok(Ok(outputs)) => Some(outputs),
        Ok(Err(e)) => {
            eprintln!("[OVERLAY] Could not list Wayland outputs: {e:#}");
            None
        }
        Err(e) => {
            eprintln!("[OVERLAY] Could not list Wayland outputs: {e}");
            None
        }
    }
}

/// KDE's RemoteDesktop portal shares the whole workspace. Split it so each output
/// gets its own overlay instead of one overlay stretching every output onto one.
#[cfg(target_os = "linux")]
async fn split_kde_workspace(monitor: &mut Monitor) {
    let Some(outputs) = wayland_outputs().await else {
        return;
    };
    monitor.split_workspace(&outputs);
    if monitor.outputs.len() >= 2 {
        println!(
            "[PORTAL] Workspace stream spans {} outputs; one overlay per output",
            monitor.outputs.len()
        );
    }
}

/// Offline previews on KDE have no capture to size the canvas, so lay it out
/// across the real outputs, as a live session would be.
#[cfg(target_os = "linux")]
async fn kde_preview_monitor() -> Monitor {
    let fallback = || Monitor::default_for(Compositor::KdeWayland);
    let Some(outputs) = wayland_outputs().await else {
        return fallback();
    };
    match Monitor::workspace_preview(Compositor::KdeWayland, &outputs) {
        Ok(monitor) => monitor,
        Err(e) => {
            eprintln!("[OVERLAY] Using a 16:9 preview canvas: {e:#}");
            fallback()
        }
    }
}

async fn open_wayland_overlay(monitor: &Monitor, typewriter: bool) -> Option<Renderer> {
    if !monitor.compositor.is_wayland() {
        return None;
    }
    if monitor.compositor == Compositor::GnomeWayland {
        return match Renderer::gnome_dbus(monitor.screen, monitor.logical_rect).await {
            Ok(renderer) => {
                println!("[OVERLAY] GNOME Shell extension overlay ready");
                Some(renderer)
            }
            Err(e) => {
                eprintln!("[OVERLAY] Unavailable: {e:#}");
                None
            }
        };
    }
    #[cfg(target_os = "linux")]
    if !monitor.outputs.is_empty() {
        let views = monitor.views();
        // KDE cannot share a single output here, so replies must fit the one they are on.
        let text_areas = if monitor.compositor == Compositor::KdeWayland {
            views.iter().map(|(_, view)| *view).collect()
        } else {
            vec![]
        };
        return match Renderer::wayland_outputs(monitor.screen, views, text_areas, typewriter).await
        {
            Ok(renderer) => {
                println!(
                    "[OVERLAY] Wayland layers ready on {} outputs",
                    monitor.outputs.len()
                );
                Some(renderer)
            }
            Err(e) => {
                eprintln!("[OVERLAY] Unavailable: {e:#}");
                None
            }
        };
    }
    let target = if let Some(name) = &monitor.output {
        Some(OutputTarget::Name(name.clone()))
    } else {
        monitor
            .logical_rect
            .map(|(x, y, width, height)| OutputTarget::Rect {
                x,
                y,
                width,
                height,
            })
    };
    match Renderer::wayland(monitor.screen, target, typewriter).await {
        Ok(renderer) => {
            println!("[OVERLAY] Wayland layer ready");
            Some(renderer)
        }
        Err(layer_err) => {
            if let Ok(renderer) = Renderer::gnome_dbus(monitor.screen, monitor.logical_rect).await {
                println!("[OVERLAY] GNOME Shell extension overlay ready");
                return Some(renderer);
            }
            eprintln!("[OVERLAY] Unavailable: {layer_err:#}");
            None
        }
    }
}

impl Backend {
    pub async fn open(opts: &Options) -> Result<Self> {
        let (mut screen, capture, renderer, input) = match opts.mode {
            Mode::Sandbox => {
                let renderer = Renderer::sandbox(opts.demo() || !opts.steer_on_step2.is_empty())?;
                (
                    sandbox::SCREEN,
                    Capture::new(Source::Sandbox(renderer.clone())),
                    Some(renderer),
                    Input::Sandbox,
                )
            }
            Mode::Linux => {
                let compositor = current_compositor();
                let monitors = opts.monitors();
                if !monitors.is_primary_or_focused()
                    && !matches!(
                        compositor,
                        Compositor::Hyprland | Compositor::Umbriel | Compositor::X11
                    )
                {
                    eprintln!(
                        "[LINUX] --monitors {monitors} requires X11, Hyprland, or Umbriel; sharing one monitor"
                    );
                }
                #[cfg(target_os = "linux")]
                let (monitor, portal_input) =
                    if compositor.uses_portal() && !opts.print_context && !opts.demo {
                        let opened = portal::open(opts.portal_input()).await?;
                        let mut monitor = Monitor::from_portal(compositor, &opened);
                        if compositor == Compositor::KdeWayland {
                            split_kde_workspace(&mut monitor).await;
                        }
                        (monitor, opened.input)
                    } else if compositor == Compositor::KdeWayland && opts.demo {
                        (kde_preview_monitor().await, None)
                    } else {
                        (Monitor::detect_with(compositor, &monitors).await?, None)
                    };
                #[cfg(not(target_os = "linux"))]
                let (monitor, portal_input) =
                    (Monitor::detect_with(compositor, &monitors).await?, None);
                let typewriter = opts.typewriter_enabled();
                let renderer = if opts.overlay() {
                    open_linux_overlay(&monitor, opts, typewriter).await?
                } else {
                    None
                };
                let screen = monitor.screen;
                let (linux, capture) = Linux::new(monitor, portal_input, typewriter);
                let input = Input::Linux(Box::new(linux));
                (screen, capture, renderer, input)
            }
            Mode::Windows => {
                let monitors = opts.monitors();
                let monitor = Monitor::detect_windows_with(&monitors).await?;
                let renderer = if opts.overlay() {
                    let targets: Vec<WinOverlayTarget> = monitor
                        .windows_overlay_targets()
                        .into_iter()
                        .map(|(device_name, rect, view)| WinOverlayTarget {
                            device_name,
                            rect,
                            view,
                        })
                        .collect();
                    let opened = if targets.len() >= 2 {
                        Renderer::windows_outputs(monitor.screen, targets).await
                    } else if let Some(target) = targets.into_iter().next() {
                        Renderer::windows(monitor.screen, target).await
                    } else {
                        Err(anyhow::anyhow!("No Windows monitor available for overlay"))
                    };
                    match opened {
                        Ok(renderer) => {
                            if monitor.outputs.len() >= 2 {
                                println!(
                                    "[OVERLAY] Windows layered overlays ready on {} monitors",
                                    monitor.outputs.len()
                                );
                            } else {
                                println!("[OVERLAY] Windows layered overlay ready");
                            }
                            Some(renderer)
                        }
                        Err(e) if opts.demo => return Err(e.context("Windows overlay failed")),
                        Err(e) => {
                            eprintln!("[OVERLAY] Unavailable: {e:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                let capture = Capture::new(Source::Windows(monitor.clone()));
                let screen = monitor.screen;
                let mut windows = Windows::new(monitor);
                windows.speed = opts.loaded_config.windows_action_speed.unwrap_or_default();
                let input = Input::Windows(Box::new(windows));
                (screen, capture, renderer, input)
            }
            Mode::Android => {
                let dimensions = Arc::new(RwLock::new((0, 0)));
                let screen = android::SCREEN;
                let capture = Capture::new(Source::Android(screen, dimensions.clone()));
                let input = Input::Android(Android::new(dimensions));
                (screen, capture, None, input)
            }
            Mode::Ios => {
                let dimensions = Arc::new(RwLock::new((0, 0)));
                let screen = ios::SCREEN;
                let (config, usb_guard) = ios::prepare(opts).await?;
                let (mirror, renderer) = if !opts.overlay() {
                    (None, None)
                } else if opts.ios_text_only() {
                    (None, Some(mirror::text_replies()))
                } else {
                    let (mirror, renderer) = Mirror::open(screen, !opts.print_context)?;
                    (Some(mirror), Some(renderer))
                };
                let capture = Capture::new(Source::Ios(IosCapture::with_usb_guard(
                    config.clone(),
                    screen,
                    dimensions.clone(),
                    mirror,
                    usb_guard,
                )));
                let input = Input::Ios(Ios::new(config, dimensions));
                (screen, capture, renderer, input)
            }
            Mode::Webos => {
                let dimensions = Arc::new(RwLock::new((0, 0)));
                let screen = webos::SCREEN;
                let config = WebosConfig::from_options(opts);
                let (mirror, renderer) = if !opts.overlay() {
                    (None, None)
                } else {
                    let (mirror, renderer) = Mirror::open(screen, !opts.print_context)?;
                    (Some(mirror), Some(renderer))
                };
                let mjpeg_url = config.mjpeg_url.clone();
                let client = WebosClient::new(config);
                let capture = Capture::new(Source::Webos(WebosCapture::new(
                    client.clone(),
                    mjpeg_url,
                    screen,
                    dimensions,
                    mirror,
                )));
                let input = Input::Webos(Webos::new(client));
                (screen, capture, renderer, input)
            }
        };
        screen.ink = renderer.is_some();
        // Windows font discovery can exceed the deadline for the first frame.
        #[cfg(windows)]
        if screen.ink && !opts.print_context {
            tokio::task::spawn_blocking(crate::ink::prepare_fonts).await?;
        }
        Ok(Self {
            screen,
            capture,
            renderer,
            input,
            actions: opts.actions.clone(),
            step: 1,
        })
    }

    pub(crate) fn check_input(&self) -> Result<()> {
        if let Input::Linux(linux) = &self.input {
            linux.check_input()?;
        }
        Ok(())
    }

    pub(crate) fn mirror_window_open(&self) -> bool {
        self.capture.mirror_window_open()
    }

    pub(crate) async fn restore_display(&mut self) -> Result<()> {
        self.check_input()?;
        if let Input::Linux(linux) = &mut self.input {
            linux.restore_display(&mut self.renderer).await?;
        }
        Ok(())
    }

    pub fn modifiers(&self) -> &[String] {
        match &self.input {
            Input::Linux(linux) => &linux.modifiers,
            Input::Windows(windows) => &windows.modifiers,
            _ => &[],
        }
    }

    pub(crate) fn has_holds(&self) -> bool {
        match &self.input {
            Input::Sandbox => false,
            Input::Linux(input) => input.has_holds(),
            Input::Windows(input) => input.has_holds(),
            Input::Android(input) => input.has_holds(),
            Input::Ios(input) => input.has_holds(),
            Input::Webos(input) => input.has_holds(),
        }
    }

    pub async fn status(&self, text: &str, tone: Tone) {
        self.display_status(text, StatusKind::Message(tone)).await;
    }

    pub(crate) async fn display_status(&self, text: &str, kind: StatusKind) {
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.display_status(text, kind).await
        {
            eprintln!("[OVERLAY] Status failed: {e:#}");
        }
    }

    pub(crate) fn action_request<'a>(&self, cmd: &'a Value) -> Option<&'a str> {
        (matches!(self.input, Input::Linux(_) | Input::Windows(_))
            && cmd["type"].as_str() == Some("computer.text"))
        .then(|| cmd["text"].as_str().and_then(|t| self.actions.request(t)))
        .flatten()
    }

    #[cfg(test)]
    pub(crate) fn use_desktop_input_for_tests(&mut self) {
        self.input = Input::Windows(Box::new(windows::recording_input()));
    }

    pub async fn execute(&mut self, cmd: &Value) -> Result<()> {
        self.execute_command(cmd, Duration::ZERO).await.map(|_| ())
    }

    pub(crate) async fn execute_command(
        &mut self,
        cmd: &Value,
        already_waited: Duration,
    ) -> Result<bool> {
        self.execute_with_permit(cmd, takeover::Permit::default(), already_waited)
            .await
    }

    pub(crate) async fn execute_with_permit(
        &mut self,
        cmd: &Value,
        permit: takeover::Permit,
        already_waited: Duration,
    ) -> Result<bool> {
        self.check_input()?;
        let kind = cmd["type"].as_str().context("Missing command type")?;
        if let Some(name) = self.action_request(cmd) {
            permit.check()?;
            let renderer = self
                .renderer
                .as_ref()
                .context("Local actions require an overlay")?;
            let revision = self.capture.clear_banner();
            let result = if let Some(action) = self.actions.run(name) {
                if let Input::Linux(linux) = &mut self.input {
                    linux.prepare_action().await?;
                }
                let result = action.await;
                if let Input::Linux(linux) = &mut self.input {
                    linux.sync_niri_monitor(renderer).await?;
                }
                result
            } else {
                Err(anyhow::anyhow!("Unknown Freefall action"))
            };
            Actions::show_result(name, result, &self.capture, revision)?;
            return Ok(false);
        }
        if !matches!(kind, "computer.wait" | "computer.sleep") && self.capture.has_banner() {
            self.capture.clear_banner();
        }
        if is_drawing(kind) {
            let applied = self
                .renderer
                .as_ref()
                .context("Overlay unavailable")?
                .apply(cmd)
                .await?;
            if let Input::Webos(webos) = &self.input
                && is_reply(cmd)
                && let Some(text) = cmd["text"].as_str()
            {
                webos.spawn_toast(text);
            }
            return Ok(applied.cleared);
        }
        match kind {
            "computer.stop" | "computer.hangup" => return Ok(false),
            "computer.wait" | "computer.sleep" => {
                let seconds = cmd["duration"]
                    .as_f64()
                    .or_else(|| cmd["seconds"].as_f64())
                    .unwrap_or_else(|| {
                        cmd["ms"].as_f64().unwrap_or(if kind == "computer.sleep" {
                            100.0
                        } else {
                            250.0
                        }) / 1000.0
                    });
                let wait = Duration::from_secs_f64(seconds.clamp(0.0, 2.0));
                if wait > already_waited {
                    sleep(wait - already_waited).await;
                }
                return Ok(false);
            }
            "computer.confirm" => {
                let title = crate::session::confirm_title(cmd);
                self.status(&format!("Confirm: {title}"), Tone::Warning)
                    .await;
                bail!("Human confirmation required");
            }
            "computer.confirm.cancel" => {
                self.status("", Tone::Info).await;
                return Ok(false);
            }
            _ => {}
        }
        match &mut self.input {
            Input::Sandbox => {
                self.step = self
                    .renderer
                    .as_ref()
                    .context("Sandbox missing")?
                    .apply(cmd)
                    .await?
                    .step
            }
            Input::Linux(linux) => linux.execute(kind, cmd).await?,
            Input::Windows(windows) => windows.execute_with_permit(kind, cmd, permit).await?,
            Input::Android(android) => android.execute(kind, cmd).await?,
            Input::Ios(ios) => ios.execute(kind, cmd).await?,
            Input::Webos(webos) => webos.execute(kind, cmd).await?,
        }
        Ok(false)
    }

    pub(crate) fn discard_pending_gesture(&mut self) {
        match &mut self.input {
            Input::Android(device) => device.cancel_drag(),
            Input::Ios(device) => device.cancel_drag(),
            Input::Webos(device) => device.cancel_drag(),
            _ => {}
        }
    }

    pub(crate) async fn release_inputs(&mut self) -> Result<()> {
        match &mut self.input {
            Input::Linux(linux) if linux.has_holds() => {
                linux.execute("computer.release", &Value::Null).await?
            }
            Input::Windows(windows) => windows.execute("computer.release", &Value::Null).await?,
            Input::Android(device) => device.cancel_drag(),
            Input::Ios(device) => device.cancel_drag(),
            Input::Webos(device) => device.release_drag().await?,
            _ => {}
        }
        Ok(())
    }

    pub async fn reset(&mut self) -> Result<()> {
        self.capture.clear_banner();
        self.discard_pending_gesture();
        let input = match &mut self.input {
            Input::Linux(linux) => linux.reset().await,
            Input::Windows(windows) => {
                windows.reset().await;
                Ok(())
            }
            Input::Webos(webos) => webos.release_drag().await,
            _ => Ok(()),
        };
        self.step = 1;
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.reset().await
        {
            eprintln!("[OVERLAY] Reset failed: {e:#}");
        }
        input
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::json;

    #[tokio::test]
    async fn manual_sandbox_starts_neutral_and_discards_previous_session_content() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--ui"]);
        let mut desktop = Backend::open(&opts).await?;
        let initial = desktop.capture.jpeg().await?;
        desktop
            .execute(&json!({"type":"computer.click","x":310,"y":360}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.text","text":"first connection"}))
            .await?;
        desktop.status("Old reply", Tone::Info).await;
        assert!(desktop.capture.jpeg().await? != initial);
        desktop.reset().await?;
        assert_eq!(desktop.step, 1);
        assert!(desktop.capture.jpeg().await? == initial);
        Ok(())
    }

    #[tokio::test]
    async fn confirm_command_fails_and_ink_draws_on_sandbox() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let mut desktop = Backend::open(&opts).await?;
        desktop
            .execute(
                &json!({"type":"computer.ink","tool":"text1","text":"Here","points":["100,100"]}),
            )
            .await?;
        let frame = image::load_from_memory(&desktop.capture.jpeg().await?)?.to_rgb8();
        assert!(frame.get_pixel(310, 330)[1] > 145);
        assert!(frame.get_pixel(310, 330)[0] < 100);
        assert!(
            desktop
                .execute(&json!({"type":"computer.confirm","title":"Continue?"}))
                .await
                .is_err()
        );
        desktop.reset().await?;
        Ok(())
    }

    #[tokio::test]
    async fn adb_enables_android_input_with_no_drawing() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--mode", "android"]);
        let mut device = Backend::open(&opts).await?;
        assert!(matches!(device.input, Input::Android(_)));
        assert!(!device.screen.ink);
        assert!(
            device
                .execute(&json!({"type":"computer.ink"}))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn ios_drawing_follows_the_overlay_and_view_settings() -> Result<()> {
        let text = json!({"type":"computer.ink","tool":"text1","text":"Hi","points":[[9,9]]});
        let pen = json!({"type":"computer.ink","tool":"pen","points":[[9,9],[99,99]]});
        for (args, writes, draws) in [
            (&[][..], true, true),
            (&["--ios-view", "text"][..], true, false),
        ] {
            let mut opts = Options::parse_from([&["freefall", "--mode", "ios"], args].concat());
            opts.print_context = true;
            let mut device = Backend::open(&opts).await?;
            assert!(device.screen.ink);
            assert_eq!(device.execute(&text).await.is_ok(), writes);
            assert_eq!(device.execute(&pen).await.is_ok(), draws);
        }
        Ok(())
    }

    #[tokio::test]
    async fn wda_enables_ios_input_with_no_drawing() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--mode", "ios", "--no-overlay"]);
        let mut device = Backend::open(&opts).await?;
        assert!(matches!(device.input, Input::Ios(_)));
        assert!(!device.screen.ink);
        assert!(
            device
                .execute(&json!({"type":"computer.ink"}))
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn linux_backends_construct_lazily_without_touching_host() -> Result<()> {
        for compositor in [
            capture::Compositor::X11,
            capture::Compositor::GnomeWayland,
            capture::Compositor::KdeWayland,
            capture::Compositor::GenericWayland,
        ] {
            let monitor = Monitor::default_for(compositor);
            let screen = monitor.screen;
            let (linux, capture) = Linux::new(monitor, None, false);
            let backend = Backend {
                screen,
                capture,
                renderer: None,
                input: Input::Linux(Box::new(linux)),
                actions: Actions::default(),
                step: 1,
            };
            assert!(backend.modifiers().is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn reset_succeeds_when_overlay_channel_is_closed() -> Result<()> {
        let monitor = Monitor::default_for(capture::Compositor::Niri);
        let screen = monitor.screen;
        let (linux, capture) = Linux::new(monitor, None, false);
        let (renderer, requests) = Renderer::channel();
        drop(requests);
        assert!(renderer.is_closed());
        let mut backend = Backend {
            screen,
            capture,
            renderer: Some(renderer),
            input: Input::Linux(Box::new(linux)),
            actions: Actions::default(),
            step: 3,
        };
        backend.reset().await?;
        assert_eq!(backend.step, 1);
        Ok(())
    }

    #[tokio::test]
    async fn view_only_portal_backend_supports_overlay_ink_and_reset() -> Result<()> {
        for compositor in [
            capture::Compositor::GnomeWayland,
            capture::Compositor::KdeWayland,
        ] {
            let monitor = Monitor::default_for(compositor);
            let screen = monitor.screen;
            let (linux, capture) = Linux::new(monitor, None, false);
            let renderer = Renderer::sandbox(false)?;
            let initial = renderer.frame().await?;
            let mut backend = Backend {
                screen,
                capture,
                renderer: Some(renderer.clone()),
                input: Input::Linux(Box::new(linux)),
                actions: Actions::default(),
                step: 1,
            };

            backend
                .execute(&json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "text": "View only",
                    "points": ["100,100"]
                }))
                .await?;
            assert!(renderer.frame().await? != initial);

            backend
                .execute(&json!({"type": "computer.wait", "ms": 0}))
                .await?;
            backend
                .execute(&json!({"type": "computer.inspect"}))
                .await?;

            for cmd in [
                json!({"type": "computer.click", "x": 100, "y": 100}),
                json!({"type": "computer.text", "text": "blocked"}),
                json!({"type": "computer.hotkey", "name": "spotlight"}),
            ] {
                let err = backend.execute(&cmd).await.unwrap_err();
                assert!(err.to_string().contains("view-only"), "{cmd}: {err:#}");
            }

            backend.reset().await?;
            assert!(renderer.frame().await? == initial);
        }
        Ok(())
    }
}
