//! Click-through transparent annotation overlays:
//! - Linux Wayland: `wlr-layer-shell` surface with an empty input region.
//! - Windows: topmost `WS_EX_LAYERED | WS_EX_TRANSPARENT` Win32 window updated
//!   via `UpdateLayeredWindow`.

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputTarget {
    Name(String),
    Rect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

#[cfg(any(windows, test))]
pub(crate) const MAX_OVERLAY_PIXELS: u64 = 64 * 1024 * 1024;

#[cfg(any(windows, test))]
type OverlayMonitorRect = (String, (i32, i32, u32, u32), bool);

/// Target physical monitor rectangle and optional video crop for a Windows overlay window.
#[derive(Clone, Debug, PartialEq)]
pub struct WinOverlayTarget {
    pub device_name: Option<String>,
    pub rect: (i32, i32, u32, u32),
    pub view: Option<crate::ink::View>,
}

#[cfg(any(windows, test))]
pub(crate) fn validate_overlay_rect(rect: (i32, i32, u32, u32)) -> bool {
    let (_, _, width, height) = rect;
    width > 0
        && height > 0
        && i32::try_from(width).is_ok()
        && i32::try_from(height).is_ok()
        && u64::from(width) * u64::from(height) <= MAX_OVERLAY_PIXELS
}

/// Choose the updated physical rect for a Windows overlay after `WM_DISPLAYCHANGE`.
///
/// Matches by `device_name` first. In single-monitor mode (`allow_primary_fallback = true`),
/// falls back to the monitor containing the previous center, then primary, then first valid.
/// In multi-monitor mode (`allow_primary_fallback = false`), a missing named display returns
/// `None` so its window hides cleanly instead of colliding with another monitor's overlay.
#[cfg(any(windows, test))]
pub(crate) fn reconcile_windows_overlay_rect(
    device_name: Option<&str>,
    current_rect: (i32, i32, u32, u32),
    allow_primary_fallback: bool,
    available: &[OverlayMonitorRect],
) -> Option<(i32, i32, u32, u32)> {
    let valid: Vec<_> = available
        .iter()
        .filter(|(_, rect, _)| validate_overlay_rect(*rect))
        .collect();
    if let Some(name) = device_name
        && let Some((_, rect, _)) = valid
            .iter()
            .find(|(cand, _, _)| cand.eq_ignore_ascii_case(name))
    {
        return Some(*rect);
    }
    if device_name.is_none() || allow_primary_fallback {
        let (x, y, w, h) = current_rect;
        let cx = i64::from(x) + i64::from(w / 2);
        let cy = i64::from(y) + i64::from(h / 2);
        if let Some((_, rect, _)) = valid.iter().find(|(_, (mx, my, mw, mh), _)| {
            cx >= i64::from(*mx)
                && cy >= i64::from(*my)
                && cx < i64::from(*mx) + i64::from(*mw)
                && cy < i64::from(*my) + i64::from(*mh)
        }) {
            return Some(*rect);
        }
    }
    if allow_primary_fallback {
        valid
            .iter()
            .find(|(_, _, primary)| *primary)
            .or_else(|| valid.first())
            .map(|(_, rect, _)| *rect)
    } else {
        None
    }
}

/// An output's name and its logical x, y, width and height.
#[cfg(target_os = "linux")]
pub type LogicalOutput = (String, (i32, i32, u32, u32));

#[cfg(target_os = "linux")]
pub use linux::{Overlay, WaylandOutputs, layer_shell_version, logical_outputs};

#[cfg(windows)]
pub use windows_overlay::WinOverlay;

#[cfg(target_os = "linux")]
mod linux {
    use std::{
        env,
        fs::File,
        io::{ErrorKind, Write},
        os::fd::AsFd,
        time::{Duration, Instant},
    };

    use anyhow::{Context as _, Result, anyhow, ensure};
    use tiny_skia::{Color as SkiaColor, Pixmap};
    use tokio::{
        io::unix::AsyncFd,
        sync::{mpsc, oneshot},
    };
    use wayland_client::{
        Connection, Dispatch, EventQueue, QueueHandle,
        backend::WaylandError,
        delegate_dispatch, delegate_noop,
        globals::{GlobalList, GlobalListContents, registry_queue_init},
        protocol::{
            wl_buffer::{self, WlBuffer},
            wl_compositor::WlCompositor,
            wl_output::{self, WlOutput},
            wl_region::WlRegion,
            wl_registry,
            wl_shm::{self, WlShm},
            wl_shm_pool::WlShmPool,
            wl_surface::WlSurface,
        },
    };
    use wayland_protocols::{
        wp::{
            fractional_scale::v1::client::{
                wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
                wp_fractional_scale_v1::{self, WpFractionalScaleV1},
            },
            viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
        },
        xdg::xdg_output::zv1::client::{
            zxdg_output_manager_v1::ZxdgOutputManagerV1,
            zxdg_output_v1::{self, ZxdgOutputV1},
        },
    };
    use wayland_protocols_wlr::layer_shell::v1::client::{
        zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
        zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
    };

    use super::{LogicalOutput, OutputTarget};
    use crate::{
        ink::{Ink, View, pixmap_to_bgra_in_place},
        protocol::Screen,
        renderer::Request,
    };

    #[derive(Clone, Debug)]
    struct OutputInfo {
        global_name: u32,
        output: WlOutput,
        name: Option<String>,
        logical_pos: Option<(i32, i32)>,
        logical_size: Option<(u32, u32)>,
    }

    #[derive(Default)]
    pub struct WaylandOutputs {
        outputs: Vec<OutputInfo>,
    }

    struct State {
        outputs: WaylandOutputs,
        dimensions: (u32, u32),
        scale_120: u32,
        resized: bool,
        closed: bool,
    }

    impl Default for State {
        fn default() -> Self {
            Self {
                outputs: WaylandOutputs::default(),
                dimensions: (0, 0),
                scale_120: 120,
                resized: false,
                closed: false,
            }
        }
    }

    impl AsMut<WaylandOutputs> for State {
        fn as_mut(&mut self) -> &mut WaylandOutputs {
            &mut self.outputs
        }
    }

    delegate_dispatch!(State: [WlOutput: usize] => WaylandOutputs);
    delegate_dispatch!(State: [ZxdgOutputV1: usize] => WaylandOutputs);
    delegate_noop!(State: ignore WlCompositor);
    delegate_noop!(State: ignore WlSurface);
    delegate_noop!(State: ignore WlRegion);
    delegate_noop!(State: ignore WlShm);
    delegate_noop!(State: ignore WlShmPool);
    delegate_noop!(State: ignore ZwlrLayerShellV1);
    delegate_noop!(State: ignore ZxdgOutputManagerV1);
    delegate_noop!(State: ignore WpFractionalScaleManagerV1);
    delegate_noop!(State: ignore WpViewporter);
    delegate_noop!(State: ignore WpViewport);

    impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
        fn event(
            _: &mut Self,
            _: &wl_registry::WlRegistry,
            _: wl_registry::Event,
            _: &GlobalListContents,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }

    impl<D> Dispatch<WlOutput, usize, D> for WaylandOutputs
    where
        D: Dispatch<WlOutput, usize> + AsMut<WaylandOutputs>,
    {
        fn event(
            state: &mut D,
            _: &WlOutput,
            event: wl_output::Event,
            &idx: &usize,
            _: &Connection,
            _: &QueueHandle<D>,
        ) {
            if let wl_output::Event::Name { name } = event
                && let Some(info) = state.as_mut().outputs.get_mut(idx)
            {
                info.name = Some(name);
            }
        }
    }

    impl<D> Dispatch<ZxdgOutputV1, usize, D> for WaylandOutputs
    where
        D: Dispatch<ZxdgOutputV1, usize> + AsMut<WaylandOutputs>,
    {
        fn event(
            state: &mut D,
            _: &ZxdgOutputV1,
            event: zxdg_output_v1::Event,
            &idx: &usize,
            _: &Connection,
            _: &QueueHandle<D>,
        ) {
            let Some(info) = state.as_mut().outputs.get_mut(idx) else {
                return;
            };
            match event {
                zxdg_output_v1::Event::Name { name } => {
                    if info.name.is_none() {
                        info.name = Some(name);
                    }
                }
                zxdg_output_v1::Event::LogicalPosition { x, y } => {
                    info.logical_pos = Some((x, y));
                }
                zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                    info.logical_size = Some((width as u32, height as u32));
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WpFractionalScaleV1, ()> for State {
        fn event(
            state: &mut Self,
            _: &WpFractionalScaleV1,
            event: wp_fractional_scale_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
                && scale > 0
                && state.scale_120 != scale
            {
                state.scale_120 = scale;
                state.resized = true;
            }
        }
    }

    impl Dispatch<WlBuffer, ()> for State {
        fn event(
            _: &mut Self,
            buffer: &WlBuffer,
            event: wl_buffer::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if let wl_buffer::Event::Release = event {
                buffer.destroy();
            }
        }
    }

    impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
        fn event(
            state: &mut Self,
            layer: &ZwlrLayerSurfaceV1,
            event: zwlr_layer_surface_v1::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                zwlr_layer_surface_v1::Event::Configure {
                    serial,
                    width,
                    height,
                } => {
                    layer.ack_configure(serial);
                    state.resized |= state.dimensions != (width, height);
                    state.dimensions = (width, height);
                }
                zwlr_layer_surface_v1::Event::Closed => state.closed = true,
                _ => {}
            }
        }
    }

    pub(crate) fn scaled_buffer_size(logical_w: u32, logical_h: u32, scale_120: u32) -> (u32, u32) {
        if scale_120 == 0 || scale_120 == 120 {
            return (logical_w, logical_h);
        }
        let scale = f64::from(scale_120) / 120.0;
        let w = (f64::from(logical_w) * scale).round().max(1.0) as u32;
        let h = (f64::from(logical_h) * scale).round().max(1.0) as u32;
        (w, h)
    }

    type OutputSummary<'a> = (Option<&'a str>, Option<(i32, i32)>, Option<(u32, u32)>);

    fn select_output_index(outputs: &[OutputSummary<'_>], target: &OutputTarget) -> Option<usize> {
        match target {
            OutputTarget::Name(name) => outputs
                .iter()
                .position(|(n, _, _)| n.is_some_and(|candidate| candidate == name)),
            OutputTarget::Rect {
                x,
                y,
                width,
                height,
            } => outputs
                .iter()
                .position(|(_, pos, size)| {
                    *pos == Some((*x, *y)) && *size == Some((*width, *height))
                })
                .or_else(|| {
                    outputs
                        .iter()
                        .position(|(_, _, size)| *size == Some((*width, *height)))
                }),
        }
    }

    impl WaylandOutputs {
        pub fn discover<D>(
            globals: &GlobalList,
            queue: &mut EventQueue<D>,
            state: &mut D,
        ) -> Result<()>
        where
            D: Dispatch<WlOutput, usize>
                + Dispatch<ZxdgOutputV1, usize>
                + Dispatch<ZxdgOutputManagerV1, ()>
                + AsMut<Self>
                + 'static,
        {
            let q = queue.handle();
            let outputs = &mut state.as_mut().outputs;
            let xdg_output_mgr: Option<ZxdgOutputManagerV1> = globals.bind(&q, 1..=3, ()).ok();
            let mut xdg_outputs = Vec::new();
            globals.contents().with_list(|list| {
                for g in list.iter().filter(|g| g.interface == "wl_output") {
                    let version = g.version.min(4);
                    let idx = outputs.len();
                    let wl_out: WlOutput = globals.registry().bind(g.name, version, &q, idx);
                    if let Some(mgr) = &xdg_output_mgr {
                        xdg_outputs.push(mgr.get_xdg_output(&wl_out, &q, idx));
                    }
                    outputs.push(OutputInfo {
                        global_name: g.name,
                        output: wl_out,
                        name: None,
                        logical_pos: None,
                        logical_size: None,
                    });
                }
            });
            queue.roundtrip(state)?;
            for xdg in xdg_outputs {
                xdg.destroy();
            }
            Ok(())
        }

        fn find(&self, target: &OutputTarget) -> Option<&OutputInfo> {
            let summary: Vec<_> = self
                .outputs
                .iter()
                .map(|o| (o.name.as_deref(), o.logical_pos, o.logical_size))
                .collect();
            select_output_index(&summary, target).map(|idx| &self.outputs[idx])
        }

        pub fn named(&self, name: &str) -> Result<(&WlOutput, u32)> {
            self.find(&OutputTarget::Name(name.to_owned()))
                .map(|info| (&info.output, info.global_name))
                .with_context(|| format!("Output {name} missing from Wayland registry"))
        }
    }

    const FRAME_INTERVAL: Duration = Duration::from_millis(25);

    pub struct Overlay {
        conn: Connection,
        queue: EventQueue<State>,
        state: State,
        layer: ZwlrLayerSurfaceV1,
        surface: WlSurface,
        viewport: Option<WpViewport>,
        fractional: Option<WpFractionalScaleV1>,
        shm: WlShm,
        ink: Ink,
        visible: bool,
        view: Option<View>,
        next_frame: Option<Instant>,
        scratch: Option<Pixmap>,
    }

    pub fn layer_shell_version() -> Result<u32> {
        let conn = Connection::connect_to_env()?;
        let (globals, _) = registry_queue_init::<State>(&conn)?;
        globals.contents().with_list(|list| {
            list.iter()
                .find(|g| g.interface == "zwlr_layer_shell_v1")
                .map(|g| g.version)
                .context("Compositor does not advertise wlr-layer-shell")
        })
    }

    /// Names and logical rectangles of the compositor's outputs, from `xdg-output`.
    pub fn logical_outputs() -> Result<Vec<LogicalOutput>> {
        let conn = Connection::connect_to_env()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let mut state = State::default();
        WaylandOutputs::discover(&globals, &mut queue, &mut state)?;
        Ok(state
            .outputs
            .outputs
            .iter()
            .filter_map(|output| {
                let name = output.name.clone()?;
                let (x, y) = output.logical_pos?;
                let (width, height) = output.logical_size?;
                Some((name, (x, y, width, height)))
            })
            .collect())
    }

    fn next_animation_deadline(previous: Option<Instant>, now: Instant, end: Instant) -> Instant {
        let step = match previous {
            Some(deadline) if deadline > now => deadline.min(now + FRAME_INTERVAL),
            Some(deadline) if deadline + FRAME_INTERVAL > now => deadline + FRAME_INTERVAL,
            _ => now + FRAME_INTERVAL,
        };
        step.min(end).max(now + Duration::from_millis(1))
    }

    // Each wl_shm frame gets a fresh file. Leave transparent blocks sparse and
    // combine adjacent ink blocks into a single write.
    fn write_animated_frame(file: &File, bgra: &[u8]) -> std::io::Result<()> {
        use std::os::unix::fs::FileExt;

        const BLANK: &[u8] = &[0; 4096];
        file.set_len(bgra.len() as u64)?;
        let mut start = None;
        for (index, block) in bgra.chunks(BLANK.len()).enumerate() {
            let offset = index * BLANK.len();
            if block != &BLANK[..block.len()] {
                start.get_or_insert(offset);
            } else if let Some(from) = start.take() {
                file.write_all_at(&bgra[from..offset], from as u64)?;
            }
        }
        if let Some(from) = start {
            file.write_all_at(&bgra[from..], from as u64)?;
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn render_frame(
        ink: &Ink,
        scratch: &mut Option<Pixmap>,
        visible: bool,
        view: Option<View>,
        previous_deadline: Option<Instant>,
        width: u32,
        height: u32,
        now: Instant,
    ) -> Result<(File, Option<Instant>)> {
        let mut file = match env::var_os("XDG_RUNTIME_DIR") {
            Some(dir) => tempfile::tempfile_in(dir)?,
            None => tempfile::tempfile()?,
        };
        if visible && !ink.is_empty() {
            let mut pixmap = match scratch.take() {
                Some(mut existing) if existing.width() == width && existing.height() == height => {
                    existing.fill(SkiaColor::TRANSPARENT);
                    existing
                }
                _ => Pixmap::new(width, height).context("Failed to allocate overlay buffer")?,
            };
            let next_frame = if ink.typewriter_enabled() {
                ink.paint_at(&mut pixmap, width as i32, height as i32, view, now)?
                    .map(|end| next_animation_deadline(previous_deadline, now, end))
            } else {
                ink.paint_view(&mut pixmap, width as i32, height as i32, view)?;
                None
            };
            pixmap_to_bgra_in_place(&mut pixmap);
            if next_frame.is_some() {
                write_animated_frame(&file, pixmap.data())?;
                *scratch = Some(pixmap);
            } else {
                file.write_all(pixmap.data())?;
            }
            Ok((file, next_frame))
        } else {
            *scratch = None;
            // A fresh file reads as transparent ARGB without painting or copying pixels.
            file.set_len(u64::from(width) * u64::from(height) * 4)?;
            Ok((file, None))
        }
    }

    impl Overlay {
        pub fn open(
            screen: Screen,
            target: Option<&OutputTarget>,
            view: Option<View>,
            visible: bool,
            typewriter: bool,
        ) -> Result<Self> {
            let conn = Connection::connect_to_env()?;
            let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
            let q = queue.handle();
            let compositor: WlCompositor = globals.bind(&q, 1..=4, ())?;
            let shm: WlShm = globals.bind(&q, 1..=1, ())?;
            let shell: ZwlrLayerShellV1 = globals
                .bind(&q, 1..=4, ())
                .context("Missing wlr-layer-shell")?;
            let mut state = State::default();
            let output = if let Some(target) = target {
                WaylandOutputs::discover(&globals, &mut queue, &mut state)?;
                match target {
                    OutputTarget::Name(name) => Some(state.outputs.named(name)?.0),
                    OutputTarget::Rect { .. } => {
                        state.outputs.find(target).map(|info| &info.output)
                    }
                }
            } else {
                None
            };

            let surface = compositor.create_surface(&q, ());
            let region = compositor.create_region(&q, ());
            surface.set_input_region(Some(&region));
            region.destroy();

            let (viewport, fractional) = if let (Ok(vp_mgr), Ok(fs_mgr)) = (
                globals.bind::<WpViewporter, _, _>(&q, 1..=1, ()),
                globals.bind::<WpFractionalScaleManagerV1, _, _>(&q, 1..=1, ()),
            ) {
                let vp = vp_mgr.get_viewport(&surface, &q, ());
                let fs = fs_mgr.get_fractional_scale(&surface, &q, ());
                (Some(vp), Some(fs))
            } else {
                (None, None)
            };

            let layer = shell.get_layer_surface(
                &surface,
                output,
                Layer::Overlay,
                "freefall-overlay".into(),
                &q,
                (),
            );
            layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
            layer.set_exclusive_zone(-1);
            layer.set_keyboard_interactivity(KeyboardInteractivity::None);
            layer.set_size(0, 0);
            surface.commit();
            queue.roundtrip(&mut state)?;
            while !state.resized && !state.closed {
                queue.blocking_dispatch(&mut state)?;
            }
            let mut overlay = Self {
                conn,
                queue,
                state,
                layer,
                surface,
                viewport,
                fractional,
                shm,
                ink: Ink::with_typewriter(screen.width, screen.height, typewriter),
                visible,
                view,
                next_frame: None,
                scratch: None,
            };
            overlay.redraw(visible)?;
            overlay.queue.roundtrip(&mut overlay.state)?;
            ensure!(!overlay.state.closed, "Compositor rejected the overlay");
            Ok(overlay)
        }

        pub fn set_text_areas(&mut self, views: &[View]) {
            self.ink.set_text_areas(views);
        }

        fn redraw_ink(&mut self) -> Result<()> {
            if self.visible {
                self.redraw(true)?;
            }
            Ok(())
        }

        fn redraw(&mut self, visible: bool) -> Result<()> {
            let (logical_w, logical_h) = self.state.dimensions;
            ensure!(
                logical_w > 0
                    && logical_h > 0
                    && u64::from(logical_w) * u64::from(logical_h) <= 64 * 1024 * 1024,
                "Invalid overlay dimensions"
            );
            let (buf_w, buf_h) = if let Some(viewport) = &self.viewport {
                viewport.set_destination(logical_w as i32, logical_h as i32);
                scaled_buffer_size(logical_w, logical_h, self.state.scale_120)
            } else {
                (logical_w, logical_h)
            };
            ensure!(
                buf_w > 0 && buf_h > 0 && u64::from(buf_w) * u64::from(buf_h) <= 64 * 1024 * 1024,
                "Invalid scaled overlay dimensions"
            );
            let (w, h) = (buf_w as i32, buf_h as i32);
            let (file, next_frame) = render_frame(
                &self.ink,
                &mut self.scratch,
                visible,
                self.view,
                self.next_frame,
                buf_w,
                buf_h,
                Instant::now(),
            )?;
            let stride = w * 4;
            let q = self.queue.handle();
            let pool = self.shm.create_pool(file.as_fd(), stride * h, &q, ());
            let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, &q, ());
            pool.destroy();
            self.surface.attach(Some(&buffer), 0, 0);
            self.surface
                .damage(0, 0, logical_w as i32, logical_h as i32);
            self.surface.commit();
            self.queue.flush()?;
            self.visible = visible;
            self.next_frame = next_frame;
            self.state.resized = false;
            Ok(())
        }

        pub async fn run(
            mut self,
            screen: Screen,
            mut requests: mpsc::Receiver<Request>,
        ) -> Result<()> {
            // Keep the command queue across surfaces so every renderer clone follows the switch.
            while let Some((name, reply)) = self.serve(&mut requests).await? {
                match Self::open(
                    screen,
                    Some(&OutputTarget::Name(name)),
                    self.view,
                    self.visible,
                    self.ink.typewriter_enabled(),
                ) {
                    Ok(next) => {
                        self = next;
                        let _ = reply.send(Ok(()));
                    }
                    Err(error) => {
                        let _ = reply.send(Err(error));
                        break;
                    }
                }
            }
            Ok(())
        }

        async fn serve(
            &mut self,
            requests: &mut mpsc::Receiver<Request>,
        ) -> Result<Option<(String, oneshot::Sender<Result<()>>)>> {
            let fd = self.conn.as_fd().try_clone_to_owned()?;
            // SAFETY: AsyncFd exclusively owns this duplicate for the entire registration.
            let socket = unsafe { AsyncFd::register(fd)? };
            let next = loop {
                self.queue.dispatch_pending(&mut self.state)?;
                ensure!(!self.state.closed, "Overlay closed by the compositor");
                if self.state.resized {
                    self.redraw(self.visible)?;
                }
                self.queue.flush()?;
                let Some(read) = self.queue.prepare_read() else {
                    continue;
                };
                let next_frame = self
                    .next_frame
                    .filter(|_| self.visible && self.ink.typewriter_enabled());
                tokio::select! {
                    _ = async { tokio::time::sleep_until(next_frame.unwrap().into()).await }, if next_frame.is_some() => {
                        drop(read);
                        self.redraw_ink()?;
                    }
                    ready = socket.readable() => {
                        let mut ready = ready?;
                        match read.read() {
                            // libwayland can report success on EAGAIN or consume only internal events.
                            Ok(0) if rustix::io::ioctl_fionread(socket.get_ref())? == 0 => ready.clear_ready(),
                            Ok(_) => {}
                            Err(WaylandError::Io(e)) if e.kind()==ErrorKind::WouldBlock => ready.clear_ready(),
                            Err(e) => return Err(e.into()),
                        }
                    }
                    request = requests.recv() => {
                        drop(read);
                        match request {
                            None => break None,
                            Some(Request::Retarget(name,reply)) => break Some((name,reply)),
                            Some(Request::Typewriter(enabled, reply)) => {
                                self.ink.set_typewriter(enabled);
                                let result = if !enabled && self.next_frame.take().is_some() {
                                    self.scratch = None;
                                    self.redraw_ink()
                                } else {
                                    Ok(())
                                };
                                let _ = reply.send(result);
                            }
                            Some(Request::Visible(visible,reply)) => {
                                let result = if self.visible == visible { Ok(()) } else { self.redraw(visible) };
                                let _ = reply.send(result);
                            }
                            Some(Request::Apply(cmd,reply)) => {
                                let result = self.ink.apply(&cmd).and_then(|cleared| self.redraw_ink().map(|_| crate::renderer::Applied { cleared, step: 0 }));
                                let _ = reply.send(result);
                            }
                            Some(Request::Status(text,tone,reply)) => {
                                self.ink.set_status(text,tone.tone());
                                let _ = reply.send(self.redraw_ink());
                            }
                            Some(Request::Reset(reply)) => {
                                self.ink.reset();
                                self.next_frame = None;
                                self.scratch = None;
                                let was_visible = self.visible;
                                self.visible = true;
                                let result = if was_visible {
                                    self.redraw(true)
                                } else {
                                    Ok(())
                                };
                                let _ = reply.send(result);
                            }
                            Some(Request::Frame(reply)) => {
                                let _ = reply.send(Err(anyhow!("Use grim or PipeWire for Wayland capture")));
                            }
                            Some(Request::RawFrame(reply)) => {
                                let _ = reply.send(Err(anyhow!("Use grim or PipeWire for Wayland capture")));
                            }
                        }
                    }
                }
            };
            if let Some(fs) = self.fractional.take() {
                fs.destroy();
            }
            if let Some(vp) = self.viewport.take() {
                vp.destroy();
            }
            self.layer.destroy();
            self.surface.destroy();
            if next.is_some() {
                self.queue.roundtrip(&mut self.state)?;
            } else {
                self.queue.flush()?;
            }
            Ok(next)
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn output_matching_handles_name_exact_rect_and_size_fallback() {
            let outputs = [
                (Some("DP-1"), Some((0, 0)), Some((1920, 1080))),
                (Some("DP-2"), Some((1920, 0)), Some((2560, 1440))),
            ];
            assert_eq!(
                select_output_index(&outputs, &OutputTarget::Name("DP-2".into())),
                Some(1)
            );
            assert_eq!(
                select_output_index(
                    &outputs,
                    &OutputTarget::Rect {
                        x: 1920,
                        y: 0,
                        width: 2560,
                        height: 1440
                    }
                ),
                Some(1)
            );
            assert_eq!(
                select_output_index(
                    &outputs,
                    &OutputTarget::Rect {
                        x: 100,
                        y: 100,
                        width: 2560,
                        height: 1440
                    }
                ),
                Some(1)
            );
            assert_eq!(
                select_output_index(&outputs, &OutputTarget::Name("HDMI-1".into())),
                None
            );
        }

        #[test]
        fn fractional_scale_computes_physical_buffer_size() {
            assert_eq!(scaled_buffer_size(1920, 1080, 120), (1920, 1080));
            assert_eq!(scaled_buffer_size(1920, 1080, 150), (2400, 1350));
            assert_eq!(scaled_buffer_size(1920, 1080, 180), (2880, 1620));
            assert_eq!(scaled_buffer_size(1920, 1080, 240), (3840, 2160));
        }

        #[test]
        fn hidden_or_empty_frame_file_is_transparent() -> Result<()> {
            use std::io::{Read, Seek, SeekFrom};

            let read_all = |mut file: File| -> Result<Vec<u8>> {
                file.seek(SeekFrom::Start(0))?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            };

            let now = Instant::now();
            let mut scratch = None;
            let mut ink = Ink::new(64, 32);
            let (file, next) = render_frame(&ink, &mut scratch, true, None, None, 64, 32, now)?;
            assert!(next.is_none() && scratch.is_none());
            let empty = read_all(file)?;
            assert_eq!(empty.len(), 64 * 32 * 4);
            assert!(empty.iter().all(|&b| b == 0));

            ink.apply(&serde_json::json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "cyan",
                "size": 6,
                "points": ["8,8", "56,24"]
            }))?;
            let (file, next) = render_frame(&ink, &mut scratch, false, None, None, 64, 32, now)?;
            assert!(next.is_none() && scratch.is_none());
            let hidden = read_all(file)?;
            assert_eq!(hidden.len(), 64 * 32 * 4);
            assert!(hidden.iter().all(|&b| b == 0));

            let (file, next) = render_frame(&ink, &mut scratch, true, None, None, 64, 32, now)?;
            assert!(next.is_none() && scratch.is_none());
            let shown = read_all(file)?;
            assert_eq!(shown.len(), 64 * 32 * 4);
            assert!(shown.iter().any(|&b| b != 0));
            Ok(())
        }

        #[test]
        fn next_animation_deadline_paces_frames_and_clamps_to_settle() {
            let t0 = Instant::now();
            let end = t0 + Duration::from_millis(200);
            let first = next_animation_deadline(None, t0, end);
            assert_eq!(first, t0 + FRAME_INTERVAL);

            // Drift-free stepping when waking slightly after deadline.
            let second =
                next_animation_deadline(Some(first), first + Duration::from_millis(2), end);
            assert_eq!(second, first + FRAME_INTERVAL);

            // Long stall skips missed frames instead of bursting.
            let stalled = t0 + Duration::from_millis(120);
            assert_eq!(
                next_animation_deadline(Some(first), stalled, end),
                stalled + FRAME_INTERVAL
            );

            // Final tick clamps to exact settle instant, with a 1ms minimum floor.
            let near = end - Duration::from_millis(10);
            assert_eq!(next_animation_deadline(None, near, end), end);
            let tiny = end - Duration::from_micros(200);
            assert_eq!(
                next_animation_deadline(None, tiny, end),
                tiny + Duration::from_millis(1)
            );
        }

        #[test]
        fn sparse_animation_preserves_empty_gaps_and_partial_final_blocks() -> Result<()> {
            use std::io::Read;
            let mut frame = vec![0; 6 * 4096 + 12];
            for index in [4096, 3 * 4096 - 1, 4 * 4096, frame.len() - 1] {
                frame[index] = 0xff;
            }
            let mut file = tempfile::tempfile()?;
            write_animated_frame(&file, &frame)?;
            let mut actual = Vec::new();
            file.read_to_end(&mut actual)?;
            assert_eq!(actual, frame);
            Ok(())
        }

        #[test]
        fn typewriter_render_frame_stops_when_disabled_hidden_or_settled() -> Result<()> {
            use std::io::{Read, Seek, SeekFrom};

            let read_all = |mut file: File| -> Result<Vec<u8>> {
                file.seek(SeekFrom::Start(0))?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes)?;
                Ok(bytes)
            };

            let t0 = Instant::now();
            let mut scratch = None;
            let mut ink = Ink::with_typewriter(320, 120, true);
            ink.apply_at(
                &serde_json::json!({
                    "type": "computer.ink",
                    "tool": "text1",
                    "color": "cyan",
                    "size": 24,
                    "points": [[40, 20]],
                    "text": "Hello typewriter"
                }),
                t0,
            )?;

            // Enabled + visible schedules a timer and reuses scratch while animating.
            let (_, active_next) =
                render_frame(&ink, &mut scratch, true, None, None, 320, 120, t0)?;
            assert!(active_next.is_some() && scratch.is_some());

            // Partial erasure during reveal persists across hide/show and settling.
            assert!(ink.apply_at(
                &serde_json::json!({
                    "type": "computer.ink",
                    "tool": "eraser",
                    "size": 20,
                    "points": [[60, 40]]
                }),
                t0 + Duration::from_millis(20)
            )?);

            // Hiding cancels the timer, drops scratch, and emits a fully transparent buffer.
            let (hidden_file, hidden_next) = render_frame(
                &ink,
                &mut scratch,
                false,
                None,
                active_next,
                320,
                120,
                t0 + Duration::from_millis(25),
            )?;
            assert!(hidden_next.is_none() && scratch.is_none());
            assert!(read_all(hidden_file)?.iter().all(|&b| b == 0));

            // Restoring mid-reveal resumes with the erased pixel still clear.
            let (resumed_file, resumed_next) = render_frame(
                &ink,
                &mut scratch,
                true,
                None,
                None,
                320,
                120,
                t0 + Duration::from_millis(40),
            )?;
            assert!(resumed_next.is_some());
            let resumed = read_all(resumed_file)?;
            let idx = (40 * 320 + 60) * 4;
            assert_eq!(resumed[idx + 3], 0);

            // Settled frame drops timer and scratch and keeps the erased pixel transparent.
            let (settled_file, settled_next) = render_frame(
                &ink,
                &mut scratch,
                true,
                None,
                resumed_next,
                320,
                120,
                t0 + Duration::from_secs(5),
            )?;
            assert!(settled_next.is_none() && scratch.is_none());
            let settled = read_all(settled_file)?;
            assert_eq!(settled[idx + 3], 0);
            assert!(settled.iter().any(|&b| b != 0));
            Ok(())
        }
    }
}

#[cfg(any(windows, test))]
mod win_surface {
    use anyhow::{Context as _, Result, ensure};
    use tiny_skia::Pixmap;

    use crate::ink::{Ink, View};

    pub(crate) const MAX_OVERLAY_PIXELS: u64 = 64 * 1024 * 1024;

    pub(crate) fn validate_overlay_dimensions(width: u32, height: u32) -> Result<()> {
        ensure!(
            width > 0
                && height > 0
                && width <= i32::MAX as u32
                && height <= i32::MAX as u32
                && u64::from(width) * u64::from(height) <= MAX_OVERLAY_PIXELS,
            "Invalid Windows overlay dimensions: {width}x{height}"
        );
        Ok(())
    }

    pub(crate) fn is_all_zero(bytes: &[u8]) -> bool {
        let (chunks, rem) = bytes.as_chunks::<8>();
        chunks.iter().all(|c| u64::from_ne_bytes(*c) == 0) && rem.iter().all(|&b| b == 0)
    }

    pub(crate) fn copy_rgba_to_bgra(src: &[u8], dst: &mut [u8]) {
        debug_assert_eq!(src.len(), dst.len());
        for (s, d) in src
            .as_chunks::<4>()
            .0
            .iter()
            .zip(dst.as_chunks_mut::<4>().0)
        {
            d[0] = s[2];
            d[1] = s[1];
            d[2] = s[0];
            d[3] = s[3];
        }
    }

    pub(crate) fn union_bounds(
        a: Option<(usize, usize)>,
        b: Option<(usize, usize)>,
    ) -> Option<(usize, usize)> {
        match (a, b) {
            (Some((a0, a1)), Some((b0, b1))) => Some((a0.min(b0), a1.max(b1))),
            (Some(range), None) | (None, Some(range)) => Some(range),
            (None, None) => None,
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum PresentAction {
        /// Backing buffer and presented layered window are already up to date.
        Skip,
        /// Present the full layered window (required on first update and after resize).
        Full,
        /// Present only the dirty horizontal scanline band `[top, bottom)`.
        Band { top: u32, bottom: u32 },
    }

    /// Persistent CPU rendering state for the Windows layered overlay.
    ///
    /// Lazily allocates and reuses a single `Pixmap`, tracks dirty scanline spans
    /// to avoid full-buffer clears/copies on sparse ink, and avoids touching pixels
    /// when ink remains empty.
    pub(crate) struct LayeredSurface {
        dimensions: (u32, u32),
        pixmap: Option<Pixmap>,
        pixmap_dirty: Option<(usize, usize)>,
        backing_dirty: Option<(usize, usize)>,
        presented: bool,
        pub(super) presented_clear: bool,
    }

    impl LayeredSurface {
        pub(crate) fn new(dimensions: (u32, u32)) -> Result<Self> {
            validate_overlay_dimensions(dimensions.0, dimensions.1)?;
            Ok(Self {
                dimensions,
                pixmap: None,
                pixmap_dirty: None,
                backing_dirty: None,
                presented: false,
                presented_clear: false,
            })
        }

        pub(crate) fn reset_for_dimensions(&mut self, dimensions: (u32, u32)) -> Result<bool> {
            validate_overlay_dimensions(dimensions.0, dimensions.1)?;
            if self.dimensions == dimensions {
                return Ok(false);
            }
            self.dimensions = dimensions;
            self.pixmap = None;
            self.pixmap_dirty = None;
            self.backing_dirty = None;
            self.presented = false;
            self.presented_clear = false;
            Ok(true)
        }

        pub(super) fn hit(
            &self,
            ink: &Ink,
            point: (i32, i32),
            view: Option<View>,
        ) -> Option<crate::ink::dismiss::Target> {
            // Most of the desktop is clear. Avoid replaying shapes and
            // shaping text unless the displayed pixel actually contains ink.
            let pixel = self
                .pixmap
                .as_ref()?
                .pixel(point.0 as u32, point.1 as u32)?;
            if self.presented_clear || pixel.alpha() == 0 {
                return None;
            }
            ink.hit(point, self.dimensions, view)
        }

        #[cfg(test)]
        pub(crate) fn has_pixmap(&self) -> bool {
            self.pixmap.is_some()
        }

        #[cfg(test)]
        pub(crate) fn backing_dirty_bounds(&self) -> Option<(usize, usize)> {
            self.backing_dirty
        }

        /// Render `ink` into a persistent top-down 32-bit BGRA backing buffer.
        ///
        /// Assumes `dst_bgra` was zero-initialized on creation / resize and is not
        /// mutated externally between calls.
        #[cfg(test)]
        pub(crate) fn render(&mut self, ink: &Ink, dst_bgra: &mut [u8]) -> Result<PresentAction> {
            self.render_view(ink, None, dst_bgra)
        }

        pub(crate) fn render_view(
            &mut self,
            ink: &Ink,
            view: Option<View>,
            dst_bgra: &mut [u8],
        ) -> Result<PresentAction> {
            let (width, height) = self.dimensions;
            let stride = width as usize * 4;
            let expected_len = stride * height as usize;
            ensure!(
                dst_bgra.len() == expected_len,
                "Invalid Windows overlay buffer length: got {}, expected {expected_len}",
                dst_bgra.len()
            );

            if ink.is_empty() {
                if let Some((y0, y1)) = self.backing_dirty.take() {
                    dst_bgra[y0 * stride..y1 * stride].fill(0);
                    let action = if self.presented {
                        PresentAction::Band {
                            top: y0 as u32,
                            bottom: y1 as u32,
                        }
                    } else {
                        PresentAction::Full
                    };
                    self.presented = true;
                    self.presented_clear = true;
                    return Ok(action);
                }
                if !self.presented || !self.presented_clear {
                    self.presented = true;
                    self.presented_clear = true;
                    return Ok(PresentAction::Full);
                }
                return Ok(PresentAction::Skip);
            }

            let pixmap = match &mut self.pixmap {
                Some(existing) if existing.width() == width && existing.height() == height => {
                    if let Some((y0, y1)) = self.pixmap_dirty.take() {
                        existing.data_mut()[y0 * stride..y1 * stride].fill(0);
                    }
                    existing
                }
                slot => {
                    self.pixmap_dirty = None;
                    let created =
                        Pixmap::new(width, height).context("Failed to allocate overlay buffer")?;
                    slot.insert(created)
                }
            };

            if let Err(err) = ink.paint_view(pixmap, width as i32, height as i32, view) {
                self.pixmap_dirty = Some((0, height as usize));
                return Err(err);
            }

            let prev_backing = self.backing_dirty;
            let mut new_dirty: Option<(usize, usize)> = None;
            for (y, (src_row, dst_row)) in pixmap
                .data()
                .chunks_exact(stride)
                .zip(dst_bgra.chunks_exact_mut(stride))
                .enumerate()
            {
                if !is_all_zero(src_row) {
                    copy_rgba_to_bgra(src_row, dst_row);
                    new_dirty = Some(match new_dirty {
                        Some((top, _)) => (top, y + 1),
                        None => (y, y + 1),
                    });
                } else if prev_backing.is_some_and(|(py0, py1)| y >= py0 && y < py1) {
                    dst_row.fill(0);
                }
            }

            self.pixmap_dirty = new_dirty;
            self.backing_dirty = new_dirty;
            let update_band = union_bounds(prev_backing, new_dirty);
            let was_presented = self.presented;
            let was_presented_clear = self.presented_clear;
            self.presented = true;
            self.presented_clear = new_dirty.is_none();

            if !was_presented {
                Ok(PresentAction::Full)
            } else if let Some((top, bottom)) = update_band {
                Ok(PresentAction::Band {
                    top: top as u32,
                    bottom: bottom as u32,
                })
            } else if !was_presented_clear {
                Ok(PresentAction::Full)
            } else {
                Ok(PresentAction::Skip)
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn validate_dimensions_rejects_zero_and_oversized() {
            assert!(validate_overlay_dimensions(1920, 1080).is_ok());
            assert!(validate_overlay_dimensions(3840, 2160).is_ok());
            assert!(validate_overlay_dimensions(0, 1080).is_err());
            assert!(validate_overlay_dimensions(1920, 0).is_err());
            assert!(validate_overlay_dimensions(16384, 16384).is_err());
        }

        #[test]
        fn copy_rgba_to_bgra_swaps_red_and_blue_channels() {
            let src = [10, 20, 30, 40, 255, 128, 0, 200];
            let mut dst = [0u8; 8];
            copy_rgba_to_bgra(&src, &mut dst);
            assert_eq!(dst, [30, 20, 10, 40, 0, 128, 255, 200]);
        }

        #[test]
        fn empty_ink_skips_pixmap_allocation_and_redundant_presents() -> Result<()> {
            let ink = Ink::new(64, 32);
            let mut surface = LayeredSurface::new((64, 32))?;
            let mut backing = vec![0u8; 64 * 32 * 4];

            // First render presents full transparent window without allocating a Pixmap.
            assert_eq!(surface.render(&ink, &mut backing)?, PresentAction::Full);
            assert!(!surface.has_pixmap());
            assert!(is_all_zero(&backing));

            // Subsequent empty renders are a complete no-op.
            assert_eq!(surface.render(&ink, &mut backing)?, PresentAction::Skip);
            assert!(!surface.has_pixmap());
            Ok(())
        }

        #[test]
        fn persistent_surface_reuses_pixmap_tracks_dirty_bands_and_clears_cleanly() -> Result<()> {
            let mut ink = Ink::new(128, 64);
            let mut surface = LayeredSurface::new((128, 64))?;
            let mut backing = vec![0u8; 128 * 64 * 4];

            assert_eq!(surface.render(&ink, &mut backing)?, PresentAction::Full);

            // Draw near the top half.
            ink.apply(&json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "red",
                "size": 4,
                "points": ["16,8", "96,12"]
            }))?;
            let first_draw = surface.render(&ink, &mut backing)?;
            assert!(surface.has_pixmap());
            let PresentAction::Band { top, bottom } = first_draw else {
                panic!("expected dirty band on incremental draw, got {first_draw:?}");
            };
            assert!(bottom < 32, "expected top-half band, got {top}..{bottom}");
            // Red in BGRA has high R (byte 2) and low B (byte 0).
            assert!(
                backing
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 0 && px[2] > px[0])
            );

            // Clear ink and draw near the bottom half: band should cover union of old + new rows,
            // and the old top rows must be zeroed back out.
            ink.reset();
            ink.apply(&json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "blue",
                "size": 4,
                "points": ["16,52", "96,56"]
            }))?;
            let moved = surface.render(&ink, &mut backing)?;
            let PresentAction::Band {
                top: move_top,
                bottom: move_bottom,
            } = moved
            else {
                panic!("expected dirty band covering old and new ink, got {moved:?}");
            };
            assert_eq!(move_top, top);
            assert!(move_bottom > 48);
            // Old top band must be completely cleared.
            let stride = 128 * 4;
            assert!(is_all_zero(&backing[..32 * stride]));
            // New bottom band must have blue pixels (high B at byte 0).
            assert!(
                backing[40 * stride..]
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 0 && px[0] > px[2])
            );
            let bottom_bounds = surface.backing_dirty_bounds().unwrap();
            assert!(bottom_bounds.0 >= 40);

            // Resetting ink clears only the bottom dirty band, then subsequent empty renders skip.
            ink.reset();
            let cleared = surface.render(&ink, &mut backing)?;
            assert_eq!(
                cleared,
                PresentAction::Band {
                    top: bottom_bounds.0 as u32,
                    bottom: bottom_bounds.1 as u32,
                }
            );
            assert!(is_all_zero(&backing));
            assert_eq!(surface.render(&ink, &mut backing)?, PresentAction::Skip);
            Ok(())
        }

        #[test]
        fn dismissing_a_spanning_shape_updates_both_crops_and_allows_id_reuse() -> Result<()> {
            let mut ink = Ink::new(200, 100);
            let mut left = LayeredSurface::new((100, 100))?;
            let mut right = LayeredSurface::new((200, 200))?;
            let mut a = vec![0; 100 * 100 * 4];
            let mut b = vec![0; 200 * 200 * 4];
            let view = |x| {
                Some(View {
                    x,
                    y: 0.,
                    width: 100.,
                    height: 100.,
                    status: false,
                })
            };
            let shape =
                json!({"type":"fill","x":80,"y":40,"width":40,"height":20,"drawing_id":"d1"});
            ink.apply(&shape)?;
            left.render_view(&ink, view(0.), &mut a)?;
            right.render_view(&ink, view(100.), &mut b)?;
            let target = left.hit(&ink, (90, 50), view(0.)).unwrap();
            assert_eq!(right.hit(&ink, (20, 100), view(100.)), Some(target));
            assert!(ink.dismiss(target));
            left.render_view(&ink, view(0.), &mut a)?;
            right.render_view(&ink, view(100.), &mut b)?;
            assert!(is_all_zero(&a) && is_all_zero(&b));
            ink.apply(&shape)?;
            assert_eq!(left.hit(&ink, (90, 50), view(0.)), None);
            left.render_view(&ink, view(0.), &mut a)?;
            assert!(left.hit(&ink, (90, 50), view(0.)).is_some());
            Ok(())
        }

        #[test]
        fn resize_invalidates_pixmap_and_requires_full_present() -> Result<()> {
            let mut ink = Ink::new(64, 32);
            let mut surface = LayeredSurface::new((64, 32))?;
            let mut backing = vec![0u8; 64 * 32 * 4];
            ink.apply(&json!({
                "type": "computer.ink",
                "tool": "pen",
                "color": "cyan",
                "size": 4,
                "points": ["8,8", "48,20"]
            }))?;
            assert_eq!(surface.render(&ink, &mut backing)?, PresentAction::Full);
            assert!(surface.has_pixmap());

            // Same-size reset is a no-op.
            assert!(!surface.reset_for_dimensions((64, 32))?);
            assert!(surface.has_pixmap());

            // Dimension change resets cached Pixmap and forces a full present.
            assert!(surface.reset_for_dimensions((96, 48))?);
            assert!(!surface.has_pixmap());
            let mut resized = vec![0u8; 96 * 48 * 4];
            assert_eq!(surface.render(&ink, &mut resized)?, PresentAction::Full);
            assert!(surface.has_pixmap());
            assert!(!is_all_zero(&resized));
            Ok(())
        }
    }
}

#[cfg(any(windows, test))]
mod dismiss;

#[cfg(windows)]
mod windows_overlay {
    use std::{
        mem::{size_of, zeroed},
        ptr, slice,
        sync::mpsc as std_mpsc,
    };

    use anyhow::{Context, Result, anyhow};
    use tokio::{runtime::Handle, sync::mpsc};
    use windows_sys::Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SIZE,
            WPARAM,
        },
        Graphics::Gdi::{
            AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
            CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC,
            HBITMAP, HDC, HGDIOBJ, ReleaseDC, SelectObject,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
            HTTRANSPARENT, HWND_TOPMOST, IsWindow, KillTimer, MSG, PM_REMOVE, PeekMessageW,
            PostMessageW, PostQuitMessage, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE,
            SWP_HIDEWINDOW, SWP_NOACTIVATE, SWP_SHOWWINDOW, SetTimer, SetWindowPos, ShowWindow,
            TranslateMessage, ULW_ALPHA, UPDATELAYEREDWINDOWINFO, UpdateLayeredWindow,
            UpdateLayeredWindowIndirect, WM_APP, WM_CLOSE, WM_DESTROY, WM_DISPLAYCHANGE,
            WM_DPICHANGED, WM_NCHITTEST, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
            WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
        },
    };

    use super::{
        WinOverlayTarget, reconcile_windows_overlay_rect, validate_overlay_rect,
        win_surface::{LayeredSurface, PresentAction, validate_overlay_dimensions},
    };
    use crate::{
        ink::{Ink, View},
        protocol::Screen,
        renderer::Request,
    };

    const WM_FREEFALL_REQUEST: u32 = WM_APP + 1;
    const WM_FREEFALL_DISPLAY_CHANGE: u32 = WM_APP + 2;

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_DISPLAYCHANGE | WM_DPICHANGED => {
                unsafe {
                    let _ = PostMessageW(hwnd, WM_FREEFALL_DISPLAY_CHANGE, 0, 0);
                }
                0
            }
            WM_CLOSE => {
                unsafe {
                    DestroyWindow(hwnd);
                }
                0
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                0
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    /// Persistent GDI memory DC and top-down 32-bit DIB section kept selected across redraws.
    struct LayeredDib {
        mem_dc: HDC,
        dib: HBITMAP,
        prev_obj: HGDIOBJ,
        bits: *mut u8,
        byte_len: usize,
        dimensions: (u32, u32),
    }

    impl LayeredDib {
        fn new(dimensions: (u32, u32)) -> Result<Self> {
            let (width, height) = dimensions;
            validate_overlay_dimensions(width, height)?;
            let byte_len = width as usize * height as usize * 4;

            unsafe {
                let screen_dc = GetDC(ptr::null_mut());
                if screen_dc.is_null() {
                    return Err(anyhow!("GetDC failed"));
                }
                let mem_dc = CreateCompatibleDC(screen_dc);
                ReleaseDC(ptr::null_mut(), screen_dc);
                if mem_dc.is_null() {
                    return Err(anyhow!("CreateCompatibleDC failed"));
                }

                let bmi = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: width as i32,
                        // Negative height requests a top-down DIB matching pixmap row order.
                        biHeight: -(height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB,
                        ..zeroed()
                    },
                    bmiColors: [zeroed()],
                };
                let mut bits: *mut core::ffi::c_void = ptr::null_mut();
                let dib =
                    CreateDIBSection(mem_dc, &bmi, DIB_RGB_COLORS, &mut bits, ptr::null_mut(), 0);
                if dib.is_null() || bits.is_null() {
                    if !dib.is_null() {
                        DeleteObject(dib);
                    }
                    DeleteDC(mem_dc);
                    return Err(anyhow!("CreateDIBSection failed"));
                }

                let prev_obj = SelectObject(mem_dc, dib);
                if prev_obj.is_null() {
                    DeleteObject(dib);
                    DeleteDC(mem_dc);
                    return Err(anyhow!("SelectObject failed for overlay DIB"));
                }

                let bits = bits.cast::<u8>();
                ptr::write_bytes(bits, 0, byte_len);

                Ok(Self {
                    mem_dc,
                    dib,
                    prev_obj,
                    bits,
                    byte_len,
                    dimensions,
                })
            }
        }

        fn as_bytes_mut(&mut self) -> &mut [u8] {
            // SAFETY: `bits` points to `byte_len` writable bytes owned by `self.dib` for the
            // lifetime of `LayeredDib`, and `&mut self` guarantees exclusive access.
            unsafe { slice::from_raw_parts_mut(self.bits, self.byte_len) }
        }
    }

    impl Drop for LayeredDib {
        fn drop(&mut self) {
            unsafe {
                if !self.mem_dc.is_null() {
                    if !self.prev_obj.is_null() {
                        SelectObject(self.mem_dc, self.prev_obj);
                    }
                    DeleteDC(self.mem_dc);
                }
                if !self.dib.is_null() {
                    DeleteObject(self.dib);
                }
            }
        }
    }

    struct Output {
        hwnd: HWND,
        button: super::dismiss::CloseButton,
        device_name: Option<String>,
        offset: (i32, i32),
        dimensions: (u32, u32),
        view: Option<View>,
        visible: bool,
        display_available: bool,
        dirty: bool,
        surface: LayeredSurface,
        dib: Option<LayeredDib>,
    }

    impl Drop for Output {
        fn drop(&mut self) {
            // Release GDI surface resources before destroying the window.
            self.dib = None;
            unsafe {
                if !self.hwnd.is_null() && IsWindow(self.hwnd) != 0 {
                    DestroyWindow(self.hwnd);
                }
            }
        }
    }

    impl Output {
        fn open(ink: &Ink, target: WinOverlayTarget) -> Result<Self> {
            let (x, y, width, height) = target.rect;
            validate_overlay_dimensions(width, height)?;
            let class_name = wide_null("FreefallOverlayWindow");
            let title = wide_null("freefall-overlay");
            let hwnd = unsafe {
                let hinstance = GetModuleHandleW(ptr::null());
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinstance,
                    lpszClassName: class_name.as_ptr(),
                    ..zeroed()
                };
                if RegisterClassExW(&wc) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
                    return Err(anyhow!(
                        "RegisterClassExW failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                let ex_style = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE;
                let hwnd = CreateWindowExW(
                    ex_style,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    x,
                    y,
                    width as i32,
                    height as i32,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    hinstance,
                    ptr::null(),
                );
                if hwnd.is_null() {
                    return Err(anyhow!(
                        "CreateWindowExW failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
                ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                SetWindowPos(
                    hwnd,
                    HWND_TOPMOST,
                    x,
                    y,
                    width as i32,
                    height as i32,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                hwnd
            };
            let surface = LayeredSurface::new((width, height))?;
            let mut overlay = Self {
                hwnd,
                button: super::dismiss::CloseButton::new(hwnd),
                device_name: target.device_name,
                offset: (x, y),
                dimensions: (width, height),
                view: target.view,
                visible: true,
                display_available: true,
                dirty: true,
                surface,
                dib: None,
            };
            overlay.redraw(ink)?;
            Ok(overlay)
        }

        fn can_hover(&self) -> bool {
            self.visible && self.display_available && !self.dirty && !self.surface.presented_clear
        }

        fn handle_display_change(&mut self, ink: &Ink) {
            self.button.clear();
            let available: Vec<_> = match crate::backend::capture::Monitor::list_windows_sync() {
                Ok(list) => list
                    .into_iter()
                    .map(|m| (m.device_name, m.rect, m.is_primary))
                    .collect(),
                Err(e) => {
                    eprintln!("[OVERLAY] Display change probe failed: {e:#}");
                    Vec::new()
                }
            };
            let current_rect = (
                self.offset.0,
                self.offset.1,
                self.dimensions.0,
                self.dimensions.1,
            );
            let allow_primary_fallback = self.view.is_none();
            match reconcile_windows_overlay_rect(
                self.device_name.as_deref(),
                current_rect,
                allow_primary_fallback,
                &available,
            ) {
                Some((x, y, width, height)) => {
                    self.offset = (x, y);
                    self.dimensions = (width, height);
                    self.display_available = true;
                    self.dirty = true;
                    let flags = SWP_NOACTIVATE
                        | if self.visible {
                            SWP_SHOWWINDOW
                        } else {
                            SWP_HIDEWINDOW
                        };
                    unsafe {
                        SetWindowPos(
                            self.hwnd,
                            HWND_TOPMOST,
                            x,
                            y,
                            width as i32,
                            height as i32,
                            flags,
                        );
                    }
                    if self.visible
                        && let Err(e) = self.redraw(ink)
                    {
                        eprintln!("[OVERLAY] Redraw after display change failed: {e:#}");
                    }
                }
                None => {
                    self.display_available = false;
                    unsafe {
                        ShowWindow(self.hwnd, SW_HIDE);
                    }
                }
            }
        }

        fn ensure_dib(&mut self) -> Result<&mut LayeredDib> {
            let needs_recreate = self
                .dib
                .as_ref()
                .is_none_or(|d| d.dimensions != self.dimensions);
            if needs_recreate {
                self.dib = None;
                let created = LayeredDib::new(self.dimensions)?;
                self.surface.reset_for_dimensions(self.dimensions)?;
                self.dib = Some(created);
            }
            Ok(self.dib.as_mut().expect("overlay DIB initialized"))
        }

        fn redraw_ink(&mut self, ink: &Ink) -> Result<()> {
            self.dirty = true;
            if self.visible && self.display_available {
                self.redraw(ink)?;
            }
            Ok(())
        }

        fn set_visible(&mut self, visible: bool, ink: &Ink) -> Result<()> {
            if self.visible == visible {
                return Ok(());
            }
            self.button.clear();
            self.visible = visible;
            if !self.display_available {
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
                return Ok(());
            }
            if visible {
                if self.dirty {
                    self.redraw(ink)?;
                }
                unsafe {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
            } else {
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
            }
            Ok(())
        }

        fn present_layered(&self, mem_dc: HDC, dirty_rect: Option<RECT>) -> Result<()> {
            let (width, height) = self.dimensions;
            let pt_dst = POINT {
                x: self.offset.0,
                y: self.offset.1,
            };
            let size = SIZE {
                cx: width as i32,
                cy: height as i32,
            };
            let pt_src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };

            unsafe {
                if let Some(dirty) = dirty_rect {
                    let info = UPDATELAYEREDWINDOWINFO {
                        cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
                        hdcDst: ptr::null_mut(),
                        pptDst: &pt_dst,
                        psize: &size,
                        hdcSrc: mem_dc,
                        pptSrc: &pt_src,
                        crKey: 0,
                        pblend: &blend,
                        dwFlags: ULW_ALPHA,
                        prcDirty: &dirty,
                    };
                    if UpdateLayeredWindowIndirect(self.hwnd, &info) != 0 {
                        return Ok(());
                    }
                }
                if UpdateLayeredWindow(
                    self.hwnd,
                    ptr::null_mut(),
                    &pt_dst,
                    &size,
                    mem_dc,
                    &pt_src,
                    0,
                    &blend,
                    ULW_ALPHA,
                ) == 0
                {
                    return Err(anyhow!(
                        "UpdateLayeredWindow failed: {}",
                        std::io::Error::last_os_error()
                    ));
                }
            }
            Ok(())
        }

        fn redraw(&mut self, ink: &Ink) -> Result<()> {
            let rect = (
                self.offset.0,
                self.offset.1,
                self.dimensions.0,
                self.dimensions.1,
            );
            if !self.display_available || !validate_overlay_rect(rect) {
                return Ok(());
            }
            let dimensions = self.dimensions;
            let _ = self.ensure_dib()?;
            let (action, mem_dc) = {
                let dib = self.dib.as_mut().expect("overlay DIB initialized");
                let action = self
                    .surface
                    .render_view(ink, self.view, dib.as_bytes_mut())?;
                (action, dib.mem_dc)
            };
            match action {
                PresentAction::Skip => {}
                PresentAction::Full => self.present_layered(mem_dc, None)?,
                PresentAction::Band { top, bottom } => {
                    let rect = RECT {
                        left: 0,
                        top: top as i32,
                        right: dimensions.0 as i32,
                        bottom: bottom as i32,
                    };
                    self.present_layered(mem_dc, Some(rect))?;
                }
            }
            self.dirty = false;
            Ok(())
        }
    }

    // All windows belong to this thread. A click and an incoming command can
    // never mutate different copies of the same video-space drawing.
    pub struct WinOverlay {
        ink: Ink,
        outputs: Vec<Output>,
        polling: bool,
    }

    impl WinOverlay {
        pub(crate) fn open(screen: Screen, targets: Vec<WinOverlayTarget>) -> Result<Self> {
            let ink = Ink::new(screen.width, screen.height);
            let outputs = targets
                .into_iter()
                .map(|target| {
                    let rect = target.rect;
                    Output::open(&ink, target)
                        .with_context(|| format!("Windows overlay on {rect:?}"))
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(Self {
                ink,
                outputs,
                polling: false,
            })
        }

        fn update_timer(&mut self) {
            let active = self.ink.has_targets() && self.outputs.iter().any(Output::can_hover);
            if active == self.polling {
                return;
            }
            let hwnd = self.outputs[0].hwnd;
            unsafe {
                if active {
                    self.polling = SetTimer(hwnd, 1, 80, None) != 0;
                    if !self.polling {
                        eprintln!(
                            "[OVERLAY] Could not start hover timer: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                } else {
                    KillTimer(hwnd, 1);
                    self.polling = false;
                }
            }
        }

        fn clear_buttons(&mut self) {
            for output in &mut self.outputs {
                output.button.clear();
            }
        }

        fn update_outputs(
            &mut self,
            mut update: impl FnMut(&mut Output, &Ink) -> Result<()>,
        ) -> Result<()> {
            // Always update the remaining displays if one presentation fails.
            let mut result = Ok(());
            for output in &mut self.outputs {
                result = result.and(update(output, &self.ink));
            }
            result
        }

        fn handle_request(&mut self, request: Request) {
            match request {
                Request::Apply(cmd, reply) => {
                    self.clear_buttons();
                    let result = self.ink.apply(&cmd).and_then(|cleared| {
                        self.update_outputs(Output::redraw_ink)?;
                        Ok(crate::renderer::Applied { cleared, step: 0 })
                    });
                    let _ = reply.send(result);
                }
                Request::Status(text, tone, reply) => {
                    self.clear_buttons();
                    self.ink.set_status(text, tone.tone());
                    let _ = reply.send(self.update_outputs(Output::redraw_ink));
                }
                Request::Visible(visible, reply) => {
                    let _ = reply.send(self.update_outputs(|o, ink| o.set_visible(visible, ink)));
                }
                Request::Reset(reply) => {
                    self.clear_buttons();
                    self.ink.reset();
                    let _ = reply.send(self.update_outputs(|o, ink| {
                        o.redraw_ink(ink)?;
                        o.set_visible(true, ink)
                    }));
                }
                Request::Frame(reply) => {
                    let _ = reply.send(Err(anyhow!("Use Windows capture backend")));
                }
                Request::RawFrame(reply) => {
                    let _ = reply.send(Err(anyhow!("Use xcap for Windows capture")));
                }
            }
        }

        pub(crate) fn run(
            mut self,
            runtime: &Handle,
            mut requests: mpsc::Receiver<Request>,
        ) -> Result<()> {
            let (tx, rx) = std_mpsc::channel::<Request>();
            let hwnd = self.outputs[0].hwnd;
            let hwnd_addr = hwnd as usize;
            runtime.spawn(async move {
                while let Some(req) = requests.recv().await {
                    if tx.send(req).is_err() {
                        break;
                    }
                    unsafe {
                        let _ = PostMessageW(hwnd_addr as HWND, WM_FREEFALL_REQUEST, 0, 0);
                    }
                }
                unsafe {
                    let _ = PostMessageW(hwnd_addr as HWND, WM_CLOSE, 0, 0);
                }
            });

            unsafe {
                let mut msg: MSG = zeroed();
                loop {
                    let status = GetMessageW(&mut msg, ptr::null_mut(), 0, 0);
                    if status <= 0 {
                        break;
                    }
                    if self.polling
                        && msg.hwnd == hwnd
                        && msg.message == WM_TIMER
                        && msg.wParam == 1
                    {
                        for output in &mut self.outputs {
                            if output.can_hover() {
                                output.button.poll(
                                    &self.ink,
                                    &output.surface,
                                    output.view,
                                    output.offset,
                                    output.dimensions,
                                );
                            }
                        }
                        continue;
                    }
                    if let Some(output) = self.outputs.iter_mut().find(|o| o.button.handles(&msg)) {
                        if let Some(target) = output.button.click(&msg) {
                            self.clear_buttons();
                            if self.ink.dismiss(target)
                                && let Err(e) = self.update_outputs(Output::redraw_ink)
                            {
                                eprintln!("[OVERLAY] Could not redraw after dismissal: {e:#}");
                            }
                            self.update_timer();
                        }
                        continue;
                    }
                    if msg.message == WM_FREEFALL_DISPLAY_CHANGE {
                        let mut extra: MSG = zeroed();
                        while PeekMessageW(
                            &mut extra,
                            msg.hwnd,
                            WM_FREEFALL_DISPLAY_CHANGE,
                            WM_FREEFALL_DISPLAY_CHANGE,
                            PM_REMOVE,
                        ) != 0
                        {}
                        if let Some(output) = self.outputs.iter_mut().find(|o| o.hwnd == msg.hwnd) {
                            output.handle_display_change(&self.ink);
                        }
                        self.update_timer();
                        continue;
                    }
                    if msg.message == WM_FREEFALL_REQUEST {
                        while let Ok(request) = rx.try_recv() {
                            self.handle_request(request);
                        }
                        self.update_timer();
                        continue;
                    }
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod windows_overlay_tests {
    use super::*;

    #[test]
    fn overlay_rect_validation_rejects_empty_and_oversized_rects() {
        assert!(validate_overlay_rect((0, 0, 1920, 1080)));
        assert!(validate_overlay_rect((-1920, -1080, 3840, 2160)));
        assert!(!validate_overlay_rect((0, 0, 0, 1080)));
        assert!(!validate_overlay_rect((0, 0, 1920, 0)));
        assert!(!validate_overlay_rect((0, 0, 16_384, 16_384)));
        assert!(!validate_overlay_rect((0, 0, u32::MAX, 1)));
    }

    #[test]
    fn display_change_reconciliation_tracks_device_resize_move_disconnect_and_reconnect() {
        let monitors = vec![
            (r"\\.\DISPLAY1".to_owned(), (0, 0, 2560, 1440), true),
            (r"\\.\DISPLAY2".to_owned(), (-1920, 180, 1920, 1080), false),
        ];

        // Exact device match tracks moved + resized monitor.
        let moved = vec![
            (r"\\.\DISPLAY1".to_owned(), (0, 0, 2560, 1440), true),
            (r"\\.\DISPLAY2".to_owned(), (-2560, 0, 2560, 1440), false),
        ];
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                true,
                &moved,
            ),
            Some((-2560, 0, 2560, 1440))
        );

        // Single-monitor mode falls back to primary if the selected display disconnects.
        let primary_only = vec![(r"\\.\DISPLAY1".to_owned(), (0, 0, 2560, 1440), true)];
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                true,
                &primary_only,
            ),
            Some((0, 0, 2560, 1440))
        );

        // Multi-monitor mode hides the disconnected monitor instead of colliding with primary.
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                false,
                &primary_only,
            ),
            None
        );

        // Reconnect restores the multi-monitor overlay cleanly.
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY2"),
                (-1920, 180, 1920, 1080),
                false,
                &monitors,
            ),
            Some((-1920, 180, 1920, 1080))
        );

        // Transient invalid 0x0 monitor dimensions during sleep/RDP switch return None safely.
        let transient_zero = vec![(r"\\.\DISPLAY1".to_owned(), (0, 0, 0, 0), true)];
        assert_eq!(
            reconcile_windows_overlay_rect(
                Some(r"\\.\DISPLAY1"),
                (0, 0, 2560, 1440),
                true,
                &transient_zero,
            ),
            None
        );
    }
}
