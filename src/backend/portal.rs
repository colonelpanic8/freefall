//! Unified XDG Desktop Portal backend for GNOME and KDE Plasma Wayland sessions.
//!
//! Uses `org.freedesktop.portal.ScreenCast` + PipeWire for continuous capture,
//! combined with `org.freedesktop.portal.RemoteDesktop` + `libei` (`reis`)
//! (with D-Bus `Notify*` fallback) for input.
use std::{
    collections::{BTreeSet, HashMap},
    env, fs,
    io::{Cursor as IoCursor, Read, Seek, SeekFrom, Write},
    os::{
        fd::{AsRawFd, OwnedFd},
        unix::{fs::OpenOptionsExt, net::UnixStream},
    },
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{
        Axis as PortalAxis, ConnectToEISOptions, DeviceType, KeyState as PortalKeyState,
        RemoteDesktop, SelectDevicesOptions, StartOptions,
    },
    screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
        Stream as PortalStream,
    },
};
use image::RgbaImage;
use pipewire::{
    channel as pw_channel,
    context::ContextRc,
    keys::{MEDIA_CATEGORY, MEDIA_ROLE, MEDIA_TYPE},
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{self, Pod, serialize::PodSerializer},
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc, StreamState},
};
use reis::{
    ei,
    enumflags2::BitFlags,
    event::{Device as EiDevice, DeviceCapability, EiEvent, Region as ReisRegion},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
    time::timeout,
};
use xkbcommon::xkb;

use super::{
    PortalGrants,
    capture::{ActionBanner, Dimensions, prepare_frame_from_rgba, scale_screen},
    keys,
};
use crate::{
    cursor::Cursor,
    frame::{FrameEncoding, VideoFrame},
    options::PortalInputMode,
    protocol::Screen,
};

const REMOTE_DESKTOP_TOKEN_FILE: &str = "portal-remote-desktop.token";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PixelFormat {
    Rgba,
    Rgbx,
    Bgra,
    Bgrx,
    Rgb,
}

impl PixelFormat {
    fn from_spa(format: VideoFormat) -> Option<Self> {
        match format {
            VideoFormat::RGBA => Some(Self::Rgba),
            VideoFormat::RGBx => Some(Self::Rgbx),
            VideoFormat::BGRA => Some(Self::Bgra),
            VideoFormat::BGRx => Some(Self::Bgrx),
            VideoFormat::RGB => Some(Self::Rgb),
            _ => None,
        }
    }

    fn bytes_per_pixel(self) -> usize {
        match self {
            Self::Rgb => 3,
            Self::Rgba | Self::Rgbx | Self::Bgra | Self::Bgrx => 4,
        }
    }
}

/// Copy a raw PipeWire video buffer respecting chunk offset and row stride into
/// tightly packed `RgbaImage`.
pub(crate) fn copy_video_frame(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
) -> Result<RgbaImage> {
    ensure!(
        width > 0 && height > 0 && u64::from(width) * u64::from(height) <= 64 * 1024 * 1024,
        "Invalid PipeWire frame dimensions {width}x{height}"
    );
    let bpp = format.bytes_per_pixel();
    let row_bytes = (width as usize)
        .checked_mul(bpp)
        .context("Row size overflow")?;
    let effective_stride = if stride == 0 { row_bytes } else { stride };
    ensure!(
        effective_stride >= row_bytes,
        "PipeWire stride {effective_stride} smaller than row {row_bytes}"
    );
    let required = effective_stride
        .checked_mul(height as usize - 1)
        .and_then(|v| v.checked_add(row_bytes))
        .context("Buffer size overflow")?;
    ensure!(
        src.len() >= required,
        "Truncated PipeWire buffer: got {} bytes, need {required}",
        src.len()
    );

    let mut out = vec![0u8; (width as usize) * (height as usize) * 4];
    for y in 0..height as usize {
        let src_row = &src[y * effective_stride..y * effective_stride + row_bytes];
        let dst_row = &mut out[y * (width as usize) * 4..(y + 1) * (width as usize) * 4];
        match format {
            PixelFormat::Rgba => dst_row.copy_from_slice(src_row),
            PixelFormat::Rgbx => {
                dst_row.copy_from_slice(src_row);
                for px in dst_row.as_chunks_mut::<4>().0 {
                    px[3] = 255;
                }
            }
            PixelFormat::Bgra => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = s[3];
                }
            }
            PixelFormat::Bgrx => {
                for (s, d) in src_row
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    d[0] = s[2];
                    d[1] = s[1];
                    d[2] = s[0];
                    d[3] = 255;
                }
            }
            PixelFormat::Rgb => {
                for (s, d) in src_row
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .zip(dst_row.as_chunks_mut::<4>().0)
                {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
            }
        }
    }
    RgbaImage::from_raw(width, height, out).context("Failed to assemble RGBA frame")
}

fn state_dir() -> Option<PathBuf> {
    env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .map(|d| d.join("freefall"))
}

pub(crate) fn load_restore_token_from(dir: &std::path::Path, file_name: &str) -> Option<String> {
    let text = fs::read_to_string(dir.join(file_name)).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

pub(crate) fn save_restore_token_to(
    dir: &std::path::Path,
    file_name: &str,
    token: &str,
) -> Result<()> {
    let trimmed = token.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(dir)?;
    let path = dir.join(file_name);
    let tmp = dir.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let mut file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(trimmed.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, &path)?;
    Ok(())
}

fn load_restore_token(file_name: &str) -> Option<String> {
    load_restore_token_from(&state_dir()?, file_name)
}

fn save_restore_token(file_name: &str, token: Option<&str>) {
    let Some(token) = token else { return };
    let Some(dir) = state_dir() else { return };
    if let Err(e) = save_restore_token_to(&dir, file_name, token) {
        eprintln!("[PORTAL] Could not save restore token: {e:#}");
    }
}

struct SessionCloser {
    session: Mutex<Option<Arc<Session<RemoteDesktop>>>>,
    runtime: Handle,
}

impl SessionCloser {
    async fn close(&self) {
        let session = self.session.lock().unwrap().take();
        if let Some(session) = session {
            let _ = session.close().await;
        }
    }
}

impl Drop for SessionCloser {
    fn drop(&mut self) {
        let Some(session) = self.session.lock().unwrap().take() else {
            return;
        };
        let handle = self.runtime.clone();
        handle.spawn(async move {
            let _ = session.close().await;
        });
    }
}

#[derive(Default)]
struct FrameSlot {
    latest: Option<Arc<RgbaImage>>,
    error: Option<String>,
    closed: bool,
}

struct CachedPortalFrame {
    source: Arc<RgbaImage>,
    target_dims: (u32, u32),
    banner: Option<ActionBanner>,
    encoding: FrameEncoding,
    frame: VideoFrame,
}

impl CachedPortalFrame {
    fn matches(
        &self,
        source: &Arc<RgbaImage>,
        screen: Screen,
        banner: Option<&ActionBanner>,
        encoding: FrameEncoding,
    ) -> bool {
        Arc::ptr_eq(&self.source, source)
            && self.target_dims == (screen.width, screen.height)
            && self.encoding == encoding
            && match (&self.banner, banner) {
                (None, None) => true,
                (Some(a), Some(b)) => a.same_instance(b),
                _ => false,
            }
    }
}

struct PipeWireHandle {
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    cache: Arc<Mutex<Option<CachedPortalFrame>>>,
    quit: Mutex<Option<pw_channel::Sender<()>>>,
    _session: Arc<SessionCloser>,
}

impl Drop for PipeWireHandle {
    fn drop(&mut self) {
        if let Some(quit) = self.quit.lock().unwrap().take() {
            let _ = quit.send(());
        }
    }
}

#[derive(Clone)]
pub struct PortalCapture {
    inner: Arc<PipeWireHandle>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
}

impl PortalCapture {
    fn start(pw_fd: OwnedFd, stream: &PortalStream, session: Arc<SessionCloser>) -> Result<Self> {
        let node_id = stream.pipe_wire_node_id();
        let logical_rect = StreamGeometry::from(stream).logical_rect();
        let slot = Arc::new((Mutex::new(FrameSlot::default()), Condvar::new()));
        let (quit_tx, quit_rx) = pw_channel::channel::<()>();
        let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();
        let slot_thread = slot.clone();

        thread::Builder::new()
            .name("pipewire-capture".into())
            .spawn(move || {
                let result =
                    run_pipewire_loop(pw_fd, node_id, slot_thread.clone(), quit_rx, init_tx);
                let (lock, cv) = &*slot_thread;
                let mut state = lock.lock().unwrap();
                state.closed = true;
                if let Err(e) = result
                    && state.error.is_none()
                {
                    state.error = Some(format!("{e:#}"));
                }
                cv.notify_all();
            })
            .context("Failed to spawn PipeWire capture thread")?;

        init_rx
            .recv_timeout(Duration::from_secs(5))
            .context("Timed out initializing PipeWire capture")??;

        Ok(Self {
            inner: Arc::new(PipeWireHandle {
                slot,
                cache: Arc::new(Mutex::new(None)),
                quit: Mutex::new(Some(quit_tx)),
                _session: session,
            }),
            logical_rect,
        })
    }

    pub async fn wait_first_frame(&self, max_wait: Duration) -> Result<(u32, u32)> {
        let slot = self.inner.slot.clone();
        tokio::task::spawn_blocking(move || {
            let (lock, cv) = &*slot;
            let mut guard = lock.lock().unwrap();
            let deadline = Instant::now() + max_wait;
            while guard.latest.is_none() && !guard.closed {
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                let (next, res) = cv.wait_timeout(guard, rem).unwrap();
                guard = next;
                if res.timed_out() {
                    break;
                }
            }
            if let Some(frame) = &guard.latest {
                Ok(frame.dimensions())
            } else if let Some(err) = &guard.error {
                bail!("PipeWire capture failed: {err}")
            } else {
                bail!("Timed out waiting for first PipeWire frame")
            }
        })
        .await?
    }

    pub async fn frame(
        &self,
        screen: Screen,
        dimensions: Dimensions,
        banner: Option<ActionBanner>,
        encoding: FrameEncoding,
    ) -> Result<VideoFrame> {
        let slot = self.inner.slot.clone();
        let cache = self.inner.cache.clone();
        tokio::task::spawn_blocking(move || {
            let image = {
                let (lock, cv) = &*slot;
                let mut guard = lock.lock().unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                while guard.latest.is_none() && !guard.closed {
                    let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                        break;
                    };
                    let (next, res) = cv.wait_timeout(guard, rem).unwrap();
                    guard = next;
                    if res.timed_out() {
                        break;
                    }
                }
                if let Some(err) = &guard.error {
                    bail!("PipeWire capture error: {err}");
                }
                if guard.closed && guard.latest.is_none() {
                    bail!("PipeWire capture stream closed");
                }
                guard
                    .latest
                    .as_ref()
                    .context("No PipeWire frame received yet")?
                    .clone()
            };
            if let Some(cached) = cache.lock().unwrap().as_ref()
                && cached.matches(&image, screen, banner.as_ref(), encoding)
            {
                *dimensions.write().unwrap() = image.dimensions();
                return Ok(cached.frame.clone());
            }
            let frame = prepare_frame_from_rgba(
                &image,
                screen,
                Some(dimensions),
                banner.as_ref(),
                encoding,
            )?;
            *cache.lock().unwrap() = Some(CachedPortalFrame {
                source: image,
                target_dims: (screen.width, screen.height),
                banner,
                encoding,
                frame: frame.clone(),
            });
            Ok(frame)
        })
        .await?
    }
}

struct PwUserData {
    format: VideoInfoRaw,
    has_format: bool,
}

fn run_pipewire_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    slot: Arc<(Mutex<FrameSlot>, Condvar)>,
    quit_rx: pw_channel::Receiver<()>,
    init_tx: std::sync::mpsc::Sender<Result<()>>,
) -> Result<()> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None).map_err(|e| anyhow!("PipeWire main loop failed: {e}"))?;
    let context =
        ContextRc::new(&main_loop, None).map_err(|e| anyhow!("PipeWire context failed: {e}"))?;
    let core = context
        .connect_fd_rc(pw_fd, None)
        .map_err(|e| anyhow!("PipeWire connect_fd failed: {e}"))?;

    let stream = StreamRc::new(
        core,
        "freefall-capture",
        properties::properties! {
            *MEDIA_TYPE => "Video",
            *MEDIA_CATEGORY => "Capture",
            *MEDIA_ROLE => "Screen",
        },
    )
    .map_err(|e| anyhow!("PipeWire stream creation failed: {e}"))?;

    let slot_state = slot.clone();
    let slot_proc = slot.clone();
    let loop_err = main_loop.clone();

    let _listener = stream
        .add_local_listener_with_user_data(PwUserData {
            format: Default::default(),
            has_format: false,
        })
        .state_changed(move |_, _, _, new_state| {
            if let StreamState::Error(msg) = new_state {
                let (lock, cv) = &*slot_state;
                let mut guard = lock.lock().unwrap();
                guard.error = Some(msg.to_owned());
                guard.closed = true;
                cv.notify_all();
                loop_err.quit();
            }
        })
        .param_changed(|_, user_data, id, param| {
            let Some(param) = param else { return };
            if id != ParamType::Format.as_raw() {
                return;
            }
            let Ok((media_type, media_subtype)) = format_utils::parse_format(param) else {
                return;
            };
            if media_type != MediaType::Video || media_subtype != MediaSubtype::Raw {
                return;
            }
            if user_data.format.parse(param).is_ok() {
                user_data.has_format = true;
            }
        })
        .process(move |stream, user_data| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            if !user_data.has_format {
                return;
            }
            let Some(pixel_format) = PixelFormat::from_spa(user_data.format.format()) else {
                return;
            };
            let size = user_data.format.size();
            let datas = buffer.datas_mut();
            if datas.is_empty() {
                return;
            }
            let chunk = datas[0].chunk();
            let offset = chunk.offset() as usize;
            let chunk_size = chunk.size() as usize;
            let stride = chunk.stride().max(0) as usize;
            let Some(raw) = datas[0].data() else {
                return;
            };
            if chunk_size == 0 || offset.saturating_add(chunk_size) > raw.len() {
                return;
            }
            let slice = &raw[offset..offset + chunk_size];
            if let Ok(image) =
                copy_video_frame(slice, size.width, size.height, stride, pixel_format)
            {
                let (lock, cv) = &*slot_proc;
                let mut guard = lock.lock().unwrap();
                guard.latest = Some(Arc::new(image));
                cv.notify_all();
            }
        })
        .register()
        .map_err(|e| anyhow!("PipeWire listener register failed: {e}"))?;

    let obj = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
            VideoFormat::RGB,
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 16384,
                height: 16384
            }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 120, denom: 1 }
        ),
    );
    let pod_bytes = PodSerializer::serialize(IoCursor::new(Vec::new()), &pod::Value::Object(obj))
        .map_err(|e| anyhow!("PipeWire pod serialization failed: {e:?}"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&pod_bytes).context("Invalid PipeWire format pod")?];

    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .map_err(|e| anyhow!("PipeWire stream connect failed: {e}"))?;

    let loop_quit = main_loop.clone();
    let _quit_attach = quit_rx.attach(main_loop.loop_(), move |_| {
        loop_quit.quit();
    });

    let _ = init_tx.send(Ok(()));
    main_loop.run();
    Ok(())
}

// ============================================================================
// Portal Input: EIS (libei / reis) with RemoteDesktop D-Bus fallback
// ============================================================================

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EiRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub mapping_id: Option<String>,
}

impl From<&ReisRegion> for EiRegion {
    fn from(r: &ReisRegion) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            mapping_id: r.mapping_id.clone(),
        }
    }
}

/// Stream placement as the portal reported it. KDE omits the position for workspace and
/// rectangular-region shares, so a missing one does not imply the origin.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StreamGeometry {
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
}

impl From<&PortalStream> for StreamGeometry {
    fn from(stream: &PortalStream) -> Self {
        Self {
            position: stream.position(),
            size: stream
                .size()
                .filter(|&(w, h)| w > 0 && h > 0)
                .map(|(w, h)| (w as u32, h as u32)),
        }
    }
}

impl StreamGeometry {
    fn logical_rect(self) -> Option<(i32, i32, u32, u32)> {
        let (x, y) = self.position.unwrap_or_default();
        self.size.map(|(w, h)| (x, y, w, h))
    }
}

/// A rectangle in the EIS server's logical coordinate space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct EiRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl From<&EiRegion> for EiRect {
    fn from(r: &EiRegion) -> Self {
        Self {
            x: f64::from(r.x),
            y: f64::from(r.y),
            width: f64::from(r.width),
            height: f64::from(r.height),
        }
    }
}

impl From<(i32, i32, u32, u32)> for EiRect {
    fn from((x, y, width, height): (i32, i32, u32, u32)) -> Self {
        Self {
            x: f64::from(x),
            y: f64::from(y),
            width: f64::from(width),
            height: f64::from(height),
        }
    }
}

impl EiRect {
    fn union(self, other: Self) -> Self {
        let (x, y) = (self.x.min(other.x), self.y.min(other.y));
        Self {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }

    fn overlaps(self, other: Self) -> bool {
        self.x < other.x + other.width
            && other.x < self.x + self.width
            && self.y < other.y + other.height
            && other.y < self.y + self.height
    }

    fn contains(self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }

    /// The nearest addressable point. The right and bottom edges are exclusive.
    fn clamp(self, (x, y): (f64, f64)) -> (f64, f64) {
        (
            x.clamp(self.x, self.x + (self.width - 1.0).max(0.0)),
            y.clamp(self.y, self.y + (self.height - 1.0).max(0.0)),
        )
    }

    fn map_cursor(self, cursor: Cursor, screen: Screen) -> (f64, f64) {
        let fx = (f64::from(cursor.x) + 0.5) / f64::from(screen.width.max(1));
        let fy = (f64::from(cursor.y) + 0.5) / f64::from(screen.height.max(1));
        self.clamp((self.x + fx * self.width, self.y + fy * self.height))
    }
}

/// What the video stream shows, in terms of EIS regions.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum EiTarget {
    /// One region, looked up on every move so a replaced device's geometry is honored.
    Region,
    /// Part of the desktop that may span several regions.
    Desktop(EiRect),
}

fn paired_ei_region<'a>(regions: &'a [EiRegion], mapping_id: Option<&str>) -> Option<&'a EiRegion> {
    mapping_id
        .and_then(|id| regions.iter().find(|r| r.mapping_id.as_deref() == Some(id)))
        .or(match regions {
            [only] => Some(only),
            _ => None,
        })
}

/// Fails rather than guesses when the stream cannot be placed among several regions.
pub(crate) fn locate_stream(
    regions: &[EiRegion],
    mapping_id: Option<&str>,
    stream: StreamGeometry,
) -> Result<EiTarget> {
    // Fractional scaling can round the portal's size and the regions differently.
    const ROUNDING: f64 = 2.0;

    if paired_ei_region(regions, mapping_id).is_some() {
        return Ok(EiTarget::Region);
    }
    let rect = stream.logical_rect().map(EiRect::from);
    let Some(desktop) = regions.iter().map(EiRect::from).reduce(EiRect::union) else {
        return rect
            .map(EiTarget::Desktop)
            .context("EIS pointer device reported no coordinate region");
    };
    if let Some(rect) = rect {
        if (rect.width - desktop.width).abs() <= ROUNDING
            && (rect.height - desktop.height).abs() <= ROUNDING
        {
            return Ok(EiTarget::Desktop(desktop));
        }
        if stream.position.is_some() && regions.iter().any(|r| rect.overlaps(r.into())) {
            return Ok(EiTarget::Desktop(rect));
        }
    }
    bail!(
        "cannot place the shared stream ({stream:?}) among {} EIS regions",
        regions.len()
    )
}

/// Maps a video-frame cursor to a point the EIS server will accept. Servers silently drop
/// motion outside every region, so a point in a layout gap moves to the nearest one.
pub(crate) fn map_cursor_to_regions(
    cursor: Cursor,
    screen: Screen,
    regions: &[EiRegion],
    mapping_id: Option<&str>,
    target: EiTarget,
) -> Result<(f32, f32)> {
    let (x, y) = match target {
        EiTarget::Region => {
            let region = paired_ei_region(regions, mapping_id)
                .context("EIS region for the shared stream is gone")?;
            EiRect::from(region).map_cursor(cursor, screen)
        }
        EiTarget::Desktop(rect) => {
            let point = rect.map_cursor(cursor, screen);
            let distance = |r: &EiRect| {
                let (x, y) = r.clamp(point);
                (x - point.0).powi(2) + (y - point.1).powi(2)
            };
            let rects = regions.iter().map(EiRect::from);
            rects
                .clone()
                .find(|r| r.contains(point))
                .or_else(|| rects.min_by(|a, b| distance(a).total_cmp(&distance(b))))
                .map_or(point, |r| r.clamp(point))
        }
    };
    Ok((x as f32, y as f32))
}

pub(crate) fn map_cursor_to_logical(
    cursor: Cursor,
    screen: Screen,
    logical_size: (u32, u32),
) -> (f64, f64) {
    let sw = f64::from(screen.width.max(1));
    let sh = f64::from(screen.height.max(1));
    let lw = f64::from(logical_size.0.max(1));
    let lh = f64::from(logical_size.1.max(1));
    (
        (((f64::from(cursor.x) + 0.5) / sw) * lw).clamp(0.0, (lw - 1.0).max(0.0)),
        (((f64::from(cursor.y) + 0.5) / sh) * lh).clamp(0.0, (lh - 1.0).max(0.0)),
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyStroke {
    pub evdev_code: u32,
    pub shift: bool,
    pub altgr: bool,
}

pub(crate) struct KeymapLookup {
    shift_evdev: u32,
    altgr_evdev: Option<u32>,
    chars: HashMap<u32, KeyStroke>,
}

impl KeymapLookup {
    pub(crate) fn from_xkb_string(source: &str) -> Result<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            source.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("Failed to compile EIS XKB keymap")?;
        Ok(Self::from_keymap(&keymap))
    }

    fn from_keymap(keymap: &xkb::Keymap) -> Self {
        let min = keymap.min_keycode().raw();
        let max = keymap.max_keycode().raw();
        let mut shift_evdev = 42u32;
        let mut altgr_evdev = None;
        let mut chars = HashMap::new();

        for raw in min..=max {
            let Some(evdev) = raw.checked_sub(8) else {
                continue;
            };
            let kc = xkb::Keycode::new(raw);
            let syms0 = keymap.key_get_syms_by_level(kc, 0, 0);
            if syms0.contains(&xkb::Keysym::Shift_L) {
                shift_evdev = evdev;
            }
            if syms0.contains(&xkb::Keysym::ISO_Level3_Shift) {
                altgr_evdev = Some(evdev);
            }
        }

        // Prefer lower levels first (unshifted -> Shift -> AltGr -> Shift+AltGr)
        for level in 0..4u32 {
            let shift = (level & 1) != 0;
            let altgr = (level & 2) != 0;
            if altgr && altgr_evdev.is_none() {
                continue;
            }
            for raw in min..=max {
                let Some(evdev) = raw.checked_sub(8) else {
                    continue;
                };
                let kc = xkb::Keycode::new(raw);
                for sym in keymap.key_get_syms_by_level(kc, 0, level) {
                    chars.entry(sym.raw()).or_insert(KeyStroke {
                        evdev_code: evdev,
                        shift,
                        altgr,
                    });
                }
            }
        }

        Self {
            shift_evdev,
            altgr_evdev,
            chars,
        }
    }

    /// Letters follow the active layout, so `ctrl+a` stays Ctrl+A on AZERTY or Dvorak. Layouts
    /// without Latin letters keep the US position, which is what applications match there.
    pub(crate) fn chord_code(&self, letter: Option<char>, us_code: u32) -> u32 {
        letter
            .filter(char::is_ascii_alphabetic)
            .and_then(|c| self.lookup_char(c.to_ascii_lowercase()))
            .filter(|stroke| !stroke.altgr)
            .map_or(us_code, |stroke| stroke.evdev_code)
    }

    pub(crate) fn lookup_char(&self, ch: char) -> Option<KeyStroke> {
        let sym = xkb::Keysym::from_char(ch);
        if sym == xkb::Keysym::NoSymbol {
            return None;
        }
        self.chars.get(&sym.raw()).copied()
    }
}

/// `ei_text.utf8` takes at most 254 bytes per request.
const MAX_EI_TEXT: usize = 254;
/// Wayland apps insert text at once but queue key presses, so text sent right after a
/// shortcut or Enter can overtake it.
const KEY_SETTLE: Duration = Duration::from_millis(50);

#[derive(Debug, PartialEq, Eq)]
enum TypeStep {
    Key {
        code: u32,
        shift: Option<u32>,
        altgr: Option<u32>,
    },
    Text(String),
}

/// Plans how to type `text` before anything is sent, so an unsupported character
/// cannot leave half of it behind. Text the layout covers is typed as key presses.
/// Otherwise the whole text goes through `ei_text`, because apps can receive a mix of
/// keys and text out of order. Enter and Tab are always keys.
fn type_steps(text: &str, keymap: Option<&KeymapLookup>, ei_text: bool) -> Result<Vec<TypeStep>> {
    let us_key = |ch: char| keys::key(ch.encode_utf8(&mut [0; 4]));
    let on_layout = |ch| match keymap {
        Some(keymap) => keymap.lookup_char(ch).is_some(),
        None => us_key(ch).is_some(),
    };
    let as_text = ei_text && text.chars().any(|ch| !ch.is_control() && !on_layout(ch));
    let mut steps = Vec::new();
    for ch in text.chars() {
        if as_text && !ch.is_control() {
            match steps.last_mut() {
                Some(TypeStep::Text(run)) if run.len() + ch.len_utf8() <= MAX_EI_TEXT => {
                    run.push(ch);
                }
                _ => steps.push(TypeStep::Text(ch.into())),
            }
        } else if let Some(keymap) = keymap
            && let Some(stroke) = keymap.lookup_char(ch)
        {
            steps.push(TypeStep::Key {
                code: stroke.evdev_code,
                shift: stroke.shift.then_some(keymap.shift_evdev),
                altgr: stroke.altgr.then_some(keymap.altgr_evdev).flatten(),
            });
        } else {
            let (code, shifted) =
                us_key(ch).with_context(|| format!("Character not in EIS keymap: {ch:?}"))?;
            steps.push(TypeStep::Key {
                code,
                shift: shifted.then_some(42),
                altgr: None,
            });
        }
    }
    Ok(steps)
}

fn read_keymap_fd(fd: &OwnedFd, size: u32) -> Result<String> {
    let dup = fd.try_clone()?;
    let mut file = fs::File::from(dup);
    let _ = file.seek(SeekFrom::Start(0));
    let mut buf = vec![0u8; size as usize];
    file.read_exact(&mut buf)?;
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).context("EIS keymap is not valid UTF-8")
}

enum EisCommand {
    MoveAbsolute {
        cursor: Cursor,
        screen: Screen,
        reply: oneshot::Sender<Result<()>>,
    },
    Button {
        code: u32,
        down: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    Scroll {
        dx: i32,
        dy: i32,
        reply: oneshot::Sender<Result<()>>,
    },
    KeyCode {
        code: u32,
        down: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    PressChord {
        code: u32,
        mods: Vec<u32>,
        letter: Option<char>,
        reply: oneshot::Sender<Result<()>>,
    },
    TypeText {
        text: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<()>>,
    },
}

struct EisDeviceSlot {
    device: EiDevice,
    resumed: bool,
}

impl EisDeviceSlot {
    fn regions(&self) -> Vec<EiRegion> {
        self.device.regions().iter().map(EiRegion::from).collect()
    }

    // One EIS device may back several slots, so emulation state is tracked per device.
    fn ensure_emulating(
        &self,
        emulating: &mut Vec<EiDevice>,
        conn: &reis::event::Connection,
        sequence: &mut u32,
    ) -> Result<()> {
        ensure!(self.resumed, "EIS device is paused by compositor");
        if !emulating.contains(&self.device) {
            emulating.push(self.device.clone());
            *sequence = sequence.wrapping_add(1);
            self.device
                .device()
                .start_emulating(conn.serial(), *sequence);
        }
        Ok(())
    }
}

struct EisActor {
    connection: reis::event::Connection,
    epoch: Instant,
    sequence: u32,
    grants: PortalGrants,
    mapping_id: Option<String>,
    target: EiTarget,
    pointer_abs: Option<EisDeviceSlot>,
    button: Option<EisDeviceSlot>,
    scroll: Option<EisDeviceSlot>,
    keyboard: Option<EisDeviceSlot>,
    /// Optional: servers older than libei 1.6 have no text device.
    text: Option<EisDeviceSlot>,
    last_key: Option<Instant>,
    emulating: Vec<EiDevice>,
    keymap: Option<KeymapLookup>,
    held_buttons: BTreeSet<u32>,
    held_keys: BTreeSet<u32>,
}

fn eis_capabilities_for(grants: PortalGrants) -> BitFlags<DeviceCapability> {
    let mut caps = BitFlags::empty();
    if grants.pointer {
        caps |=
            DeviceCapability::PointerAbsolute | DeviceCapability::Button | DeviceCapability::Scroll;
    }
    if grants.keyboard {
        // Binding skips capabilities the server does not advertise.
        caps |= DeviceCapability::Keyboard | DeviceCapability::Text;
    }
    caps
}

fn missing_eis_devices(
    grants: PortalGrants,
    pointer_ready: bool,
    keyboard_ready: bool,
) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if grants.pointer && !pointer_ready {
        missing.push("pointer");
    }
    if grants.keyboard && !keyboard_ready {
        missing.push("keyboard");
    }
    missing
}

impl EisActor {
    fn timestamp_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn pointer_ready(&self) -> bool {
        self.pointer_abs.as_ref().is_some_and(|d| d.resumed)
            && self.button.as_ref().is_some_and(|d| d.resumed)
    }

    fn keyboard_ready(&self) -> bool {
        self.keyboard.as_ref().is_some_and(|d| d.resumed)
    }

    fn is_ready(&self) -> bool {
        (!self.grants.pointer || self.pointer_ready())
            && (!self.grants.keyboard || self.keyboard_ready())
    }

    fn handle_event(&mut self, event: EiEvent) -> Result<bool> {
        match event {
            EiEvent::Disconnected(disconnected) => {
                eprintln!(
                    "[INPUT] EIS server disconnected ({:?}: {})",
                    disconnected.reason,
                    disconnected
                        .explanation
                        .as_deref()
                        .unwrap_or("no explanation")
                );
                return Ok(false);
            }
            EiEvent::SeatAdded(added) => {
                let caps = eis_capabilities_for(self.grants);
                if !caps.is_empty() {
                    added.seat.bind_capabilities(caps);
                    let _ = self.connection.flush();
                }
            }
            EiEvent::DeviceAdded(added) => {
                let dev = added.device;
                if self.grants.pointer {
                    if dev.interface::<ei::PointerAbsolute>().is_some() {
                        self.pointer_abs = Some(EisDeviceSlot {
                            device: dev.clone(),
                            resumed: false,
                        });
                    }
                    if dev.interface::<ei::Button>().is_some() {
                        self.button = Some(EisDeviceSlot {
                            device: dev.clone(),
                            resumed: false,
                        });
                    }
                    if dev.interface::<ei::Scroll>().is_some() {
                        self.scroll = Some(EisDeviceSlot {
                            device: dev.clone(),
                            resumed: false,
                        });
                    }
                }
                if self.grants.keyboard && dev.interface::<ei::Text>().is_some() {
                    self.text = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                    });
                }
                if self.grants.keyboard && dev.interface::<ei::Keyboard>().is_some() {
                    if let Some(km) = dev.keymap()
                        && let Ok(src) = read_keymap_fd(&km.fd, km.size)
                        && let Ok(lookup) = KeymapLookup::from_xkb_string(&src)
                    {
                        self.keymap = Some(lookup);
                    }
                    self.keyboard = Some(EisDeviceSlot {
                        device: dev,
                        resumed: false,
                    });
                }
            }
            EiEvent::DeviceResumed(resumed) => {
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                    &mut self.text,
                ]
                .into_iter()
                .flatten()
                {
                    if slot.device == resumed.device {
                        slot.resumed = true;
                    }
                }
            }
            EiEvent::DevicePaused(paused) => {
                self.emulating.retain(|d| d != &paused.device);
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                    &mut self.text,
                ]
                .into_iter()
                .flatten()
                {
                    if slot.device == paused.device {
                        slot.resumed = false;
                    }
                }
            }
            EiEvent::DeviceRemoved(removed) => {
                self.emulating.retain(|d| d != &removed.device);
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                    &mut self.text,
                ] {
                    if slot.as_ref().is_some_and(|s| s.device == removed.device) {
                        *slot = None;
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    }

    fn send_key(&mut self, code: u32, down: bool) -> Result<()> {
        let ts = self.timestamp_us();
        let slot = self
            .keyboard
            .as_mut()
            .context("EIS keyboard device unavailable")?;
        slot.ensure_emulating(&mut self.emulating, &self.connection, &mut self.sequence)?;
        let kb = slot
            .device
            .interface::<ei::Keyboard>()
            .context("EIS keyboard interface missing")?;
        let state = if down {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        kb.key(code, state);
        self.last_key = Some(Instant::now());
        slot.device.device().frame(self.connection.serial(), ts);
        self.connection
            .flush()
            .map_err(|e| anyhow!("EIS flush failed: {e}"))?;
        if down {
            self.held_keys.insert(code);
        } else {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    fn send_text(&mut self, text: &str) -> Result<()> {
        // The actor has a thread of its own, so a short sleep holds up nothing else.
        if let Some(wait) = self
            .last_key
            .and_then(|sent| KEY_SETTLE.checked_sub(sent.elapsed()))
        {
            thread::sleep(wait);
        }
        let ts = self.timestamp_us();
        let slot = self.text.as_ref().context("EIS text device unavailable")?;
        slot.ensure_emulating(&mut self.emulating, &self.connection, &mut self.sequence)?;
        slot.device
            .interface::<ei::Text>()
            .context("EIS text interface missing")?
            .utf8(text);
        slot.device.device().frame(self.connection.serial(), ts);
        self.connection
            .flush()
            .map_err(|e| anyhow!("EIS flush failed: {e}"))
    }

    fn handle_command(&mut self, cmd: EisCommand) {
        match cmd {
            EisCommand::MoveAbsolute {
                cursor,
                screen,
                reply,
            } => {
                let res = (|| -> Result<()> {
                    let ts = self.timestamp_us();
                    let slot = self
                        .pointer_abs
                        .as_mut()
                        .context("EIS absolute pointer device unavailable")?;
                    slot.ensure_emulating(
                        &mut self.emulating,
                        &self.connection,
                        &mut self.sequence,
                    )?;
                    let (x, y) = map_cursor_to_regions(
                        cursor,
                        screen,
                        &slot.regions(),
                        self.mapping_id.as_deref(),
                        self.target,
                    )?;
                    let ptr = slot
                        .device
                        .interface::<ei::PointerAbsolute>()
                        .context("EIS pointer_absolute interface missing")?;
                    ptr.motion_absolute(x, y);
                    slot.device.device().frame(self.connection.serial(), ts);
                    self.connection
                        .flush()
                        .map_err(|e| anyhow!("EIS flush failed: {e}"))?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::Button { code, down, reply } => {
                let res = (|| -> Result<()> {
                    let ts = self.timestamp_us();
                    let slot = self
                        .button
                        .as_mut()
                        .context("EIS button device unavailable")?;
                    slot.ensure_emulating(
                        &mut self.emulating,
                        &self.connection,
                        &mut self.sequence,
                    )?;
                    let btn = slot
                        .device
                        .interface::<ei::Button>()
                        .context("EIS button interface missing")?;
                    let state = if down {
                        ei::button::ButtonState::Press
                    } else {
                        ei::button::ButtonState::Released
                    };
                    btn.button(code, state);
                    slot.device.device().frame(self.connection.serial(), ts);
                    self.connection
                        .flush()
                        .map_err(|e| anyhow!("EIS flush failed: {e}"))?;
                    if down {
                        self.held_buttons.insert(code);
                    } else {
                        self.held_buttons.remove(&code);
                    }
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::Scroll { dx, dy, reply } => {
                let res = (|| -> Result<()> {
                    if dx == 0 && dy == 0 {
                        return Ok(());
                    }
                    let ts = self.timestamp_us();
                    let slot = self
                        .scroll
                        .as_mut()
                        .context("EIS scroll device unavailable")?;
                    slot.ensure_emulating(
                        &mut self.emulating,
                        &self.connection,
                        &mut self.sequence,
                    )?;
                    let scroll = slot
                        .device
                        .interface::<ei::Scroll>()
                        .context("EIS scroll interface missing")?;
                    // EIS uses 120 units per wheel detent; positive Y scrolls down (opposite to Skydive).
                    scroll.scroll_discrete(-dx * 120, -dy * 120);
                    slot.device.device().frame(self.connection.serial(), ts);
                    self.connection
                        .flush()
                        .map_err(|e| anyhow!("EIS flush failed: {e}"))?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::KeyCode { code, down, reply } => {
                let _ = reply.send(self.send_key(code, down));
            }
            EisCommand::PressChord {
                code,
                mods,
                letter,
                reply,
            } => {
                let code = self
                    .keymap
                    .as_ref()
                    .map_or(code, |km| km.chord_code(letter, code));
                let res = (|| -> Result<()> {
                    for &m in &mods {
                        self.send_key(m, true)?;
                    }
                    let press_res = self
                        .send_key(code, true)
                        .and_then(|()| self.send_key(code, false));
                    for &m in mods.iter().rev() {
                        let _ = self.send_key(m, false);
                    }
                    press_res
                })();
                let _ = reply.send(res);
            }
            EisCommand::TypeText { text, reply } => {
                let res = (|| -> Result<()> {
                    let ei_text = self.text.as_ref().is_some_and(|slot| slot.resumed);
                    for step in type_steps(&text, self.keymap.as_ref(), ei_text)? {
                        let (evdev, shift_mod, altgr_mod) = match step {
                            TypeStep::Key { code, shift, altgr } => (code, shift, altgr),
                            TypeStep::Text(run) => {
                                self.send_text(&run)?;
                                continue;
                            }
                        };
                        if let Some(m) = altgr_mod {
                            self.send_key(m, true)?;
                        }
                        if let Some(m) = shift_mod {
                            self.send_key(m, true)?;
                        }
                        let key_res = self
                            .send_key(evdev, true)
                            .and_then(|()| self.send_key(evdev, false));
                        if let Some(m) = shift_mod {
                            let _ = self.send_key(m, false);
                        }
                        if let Some(m) = altgr_mod {
                            let _ = self.send_key(m, false);
                        }
                        key_res?;
                    }
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::ReleaseAll { reply } => {
                for code in self.held_buttons.clone() {
                    if let Some(slot) = &mut self.button
                        && slot.resumed
                        && let Some(btn) = slot.device.interface::<ei::Button>()
                    {
                        let ts = self.epoch.elapsed().as_micros() as u64;
                        btn.button(code, ei::button::ButtonState::Released);
                        slot.device.device().frame(self.connection.serial(), ts);
                    }
                }
                self.held_buttons.clear();
                for code in self.held_keys.clone() {
                    if let Some(slot) = &mut self.keyboard
                        && slot.resumed
                        && let Some(kb) = slot.device.interface::<ei::Keyboard>()
                    {
                        let ts = self.epoch.elapsed().as_micros() as u64;
                        kb.key(code, ei::keyboard::KeyState::Released);
                        slot.device.device().frame(self.connection.serial(), ts);
                    }
                }
                self.held_keys.clear();
                let _ = self.connection.flush();
                let _ = reply.send(Ok(()));
            }
        }
    }

    fn shutdown(&mut self) {
        for device in self.emulating.drain(..) {
            device.device().stop_emulating(self.connection.serial());
        }
        let _ = self.connection.flush();
    }
}

// reis 0.7.1's Tokio stream can clear readiness and return Pending without
// registering a waker if a read yields no complete message. Always loop back
// through readable() in that case, including for stale readiness (zero bytes).
async fn read_eis_message(
    socket: &tokio::io::unix::AsyncFd<ei::Context>,
) -> Result<reis::PendingRequestResult<ei::Event>> {
    loop {
        if let Some(message) = socket.get_ref().pending_event() {
            return Ok(message);
        }
        let mut ready = socket.readable().await?;
        ready.get_inner().read()?; // drains the socket to WouldBlock
        ready.clear_ready();
    }
}

struct EisEvents {
    socket: tokio::io::unix::AsyncFd<ei::Context>,
    converter: reis::event::EiEventConverter,
}

impl EisEvents {
    async fn connect(context: ei::Context) -> Result<Self> {
        // SAFETY: the context owns its UnixStream and keeps its fd stable
        // for the lifetime of the registration.
        let socket = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(context, tokio::io::Interest::READABLE)
        }
        .map_err(std::io::Error::from)?;
        let mut handshake =
            reis::handshake::EiHandshaker::new("freefall", ei::handshake::ContextType::Sender);
        loop {
            let event = match read_eis_message(&socket).await? {
                reis::PendingRequestResult::Request(event) => event,
                reis::PendingRequestResult::ParseError(err) => return Err(err.into()),
                reis::PendingRequestResult::InvalidObject(id) => {
                    bail!("invalid handshake object {id}")
                }
            };
            if let Some(response) = handshake.handle_event(event)? {
                let converter = reis::event::EiEventConverter::new(socket.get_ref(), response);
                return Ok(Self { socket, converter });
            }
        }
    }

    async fn next(&mut self) -> Result<EiEvent> {
        loop {
            if let Some(event) = self.converter.next_event() {
                return Ok(event);
            }
            match read_eis_message(&self.socket).await? {
                reis::PendingRequestResult::Request(event) => self.converter.handle_event(event)?,
                reis::PendingRequestResult::ParseError(err) => return Err(err.into()),
                reis::PendingRequestResult::InvalidObject(_) => continue,
            }
        }
    }
}

async fn run_eis_actor(
    eis_fd: OwnedFd,
    grants: PortalGrants,
    mapping_id: Option<String>,
    geometry: StreamGeometry,
    mut rx: mpsc::Receiver<EisCommand>,
    ready_tx: oneshot::Sender<Result<()>>,
) {
    let init = async {
        let stream = UnixStream::from(eis_fd);
        stream.set_nonblocking(true)?;
        let context =
            ei::Context::new(stream).map_err(|e| anyhow!("Failed to create EIS context: {e}"))?;
        let mut events = timeout(Duration::from_secs(3), EisEvents::connect(context))
            .await
            .context("EIS handshake timed out")?
            .context("EIS handshake failed")?;
        let connection = events.converter.connection().clone();

        let mut actor = EisActor {
            connection,
            epoch: Instant::now(),
            sequence: 0,
            grants,
            mapping_id,
            target: EiTarget::Region,
            pointer_abs: None,
            button: None,
            scroll: None,
            keyboard: None,
            text: None,
            last_key: None,
            emulating: Vec::new(),
            keymap: None,
            held_buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !actor.is_ready() {
            let Ok(next) = tokio::time::timeout_at(deadline, events.next()).await else {
                break;
            };
            if !actor.handle_event(next.context("EIS protocol error")?)? {
                bail!("EIS server disconnected during device discovery");
            }
        }
        let missing =
            missing_eis_devices(actor.grants, actor.pointer_ready(), actor.keyboard_ready());
        ensure!(
            missing.is_empty(),
            "EIS server advertised no usable {} device(s)",
            missing.join(" or ")
        );
        if let Some(pointer) = &actor.pointer_abs {
            actor.target =
                locate_stream(&pointer.regions(), actor.mapping_id.as_deref(), geometry)?;
        }
        Ok::<_, anyhow::Error>((actor, events))
    }
    .await;

    let (mut actor, mut events) = match init {
        Ok(pair) => {
            let _ = ready_tx.send(Ok(()));
            pair
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    loop {
        tokio::select! {
            ev = events.next() => {
                match ev {
                    Ok(ev) => {
                        if !actor.handle_event(ev).unwrap_or(false) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            cmd = rx.recv() => {
                match cmd {
                    Some(cmd) => actor.handle_command(cmd),
                    None => break,
                }
            }
        }
    }
    actor.shutdown();
}

struct EisClient {
    tx: mpsc::Sender<EisCommand>,
}

impl EisClient {
    async fn connect(
        eis_fd: OwnedFd,
        grants: PortalGrants,
        mapping_id: Option<String>,
        geometry: StreamGeometry,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<EisCommand>(32);
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("eis-input".into())
            .spawn(move || {
                runtime.block_on(run_eis_actor(
                    eis_fd, grants, mapping_id, geometry, rx, ready_tx,
                ));
            })
            .context("Failed to spawn EIS input thread")?;

        timeout(Duration::from_secs(6), ready_rx)
            .await
            .context("EIS startup timed out")?
            .context("EIS thread exited before handshake")??;
        Ok(Self { tx })
    }

    async fn call<F>(&self, build: F) -> Result<()>
    where
        F: FnOnce(oneshot::Sender<Result<()>>) -> EisCommand,
    {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(build(reply))
            .await
            .map_err(|_| anyhow!("EIS input actor closed"))?;
        timeout(Duration::from_secs(3), wait)
            .await
            .context("EIS input timed out")?
            .context("EIS input dropped reply")?
    }
}

struct DbusPortalInput {
    proxy: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    node_id: u32,
    logical_size: (u32, u32),
    held_buttons: BTreeSet<u32>,
    held_keys: BTreeSet<u32>,
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FakePortalEvent {
    Move { x: u32, y: u32 },
    Button { code: u32, down: bool },
    Scroll { dx: i32, dy: i32 },
    KeyCode { code: u32, down: bool },
    PressChord { code: u32, mods: Vec<u32> },
    TypeText(String),
    ReleaseAll,
}

enum PortalInputTransport {
    Eis(EisClient),
    Dbus(DbusPortalInput),
    #[cfg(test)]
    Fake(Arc<Mutex<Vec<FakePortalEvent>>>),
}

pub struct PortalInput {
    transport: PortalInputTransport,
    grants: PortalGrants,
    _session: Option<Arc<SessionCloser>>,
}

impl PortalInput {
    #[cfg(test)]
    pub(crate) fn fake(grants: PortalGrants, log: Arc<Mutex<Vec<FakePortalEvent>>>) -> Self {
        Self {
            transport: PortalInputTransport::Fake(log),
            grants,
            _session: None,
        }
    }

    pub(crate) fn grants(&self) -> PortalGrants {
        self.grants
    }

    pub fn backend_label(&self) -> &'static str {
        match self.transport {
            PortalInputTransport::Eis(_) => "EIS (libei)",
            PortalInputTransport::Dbus(_) => "RemoteDesktop D-Bus",
            #[cfg(test)]
            PortalInputTransport::Fake(_) => "Fake portal",
        }
    }

    fn require_pointer(&self) -> Result<()> {
        ensure!(
            self.grants.pointer,
            "RemoteDesktop portal did not grant pointer input"
        );
        Ok(())
    }

    fn require_keyboard(&self) -> Result<()> {
        ensure!(
            self.grants.keyboard,
            "RemoteDesktop portal did not grant keyboard input"
        );
        Ok(())
    }

    pub async fn move_to(&mut self, cursor: Cursor, screen: Screen) -> Result<()> {
        self.require_pointer()?;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::MoveAbsolute {
                    cursor,
                    screen,
                    reply,
                })
                .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let (x, y) = map_cursor_to_logical(cursor, screen, dbus.logical_size);
                dbus.proxy
                    .notify_pointer_motion_absolute(
                        &dbus.session,
                        dbus.node_id,
                        x,
                        y,
                        Default::default(),
                    )
                    .await
                    .map_err(|e| anyhow!("Portal pointer move failed: {e}"))
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::Move {
                    x: cursor.x,
                    y: cursor.y,
                });
                Ok(())
            }
        }
    }

    pub async fn button(&mut self, code: u32, down: bool) -> Result<()> {
        self.require_pointer()?;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::Button { code, down, reply })
                    .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let state = if down {
                    PortalKeyState::Pressed
                } else {
                    PortalKeyState::Released
                };
                dbus.proxy
                    .notify_pointer_button(&dbus.session, code as i32, state, Default::default())
                    .await
                    .map_err(|e| anyhow!("Portal button failed: {e}"))?;
                if down {
                    dbus.held_buttons.insert(code);
                } else {
                    dbus.held_buttons.remove(&code);
                }
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock()
                    .unwrap()
                    .push(FakePortalEvent::Button { code, down });
                Ok(())
            }
        }
    }

    pub async fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        self.require_pointer()?;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::Scroll { dx, dy, reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                if dy != 0 {
                    dbus.proxy
                        .notify_pointer_axis_discrete(
                            &dbus.session,
                            PortalAxis::Vertical,
                            -dy,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal vertical scroll failed: {e}"))?;
                }
                if dx != 0 {
                    dbus.proxy
                        .notify_pointer_axis_discrete(
                            &dbus.session,
                            PortalAxis::Horizontal,
                            -dx,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal horizontal scroll failed: {e}"))?;
                }
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::Scroll { dx, dy });
                Ok(())
            }
        }
    }

    pub async fn key_code(&mut self, code: u32, down: bool) -> Result<()> {
        self.require_keyboard()?;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::KeyCode { code, down, reply })
                    .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let state = if down {
                    PortalKeyState::Pressed
                } else {
                    PortalKeyState::Released
                };
                dbus.proxy
                    .notify_keyboard_keycode(&dbus.session, code as i32, state, Default::default())
                    .await
                    .map_err(|e| anyhow!("Portal keycode failed: {e}"))?;
                if down {
                    dbus.held_keys.insert(code);
                } else {
                    dbus.held_keys.remove(&code);
                }
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock()
                    .unwrap()
                    .push(FakePortalEvent::KeyCode { code, down });
                Ok(())
            }
        }
    }

    pub async fn press_chord(
        &mut self,
        code: u32,
        mods: &[u32],
        letter: Option<char>,
    ) -> Result<()> {
        self.require_keyboard()?;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                let mods = mods.to_vec();
                eis.call(|reply| EisCommand::PressChord {
                    code,
                    mods,
                    letter,
                    reply,
                })
                .await
            }
            PortalInputTransport::Dbus(_) => {
                for &m in mods {
                    self.key_code(m, true).await?;
                }
                let res = async {
                    self.key_code(code, true).await?;
                    self.key_code(code, false).await
                }
                .await;
                for &m in mods.iter().rev() {
                    let _ = self.key_code(m, false).await;
                }
                res
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::PressChord {
                    code,
                    mods: mods.to_vec(),
                });
                Ok(())
            }
        }
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        self.require_keyboard()?;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                let text = text.to_owned();
                eis.call(|reply| EisCommand::TypeText { text, reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                for ch in text.chars() {
                    let sym = xkb::Keysym::from_char(ch);
                    ensure!(
                        sym != xkb::Keysym::NoSymbol,
                        "Unsupported character for portal typing: {ch:?}"
                    );
                    let raw = sym.raw() as i32;
                    dbus.proxy
                        .notify_keyboard_keysym(
                            &dbus.session,
                            raw,
                            PortalKeyState::Pressed,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal keysym press failed: {e}"))?;
                    dbus.proxy
                        .notify_keyboard_keysym(
                            &dbus.session,
                            raw,
                            PortalKeyState::Released,
                            Default::default(),
                        )
                        .await
                        .map_err(|e| anyhow!("Portal keysym release failed: {e}"))?;
                }
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock()
                    .unwrap()
                    .push(FakePortalEvent::TypeText(text.to_owned()));
                Ok(())
            }
        }
    }

    pub async fn release_all(&mut self) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::ReleaseAll { reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                if self.grants.pointer {
                    for code in dbus.held_buttons.clone() {
                        let _ = dbus
                            .proxy
                            .notify_pointer_button(
                                &dbus.session,
                                code as i32,
                                PortalKeyState::Released,
                                Default::default(),
                            )
                            .await;
                    }
                }
                dbus.held_buttons.clear();
                if self.grants.keyboard {
                    for code in dbus.held_keys.clone() {
                        let _ = dbus
                            .proxy
                            .notify_keyboard_keycode(
                                &dbus.session,
                                code as i32,
                                PortalKeyState::Released,
                                Default::default(),
                            )
                            .await;
                    }
                }
                dbus.held_keys.clear();
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::ReleaseAll);
                Ok(())
            }
        }
    }
}

pub struct PortalOpenResult {
    pub capture: PortalCapture,
    pub input: Option<PortalInput>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    pub dimensions: (u32, u32),
    pub screen: Screen,
}

async fn preferred_cursor_mode(screencast: &Screencast) -> CursorMode {
    match screencast.available_cursor_modes().await {
        Ok(modes) if modes.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => CursorMode::HIDDEN,
    }
}

fn grants_from_devices(devices: DeviceType) -> PortalGrants {
    PortalGrants {
        pointer: devices.contains(DeviceType::POINTER),
        keyboard: devices.contains(DeviceType::KEYBOARD),
    }
}

fn missing_grant_labels(grants: PortalGrants) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !grants.pointer {
        missing.push("pointer");
    }
    if !grants.keyboard {
        missing.push("keyboard");
    }
    missing
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PortalTransportPlan {
    ViewOnly,
    UseDbus,
    TryEis { allow_dbus_fallback: bool },
}

fn plan_portal_transport(
    mode: PortalInputMode,
    grants: PortalGrants,
) -> Result<PortalTransportPlan> {
    if !grants.any() {
        if mode == PortalInputMode::Eis {
            bail!(
                "RemoteDesktop granted no pointer or keyboard; --portal-input eis requires \
                 portal input permission (allow input in the portal dialog or use \
                 --portal-input auto for view-only capture)"
            );
        }
        return Ok(PortalTransportPlan::ViewOnly);
    }
    match mode {
        PortalInputMode::Dbus => Ok(PortalTransportPlan::UseDbus),
        PortalInputMode::Auto => Ok(PortalTransportPlan::TryEis {
            allow_dbus_fallback: true,
        }),
        PortalInputMode::Eis => Ok(PortalTransportPlan::TryEis {
            allow_dbus_fallback: false,
        }),
    }
}

pub async fn open(mode: PortalInputMode) -> Result<PortalOpenResult> {
    open_with(mode, open_session).await
}

async fn open_with<T, F, Fut>(mode: PortalInputMode, mut attempt: F) -> Result<T>
where
    F: FnMut(PortalInputMode) -> Fut,
    Fut: Future<Output = Result<SessionOpen<T>>>,
{
    match attempt(mode).await? {
        SessionOpen::Ready(opened) => Ok(opened),
        SessionOpen::EisUnusable(e) => {
            // ConnectToEIS makes the session EIS-only, so D-Bus input needs a new session.
            eprintln!(
                "[INPUT] EIS unusable ({e:#}); reopening the portal session for RemoteDesktop D-Bus input"
            );
            match attempt(PortalInputMode::Dbus).await? {
                SessionOpen::Ready(opened) => Ok(opened),
                SessionOpen::EisUnusable(e) => Err(e),
            }
        }
    }
}

enum SessionOpen<T = PortalOpenResult> {
    Ready(T),
    EisUnusable(anyhow::Error),
}

async fn open_session(mode: PortalInputMode) -> Result<SessionOpen> {
    let runtime = Handle::current();
    let screencast = Screencast::new()
        .await
        .map_err(|e| anyhow!("XDG Desktop Portal ScreenCast unavailable: {e}"))?;
    let cursor_mode = preferred_cursor_mode(&screencast).await;

    let remote_desktop = RemoteDesktop::new()
        .await
        .map_err(|e| anyhow!("XDG Desktop Portal RemoteDesktop unavailable: {e}"))?;
    let session = Arc::new(
        remote_desktop
            .create_session(Default::default())
            .await
            .map_err(|e| anyhow!("RemoteDesktop CreateSession failed: {e}"))?,
    );
    let closer = Arc::new(SessionCloser {
        session: Mutex::new(Some(session.clone())),
        runtime,
    });
    let saved_token = load_restore_token(REMOTE_DESKTOP_TOKEN_FILE);
    remote_desktop
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(saved_token.as_deref()),
        )
        .await
        .map_err(|e| anyhow!("RemoteDesktop SelectDevices failed: {e}"))?
        .response()
        .map_err(|e| anyhow!("RemoteDesktop SelectDevices rejected: {e}"))?;
    screencast
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_cursor_mode(cursor_mode),
        )
        .await
        .map_err(|e| anyhow!("ScreenCast SelectSources failed: {e}"))?
        .response()
        .map_err(|e| anyhow!("ScreenCast SelectSources rejected: {e}"))?;

    let started = remote_desktop
        .start(&session, None, StartOptions::default())
        .await
        .map_err(|e| anyhow!("RemoteDesktop Start failed: {e}"))?
        .response()
        .map_err(|e| anyhow!("RemoteDesktop permission denied or cancelled: {e}"))?;

    let grants = grants_from_devices(started.devices());
    let plan = match plan_portal_transport(mode, grants) {
        Ok(plan) => plan,
        Err(e) => {
            closer.close().await;
            return Err(e);
        }
    };
    save_restore_token(REMOTE_DESKTOP_TOKEN_FILE, started.restore_token());

    let stream = started
        .streams()
        .first()
        .context("Portal RemoteDesktop session returned no monitor stream")?
        .clone();
    let pw_fd = screencast
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .map_err(|e| anyhow!("OpenPipeWireRemote failed: {e}"))?;

    let capture = PortalCapture::start(pw_fd, &stream, closer.clone())?;
    let first_dims = capture.wait_first_frame(Duration::from_secs(5)).await?;
    let logical_rect = capture.logical_rect;
    let logical_size = logical_rect.map_or(first_dims, |(_, _, w, h)| (w, h));
    let screen = scale_screen(first_dims.0, first_dims.1)?;

    let node_id = stream.pipe_wire_node_id();
    let missing = missing_grant_labels(grants);
    let transport = match plan {
        PortalTransportPlan::ViewOnly => {
            eprintln!(
                "[INPUT] RemoteDesktop granted no pointer or keyboard; portal input disabled (view-only)"
            );
            None
        }
        PortalTransportPlan::UseDbus => {
            Some(dbus_input(remote_desktop, session, node_id, logical_size))
        }
        PortalTransportPlan::TryEis {
            allow_dbus_fallback,
        } => match remote_desktop
            .connect_to_eis(&session, ConnectToEISOptions::default())
            .await
        {
            Ok(eis_fd) => match EisClient::connect(
                eis_fd,
                grants,
                stream.mapping_id().map(ToOwned::to_owned),
                StreamGeometry::from(&stream),
            )
            .await
            {
                Ok(eis) => Some(PortalInputTransport::Eis(eis)),
                Err(e) => {
                    drop(capture);
                    closer.close().await;
                    if !allow_dbus_fallback {
                        return Err(
                            e.context("EIS input unusable; pass --portal-input dbus to skip EIS")
                        );
                    }
                    return Ok(SessionOpen::EisUnusable(e));
                }
            },
            Err(e) if !allow_dbus_fallback => {
                drop(capture);
                closer.close().await;
                bail!("ConnectToEIS unavailable ({e}); pass --portal-input dbus to skip EIS")
            }
            Err(e) => {
                eprintln!(
                    "[INPUT] ConnectToEIS unavailable ({e}); using RemoteDesktop D-Bus input"
                );
                Some(dbus_input(remote_desktop, session, node_id, logical_size))
            }
        },
    };
    if transport.is_some() && !missing.is_empty() {
        eprintln!(
            "[INPUT] RemoteDesktop did not grant {}; those commands will fail",
            missing.join(" or ")
        );
    }

    let input = transport.map(|transport| PortalInput {
        transport,
        grants,
        _session: Some(closer),
    });
    println!(
        "[PORTAL] Combined RemoteDesktop + ScreenCast ready (node {}, input {}, frame {}x{} -> {}x{})",
        node_id,
        input.as_ref().map_or("none", PortalInput::backend_label),
        first_dims.0,
        first_dims.1,
        screen.width,
        screen.height
    );
    Ok(SessionOpen::Ready(PortalOpenResult {
        capture,
        input,
        logical_rect,
        dimensions: first_dims,
        screen,
    }))
}

fn dbus_input(
    proxy: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    node_id: u32,
    logical_size: (u32, u32),
) -> PortalInputTransport {
    PortalInputTransport::Dbus(DbusPortalInput {
        proxy,
        session,
        node_id,
        logical_size,
        held_buttons: BTreeSet::new(),
        held_keys: BTreeSet::new(),
    })
}

#[derive(Debug, Default)]
pub struct PortalProbe {
    pub screencast: String,
    pub remote_desktop: String,
}

pub async fn probe_portals() -> PortalProbe {
    let sc = match timeout(Duration::from_secs(2), Screencast::new()).await {
        Ok(Ok(proxy)) => {
            let v = proxy.version();
            let cursor = match timeout(Duration::from_secs(1), proxy.available_cursor_modes()).await
            {
                Ok(Ok(m)) if m.contains(CursorMode::EMBEDDED) => ", embedded cursor",
                _ => "",
            };
            format!("available (v{v}{cursor})")
        }
        Ok(Err(e)) => format!("unavailable ({e})"),
        Err(_) => "timed out".into(),
    };
    let rd = match timeout(Duration::from_secs(2), RemoteDesktop::new()).await {
        Ok(Ok(proxy)) => {
            let v = proxy.version();
            if v >= 2 {
                format!("available (v{v}, ConnectToEIS supported)")
            } else {
                format!("available (v{v}, D-Bus Notify* fallback)")
            }
        }
        Ok(Err(e)) => format!("unavailable ({e})"),
        Err(_) => "timed out".into(),
    };
    PortalProbe {
        screencast: sc,
        remote_desktop: rd,
    }
}

#[allow(dead_code)]
fn _assert_fd_trait(fd: &OwnedFd) -> i32 {
    fd.as_raw_fd()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn eis_discovery_rearms_after_partial_seat_message() -> Result<()> {
        use reis::{PendingRequestResult::Request, eis, handshake::EisHandshaker};
        use rustix::io::ioctl_fionread;
        use tokio::task::{LocalSet, spawn_local, yield_now};

        let local = LocalSet::new();
        let scenario = async {
            let (mut client, mut peer) = UnixStream::pair()?;
            let server = eis::Context::new(peer.try_clone()?)?;
            let mut handshake = EisHandshaker::new(&server, 1);
            let (_tx, rx) = mpsc::channel(1);
            let (ready_tx, ready) = oneshot::channel();
            spawn_local(run_eis_actor(
                client.try_clone()?.into(),
                PortalGrants {
                    pointer: true,
                    keyboard: true,
                },
                None,
                StreamGeometry::default(),
                rx,
                ready_tx,
            ));

            while server.read()? == 0 {
                yield_now().await;
            }
            let connection = loop {
                let Some(Request(request)) = server.pending_request() else {
                    bail!("incomplete handshake");
                };
                if let Some(response) = handshake.handle_request(request)? {
                    break response.connection;
                }
            };
            let seat = connection.seat(1);
            seat.capability(1, "ei_pointer_absolute");
            seat.capability(2, "ei_button");
            seat.capability(4, "ei_keyboard");
            server.flush()?;
            while ioctl_fionread(&client)? != 0 {
                yield_now().await;
            }
            seat.done();
            server.flush()?;

            // On this single-threaded runtime the actor cannot read until we yield.
            // Replay the server's batch with the last byte of seat.done held back.
            let mut batch = vec![0; ioctl_fionread(&client)? as usize];
            client.read_exact(&mut batch)?;
            let last = batch.pop().unwrap();
            peer.write_all(&batch)?;
            while ioctl_fionread(&client)? != 0 {
                yield_now().await;
            }
            peer.write_all(&[last])?;

            while server.read()? == 0 {
                yield_now().await;
            }
            assert!(matches!(
                server.pending_request(),
                Some(Request(eis::Request::Seat(
                    _,
                    eis::seat::Request::Bind { capabilities: 7 }
                )))
            ));
            let device = seat.device(1);
            device.device_type(eis::device::DeviceType::Virtual);
            device.interface::<eis::PointerAbsolute>(1);
            device.interface::<eis::Button>(1);
            device.interface::<eis::Keyboard>(1);
            device.region(0, 0, 800, 600, 1.0);
            device.done();
            device.resumed(2);
            server.flush()?;
            ready.await?
        };
        timeout(Duration::from_secs(1), local.run_until(scenario)).await?
    }

    #[tokio::test]
    async fn eis_types_missing_characters_through_the_text_device() -> Result<()> {
        use reis::{PendingRequestResult::Request, eis, handshake::EisHandshaker};
        use tokio::task::{LocalSet, spawn_local, yield_now};

        async fn next(server: &eis::Context) -> Result<eis::Request> {
            loop {
                match server.pending_request() {
                    Some(Request(request)) => return Ok(request),
                    Some(_) => bail!("invalid EIS request"),
                    None => {}
                }
                while server.read()? == 0 {
                    yield_now().await;
                }
            }
        }

        let scenario = async {
            let (client, peer) = UnixStream::pair()?;
            let server = eis::Context::new(peer)?;
            let mut handshake = EisHandshaker::new(&server, 1);
            let (tx, rx) = mpsc::channel(1);
            let (ready_tx, ready) = oneshot::channel();
            spawn_local(run_eis_actor(
                client.into(),
                PortalGrants {
                    pointer: false,
                    keyboard: true,
                },
                None,
                StreamGeometry::default(),
                rx,
                ready_tx,
            ));
            let connection = loop {
                if let Some(response) = handshake.handle_request(next(&server).await?)? {
                    break response.connection;
                }
            };
            let seat = connection.seat(1);
            seat.capability(1, "ei_keyboard");
            seat.capability(2, "ei_text");
            seat.done();
            server.flush()?;
            while !matches!(
                next(&server).await?,
                eis::Request::Seat(_, eis::seat::Request::Bind { capabilities: 3 })
            ) {}
            // KWin offers text on a device of its own.
            let text = seat.device(1);
            text.device_type(eis::device::DeviceType::Virtual);
            text.interface::<eis::Text>(1);
            text.done();
            text.resumed(2);
            let keyboard = seat.device(1);
            keyboard.device_type(eis::device::DeviceType::Virtual);
            keyboard.interface::<eis::Keyboard>(1);
            keyboard.done();
            keyboard.resumed(3);
            server.flush()?;
            ready.await??;

            for text in ["b", "a語é\n"] {
                let (reply, done) = oneshot::channel();
                tx.send(EisCommand::TypeText {
                    text: text.into(),
                    reply,
                })
                .await?;
                done.await??;
            }

            let mut sent = Vec::new();
            while sent.len() < 10 {
                match next(&server).await? {
                    eis::Request::Keyboard(_, eis::keyboard::Request::Key { key, .. }) => {
                        sent.push(key.to_string());
                    }
                    eis::Request::Text(_, eis::text::Request::Utf8 { text }) => sent.push(text),
                    eis::Request::Device(_, eis::device::Request::Frame { .. }) => {
                        sent.push("frame".into());
                    }
                    _ => {}
                }
            }
            assert_eq!(
                sent,
                [
                    "48", "frame", "48", "frame", "a語é", "frame", "28", "frame", "28", "frame"
                ]
            );
            Ok(())
        };
        timeout(Duration::from_secs(5), LocalSet::new().run_until(scenario)).await?
    }

    #[test]
    fn copy_video_frame_handles_bgra_bgrx_rgb_and_padded_stride() -> Result<()> {
        // 2x2 BGRA with padded stride of 12 bytes (row_bytes = 8, 4 bytes padding)
        let mut bgra = vec![0xAA; 24];
        // Row 0: (B=10, G=20, R=30, A=255), (B=40, G=50, R=60, A=128)
        bgra[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        // Row 1 at offset 12: (B=70, G=80, R=90, A=64), (B=1, G=2, R=3, A=0)
        bgra[12..20].copy_from_slice(&[70, 80, 90, 64, 1, 2, 3, 0]);

        let img = copy_video_frame(&bgra, 2, 2, 12, PixelFormat::Bgra)?;
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [60, 50, 40, 128]);
        assert_eq!(img.get_pixel(0, 1).0, [90, 80, 70, 64]);
        assert_eq!(img.get_pixel(1, 1).0, [3, 2, 1, 0]);

        let bgrx = copy_video_frame(&bgra, 2, 2, 12, PixelFormat::Bgrx)?;
        assert_eq!(bgrx.get_pixel(1, 1).0, [3, 2, 1, 255]);

        let rgb = [11u8, 22, 33, 44, 55, 66, 0xFF, 0xFF, 77, 88, 99, 1, 2, 3];
        let rgb_img = copy_video_frame(&rgb, 2, 2, 8, PixelFormat::Rgb)?;
        assert_eq!(rgb_img.get_pixel(0, 0).0, [11, 22, 33, 255]);
        assert_eq!(rgb_img.get_pixel(1, 1).0, [1, 2, 3, 255]);

        assert!(copy_video_frame(&[0; 4], 2, 2, 8, PixelFormat::Rgba).is_err());
        Ok(())
    }

    fn region(x: u32, y: u32, width: u32, height: u32) -> EiRegion {
        EiRegion {
            x,
            y,
            width,
            height,
            mapping_id: None,
        }
    }

    fn geometry(position: Option<(i32, i32)>, size: (u32, u32)) -> StreamGeometry {
        StreamGeometry {
            position,
            size: Some(size),
        }
    }

    /// Resolves the target and maps one frame point, as the EIS actor does.
    fn eis_point(
        regions: &[EiRegion],
        mapping_id: Option<&str>,
        stream: StreamGeometry,
        frame: (u32, u32),
        (x, y): (u32, u32),
    ) -> Result<(f32, f32)> {
        let screen = Screen {
            width: frame.0,
            height: frame.1,
            ink: false,
        };
        let target = locate_stream(regions, mapping_id, stream)?;
        let point = map_cursor_to_regions(Cursor { x, y }, screen, regions, mapping_id, target)?;
        assert!(
            regions.is_empty()
                || regions.iter().any(|r| {
                    let (x, y) = (f64::from(point.0), f64::from(point.1));
                    x >= f64::from(r.x)
                        && x < f64::from(r.x) + f64::from(r.width)
                        && y >= f64::from(r.y)
                        && y < f64::from(r.y) + f64::from(r.height)
                }),
            "{point:?} is outside every region and would be dropped"
        );
        Ok(point)
    }

    fn assert_near(got: (f32, f32), want: (f32, f32), tolerance: f32) {
        assert!(
            (got.0 - want.0).abs() <= tolerance && (got.1 - want.1).abs() <= tolerance,
            "got {got:?}, want {want:?}"
        );
    }

    // The layout and region order reported in issue #105.
    fn kde_workspace() -> Vec<EiRegion> {
        vec![
            region(5120, 1440, 1920, 1080),
            region(0, 1440, 5120, 1440),
            region(0, 0, 2560, 1440),
            region(2560, 0, 2560, 1440),
        ]
    }

    #[test]
    fn kde_full_workspace_points_reach_the_monitor_under_the_cursor() -> Result<()> {
        let regions = kde_workspace();
        let stream = geometry(None, (7040, 2880));
        for (frame, cursor, want) in [
            ((2640, 1080), (952, 849), (2540.0, 2265.0)),
            ((1760, 720), (315, 205), (1262.0, 822.0)),
            ((1760, 720), (960, 180), (3842.0, 722.0)),
            ((1760, 720), (1520, 495), (6082.0, 1982.0)),
        ] {
            let got = eis_point(&regions, None, stream, frame, cursor)?;
            assert_near(got, want, 1.0);
        }
        Ok(())
    }

    #[test]
    fn workspace_points_on_a_shared_edge_stay_on_their_own_monitor() -> Result<()> {
        let regions = kde_workspace();
        let stream = geometry(None, (7040, 2880));
        let at = |cursor| eis_point(&regions, None, stream, (7040, 2880), cursor);
        assert_near(at((5119, 2000))?, (5119.0, 2000.5), 0.01);
        assert_near(at((5120, 2000))?, (5120.5, 2000.5), 0.01);
        assert_near(at((2559, 1439))?, (2559.0, 1439.0), 0.01);
        assert_near(at((2560, 1440))?, (2560.5, 1440.5), 0.01);
        Ok(())
    }

    #[test]
    fn workspace_points_in_layout_gaps_move_to_the_nearest_monitor() -> Result<()> {
        let regions = kde_workspace();
        let stream = geometry(None, (7040, 2880));
        let at = |cursor| eis_point(&regions, None, stream, (1760, 720), cursor);
        // Above eDP-1, closer to it than to DP-11.
        assert_near(at((1700, 350))?, (6802.0, 1440.0), 0.01);
        // Right of DP-11, far above eDP-1.
        assert_near(at((1300, 20))?, (5119.0, 82.0), 0.01);
        // Below eDP-1.
        assert_near(at((1759, 719))?, (7038.0, 2519.0), 0.01);
        assert_near(at((0, 0))?, (2.0, 2.0), 0.01);
        Ok(())
    }

    #[test]
    fn workspace_origin_comes_from_the_regions() -> Result<()> {
        // Logical sizes of a 150% 4K and a 100% 1080p monitor, away from the origin.
        let regions = [region(3060, 200, 1920, 1080), region(500, 200, 2560, 1440)];
        for position in [None, Some((0, 0)), Some((-2560, 0))] {
            // One pixel short, as fractional scaling can round it.
            let stream = geometry(position, (4479, 1440));
            let at = |cursor| eis_point(&regions, None, stream, (2240, 720), cursor);
            assert_near(at((640, 360))?, (1781.0, 921.0), 1.0);
            assert_near(at((1760, 270))?, (4021.0, 741.0), 1.0);
        }
        Ok(())
    }

    #[test]
    fn positioned_streams_map_within_their_own_rectangle() -> Result<()> {
        let regions = kde_workspace();
        let monitor = geometry(Some((2560, 0)), (2560, 1440));
        let at = |cursor| eis_point(&regions, None, monitor, (1280, 720), cursor);
        assert_near(at((0, 0))?, (2561.0, 1.0), 0.01);
        assert_near(at((1279, 719))?, (5119.0, 1439.0), 0.01);

        let straddling = geometry(Some((1560, 440)), (2000, 1000));
        let at = |cursor| eis_point(&regions, None, straddling, (1440, 720), cursor);
        assert_near(at((360, 360))?, (2060.7, 940.7), 0.1);
        assert_near(at((1080, 360))?, (3060.7, 940.7), 0.1);
        Ok(())
    }

    #[test]
    fn paired_and_sole_regions_take_the_whole_frame() -> Result<()> {
        let mut regions = [region(0, 0, 1920, 1080), region(1920, 0, 2560, 1440)];
        regions[0].mapping_id = Some("left".into());
        regions[1].mapping_id = Some("right".into());
        let stream = geometry(Some((0, 0)), (1920, 1080));
        let frame = (1280, 720);

        let point = eis_point(&regions, Some("right"), stream, frame, (640, 360))?;
        assert_near(point, (3201.0, 721.0), 0.01);
        let unknown_id = eis_point(&regions, Some("other"), stream, frame, (640, 360))?;
        assert_near(unknown_id, (960.75, 540.75), 0.01);

        for stream in [StreamGeometry::default(), geometry(None, (3840, 2160))] {
            let sole = eis_point(&regions[1..], None, stream, frame, (640, 360))?;
            assert_near(sole, (3201.0, 721.0), 0.01);
            let corner = eis_point(&regions[1..], None, stream, frame, (9999, 9999))?;
            assert_near(corner, (4479.0, 1439.0), 0.01);
        }

        let point = eis_point(&[], None, stream, frame, (640, 360))?;
        assert_near(point, (960.75, 540.75), 0.01);
        Ok(())
    }

    #[test]
    fn unplaceable_streams_are_rejected_instead_of_guessed() {
        let regions = kde_workspace();
        for stream in [
            // A KDE rectangular-region share has a size but no position.
            geometry(None, (800, 600)),
            geometry(Some((-1920, 0)), (1920, 1080)),
            StreamGeometry::default(),
        ] {
            assert!(locate_stream(&regions, None, stream).is_err(), "{stream:?}");
        }
        assert!(locate_stream(&[], None, StreamGeometry::default()).is_err());
    }

    #[test]
    fn xkb_keymap_lookup_maps_shifted_and_unshifted_us_characters() -> Result<()> {
        let map = KeymapLookup::from_xkb_string(
            r#"xkb_keymap {
                xkb_keycodes { include "evdev+aliases(qwerty)" };
                xkb_types { include "complete" };
                xkb_compatibility { include "complete" };
                xkb_symbols { include "pc+us+inet(evdev)" };
            };"#,
        )?;
        let a = map.lookup_char('a').context("missing 'a'")?;
        assert_eq!(a.evdev_code, 30);
        assert!(!a.shift);

        let upper_a = map.lookup_char('A').context("missing 'A'")?;
        assert_eq!(upper_a.evdev_code, 30);
        assert!(upper_a.shift);

        let bang = map.lookup_char('!').context("missing '!'")?;
        assert_eq!(bang.evdev_code, 2);
        assert!(bang.shift);
        Ok(())
    }

    fn layout(symbols: &str) -> Result<KeymapLookup> {
        KeymapLookup::from_xkb_string(&format!(
            r#"xkb_keymap {{
                xkb_keycodes {{ include "evdev+aliases(qwerty)" }};
                xkb_types {{ include "complete" }};
                xkb_compatibility {{ include "complete" }};
                xkb_symbols {{ include "{symbols}" }};
            }};"#
        ))
    }

    #[test]
    fn typing_uses_keys_unless_the_layout_lacks_a_character() -> Result<()> {
        let key = |code, shift: Option<u32>| TypeStep::Key {
            code,
            shift,
            altgr: None,
        };
        let us = layout("pc+us")?;
        assert_eq!(
            type_steps("aA!", Some(&us), true)?,
            [
                key(30, None),
                key(30, Some(us.shift_evdev)),
                key(2, Some(us.shift_evdev)),
            ]
        );
        let mixed = type_steps("source 日本語\nok", Some(&us), true)?;
        assert!(
            matches!(
                mixed.as_slice(),
                [TypeStep::Text(first), TypeStep::Key { .. }, TypeStep::Text(second)]
                    if first == "source 日本語" && second == "ok"
            ),
            "{mixed:?}"
        );
        // Text the layout covers is typed the same with or without a text device.
        let ascii: String = (' '..='~').collect();
        assert_eq!(
            type_steps(&ascii, Some(&us), true)?,
            type_steps(&ascii, Some(&us), false)?
        );
        // Latin letters are not on a Russian layout, so US positions would type Cyrillic.
        assert_eq!(
            type_steps("ok", Some(&layout("pc+ru")?), true)?,
            [TypeStep::Text("ok".into())]
        );
        assert_eq!(type_steps("a", None, true)?, [key(30, None)]);

        let emoji = "👩‍💻".repeat(100);
        let runs = type_steps(&emoji, Some(&us), true)?;
        let runs: Vec<_> = runs
            .iter()
            .map(|step| match step {
                TypeStep::Text(run) => run.as_str(),
                TypeStep::Key { .. } => panic!("{step:?}"),
            })
            .collect();
        assert!(runs.iter().all(|run| run.len() <= MAX_EI_TEXT));
        assert_eq!(runs.concat(), emoji);

        // Without a text device the whole string is refused before any key is sent.
        let err = type_steps("a語", Some(&us), false).unwrap_err();
        assert_eq!(err.to_string(), "Character not in EIS keymap: '語'");
        assert!(type_steps("\u{7}", Some(&us), true).is_err());
        Ok(())
    }

    #[test]
    fn chord_letters_follow_the_active_layout() -> Result<()> {
        const KEY_A: u32 = 30;
        const KEY_Q: u32 = 16;
        const KEY_C: u32 = 46;
        const KEY_I: u32 = 23;
        const KEY_1: u32 = 2;

        let azerty = layout("pc+fr")?;
        assert_eq!(azerty.chord_code(Some('a'), KEY_A), KEY_Q);
        assert_eq!(azerty.chord_code(Some('Q'), KEY_Q), KEY_A);
        assert_eq!(azerty.chord_code(None, KEY_1), KEY_1);

        let dvorak = layout("pc+us(dvorak)")?;
        assert_eq!(dvorak.chord_code(Some('c'), KEY_C), KEY_I);

        let russian = layout("pc+ru")?;
        assert_eq!(russian.chord_code(Some('c'), KEY_C), KEY_C);
        Ok(())
    }

    #[test]
    fn restore_tokens_round_trip_with_private_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(
            load_restore_token_from(dir.path(), REMOTE_DESKTOP_TOKEN_FILE),
            None
        );
        save_restore_token_to(dir.path(), REMOTE_DESKTOP_TOKEN_FILE, "tok-12345")?;
        assert_eq!(
            load_restore_token_from(dir.path(), REMOTE_DESKTOP_TOKEN_FILE).as_deref(),
            Some("tok-12345")
        );
        let mode = fs::metadata(dir.path().join(REMOTE_DESKTOP_TOKEN_FILE))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        Ok(())
    }

    #[test]
    fn portal_transport_plan_enforces_grants_and_explicit_eis() -> Result<()> {
        let none = PortalGrants::NONE;
        let pointer = PortalGrants {
            pointer: true,
            keyboard: false,
        };
        let keyboard = PortalGrants {
            pointer: false,
            keyboard: true,
        };
        let both = PortalGrants {
            pointer: true,
            keyboard: true,
        };

        assert_eq!(
            plan_portal_transport(PortalInputMode::Auto, none)?,
            PortalTransportPlan::ViewOnly
        );
        assert_eq!(
            plan_portal_transport(PortalInputMode::Dbus, none)?,
            PortalTransportPlan::ViewOnly
        );
        let eis_none_err = plan_portal_transport(PortalInputMode::Eis, none).unwrap_err();
        assert!(
            eis_none_err.to_string().contains("--portal-input eis"),
            "{eis_none_err:#}"
        );

        for grants in [pointer, keyboard, both] {
            assert_eq!(
                plan_portal_transport(PortalInputMode::Auto, grants)?,
                PortalTransportPlan::TryEis {
                    allow_dbus_fallback: true
                }
            );
            assert_eq!(
                plan_portal_transport(PortalInputMode::Eis, grants)?,
                PortalTransportPlan::TryEis {
                    allow_dbus_fallback: false
                }
            );
            assert_eq!(
                plan_portal_transport(PortalInputMode::Dbus, grants)?,
                PortalTransportPlan::UseDbus
            );
        }
        Ok(())
    }

    #[test]
    fn eis_capabilities_and_readiness_follow_granted_devices() {
        let pointer = PortalGrants {
            pointer: true,
            keyboard: false,
        };
        let keyboard = PortalGrants {
            pointer: false,
            keyboard: true,
        };
        let both = PortalGrants {
            pointer: true,
            keyboard: true,
        };

        assert!(eis_capabilities_for(PortalGrants::NONE).is_empty());

        let ptr_caps = eis_capabilities_for(pointer);
        assert!(ptr_caps.contains(DeviceCapability::PointerAbsolute));
        assert!(ptr_caps.contains(DeviceCapability::Button));
        assert!(ptr_caps.contains(DeviceCapability::Scroll));
        assert!(!ptr_caps.contains(DeviceCapability::Keyboard));

        let kb_caps = eis_capabilities_for(keyboard);
        assert!(kb_caps.contains(DeviceCapability::Keyboard));
        assert!(
            kb_caps.contains(DeviceCapability::Text) && !ptr_caps.contains(DeviceCapability::Text)
        );
        assert!(!kb_caps.contains(DeviceCapability::PointerAbsolute));
        assert!(!kb_caps.contains(DeviceCapability::Button));
        assert!(!kb_caps.contains(DeviceCapability::Scroll));

        let both_caps = eis_capabilities_for(both);
        assert!(both_caps.contains(DeviceCapability::PointerAbsolute));
        assert!(both_caps.contains(DeviceCapability::Button));
        assert!(both_caps.contains(DeviceCapability::Scroll));
        assert!(both_caps.contains(DeviceCapability::Keyboard));

        assert!(missing_eis_devices(pointer, true, false).is_empty());
        assert_eq!(missing_eis_devices(pointer, false, true), ["pointer"]);
        assert!(missing_eis_devices(keyboard, false, true).is_empty());
        assert_eq!(missing_eis_devices(keyboard, true, false), ["keyboard"]);
        assert!(missing_eis_devices(both, true, true).is_empty());
        assert_eq!(missing_eis_devices(both, true, false), ["keyboard"]);
        assert_eq!(missing_eis_devices(both, false, true), ["pointer"]);
        assert_eq!(
            missing_eis_devices(both, false, false),
            ["pointer", "keyboard"]
        );
    }

    #[tokio::test]
    async fn open_with_reopens_for_dbus_only_when_eis_is_unusable() -> Result<()> {
        let mut attempts = Vec::new();
        let reopened = open_with(PortalInputMode::Auto, |mode| {
            attempts.push(mode);
            async move {
                match mode {
                    PortalInputMode::Auto => Ok(SessionOpen::EisUnusable(anyhow!("no eis device"))),
                    PortalInputMode::Dbus => Ok(SessionOpen::Ready("dbus")),
                    PortalInputMode::Eis => unreachable!(),
                }
            }
        })
        .await?;
        assert_eq!(reopened, "dbus");
        assert_eq!(attempts, [PortalInputMode::Auto, PortalInputMode::Dbus]);

        let mut eis_attempts = Vec::new();
        let err = open_with(PortalInputMode::Eis, |mode| {
            eis_attempts.push(mode);
            async move { Err::<SessionOpen<&str>, _>(anyhow!("eis required")) }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("eis required"), "{err:#}");
        assert_eq!(eis_attempts, [PortalInputMode::Eis]);

        let mut dbus_attempts = Vec::new();
        let direct = open_with(PortalInputMode::Dbus, |mode| {
            dbus_attempts.push(mode);
            async move { Ok(SessionOpen::Ready("dbus")) }
        })
        .await?;
        assert_eq!(direct, "dbus");
        assert_eq!(dbus_attempts, [PortalInputMode::Dbus]);
        Ok(())
    }

    #[tokio::test]
    async fn portal_input_enforces_partial_and_empty_grants() -> Result<()> {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink: false,
        };
        let cursor = Cursor { x: 100, y: 200 };

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut ptr_only = PortalInput::fake(
            PortalGrants {
                pointer: true,
                keyboard: false,
            },
            log.clone(),
        );
        ptr_only.move_to(cursor, screen).await?;
        ptr_only.button(272, true).await?;
        ptr_only.scroll(0, -1).await?;
        assert!(ptr_only.key_code(30, true).await.is_err());
        assert!(ptr_only.press_chord(30, &[29], None).await.is_err());
        assert!(ptr_only.type_text("hi").await.is_err());
        ptr_only.release_all().await?;
        assert_eq!(
            *log.lock().unwrap(),
            [
                FakePortalEvent::Move { x: 100, y: 200 },
                FakePortalEvent::Button {
                    code: 272,
                    down: true,
                },
                FakePortalEvent::Scroll { dx: 0, dy: -1 },
                FakePortalEvent::ReleaseAll,
            ]
        );

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut kb_only = PortalInput::fake(
            PortalGrants {
                pointer: false,
                keyboard: true,
            },
            log.clone(),
        );
        kb_only.key_code(30, true).await?;
        kb_only.press_chord(46, &[29], None).await?;
        kb_only.type_text("ok").await?;
        assert!(kb_only.move_to(cursor, screen).await.is_err());
        assert!(kb_only.button(272, true).await.is_err());
        assert!(kb_only.scroll(0, 0).await.is_err());
        kb_only.release_all().await?;
        assert_eq!(
            *log.lock().unwrap(),
            [
                FakePortalEvent::KeyCode {
                    code: 30,
                    down: true,
                },
                FakePortalEvent::PressChord {
                    code: 46,
                    mods: vec![29],
                },
                FakePortalEvent::TypeText("ok".into()),
                FakePortalEvent::ReleaseAll,
            ]
        );

        let log = Arc::new(Mutex::new(Vec::new()));
        let mut empty = PortalInput::fake(PortalGrants::NONE, log.clone());
        assert!(empty.move_to(cursor, screen).await.is_err());
        assert!(empty.button(272, true).await.is_err());
        assert!(empty.scroll(0, -1).await.is_err());
        assert!(empty.key_code(30, true).await.is_err());
        assert!(empty.press_chord(30, &[], None).await.is_err());
        assert!(empty.type_text("a").await.is_err());
        empty.release_all().await?;
        assert_eq!(*log.lock().unwrap(), [FakePortalEvent::ReleaseAll]);
        Ok(())
    }

    #[test]
    fn cached_portal_frame_tracks_source_banner_size_and_encoding() -> Result<()> {
        let src_a = Arc::new(RgbaImage::from_pixel(
            64,
            32,
            image::Rgba([10, 20, 30, 255]),
        ));
        let src_b = Arc::new(RgbaImage::from_pixel(
            64,
            32,
            image::Rgba([10, 20, 30, 255]),
        ));
        let screen = Screen {
            width: 64,
            height: 32,
            ink: false,
        };
        let other_screen = Screen {
            width: 32,
            height: 16,
            ink: false,
        };
        let banner_a = ActionBanner::new("@ff a", "cyan").context("banner a")?;
        let banner_b = ActionBanner::new("@ff a", "cyan").context("banner b")?;

        let frame = prepare_frame_from_rgba(
            &src_a,
            screen,
            None,
            Some(&banner_a),
            FrameEncoding::NativeRaw,
        )?;
        let cached = CachedPortalFrame {
            source: src_a.clone(),
            target_dims: (screen.width, screen.height),
            banner: Some(banner_a.clone()),
            encoding: FrameEncoding::NativeRaw,
            frame,
        };
        assert!(cached.matches(&src_a, screen, Some(&banner_a), FrameEncoding::NativeRaw));
        assert!(!cached.matches(&src_b, screen, Some(&banner_a), FrameEncoding::NativeRaw));
        assert!(!cached.matches(
            &src_a,
            other_screen,
            Some(&banner_a),
            FrameEncoding::NativeRaw
        ));
        assert!(!cached.matches(&src_a, screen, None, FrameEncoding::NativeRaw));
        assert!(!cached.matches(&src_a, screen, Some(&banner_b), FrameEncoding::NativeRaw));
        assert!(!cached.matches(&src_a, screen, Some(&banner_a), FrameEncoding::Jpeg));
        Ok(())
    }
}
