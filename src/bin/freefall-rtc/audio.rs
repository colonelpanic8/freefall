//! Opus transport. Silence is the default. Capture, playback and recording are opt-in.
#[path = "../../audio_recovery.rs"]
mod recovery;

use std::fs::{File, OpenOptions};
use std::io::{BufReader, BufWriter};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
#[cfg(not(windows))]
use std::process::Stdio;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
};
use std::time::Duration;
#[cfg(not(windows))]
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use opus::{Application, Channels, Decoder, Encoder};
use recovery::BackoffPolicy;
#[cfg(not(windows))]
use recovery::{RetryDecision, RetryState};
use rtc::data_channel::RTCDataChannelState;
use rtc::rtp_transceiver::RTCRtpTransceiverDirection;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use serde::Deserialize;
use serde_json::{Value, json};
#[cfg(not(windows))]
use tokio::io::{AsyncReadExt, AsyncWriteExt};
#[cfg(not(windows))]
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio::time::{self, MissedTickBehavior};
use tokio_util::sync::CancellationToken;
use webrtc::data_channel::DataChannel;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
#[cfg(any(target_os = "linux", windows, test))]
use webrtc::peer_connection::RTCSessionDescription;

use crate::peer::{self, Peer, SampleTrack};
use crate::{log, send};

const SPEC: WavSpec = WavSpec {
    channels: 1,
    sample_rate: 48_000,
    bits_per_sample: 16,
    sample_format: SampleFormat::Int,
};
const PERIOD: Duration = Duration::from_millis(20);
const FRAME: usize = 960;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Options {
    pub report_voice: bool,
    pub mic: bool,
    pub system_audio: bool,
    pub play: bool,
    pub input: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub mic_device: Option<String>,
    pub speaker_device: Option<String>,
}

#[derive(Default)]
pub struct Stats {
    #[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
    report_voice: bool,
    sent: AtomicU64,
    received: AtomicU64,
    outgoing_peak: AtomicU64,
    incoming_peak: AtomicU64,
    rx_samples: AtomicU64,
}

impl Stats {
    pub fn snapshot(&self, done: bool) -> Value {
        json!({"kind":"stats","final":done,"audio_tx":self.sent.load(Relaxed),
            "audio_rx":self.received.load(Relaxed),"tx_peak":self.outgoing_peak.load(Relaxed),
            "rx_peak":self.incoming_peak.load(Relaxed),"rx_samples":self.rx_samples.load(Relaxed)})
    }
}

fn peak(pcm: &[i16]) -> u64 {
    pcm.iter()
        .map(|v| u64::from(v.unsigned_abs()))
        .max()
        .unwrap_or_default()
}

/// Throttled speech-level meter emitting normalized `0.0..=1.0` levels at ~12.5 Hz
/// while suppressing silence, mute, and negligible changes.
struct MicMeter {
    frames_per_emit: usize,
    frames: usize,
    window_max: f32,
    last_emitted: f32,
}

impl MicMeter {
    /// 4 x 20 ms Opus frames = 80 ms (~12.5 Hz).
    const FRAMES_PER_EMIT: usize = 4;
    const MIN_DB: f32 = -50.0;
    const MAX_DB: f32 = -6.0;
    const MIN_DELTA: f32 = 0.03;

    fn new() -> Self {
        Self {
            frames_per_emit: Self::FRAMES_PER_EMIT,
            frames: 0,
            window_max: 0.0,
            last_emitted: 0.0,
        }
    }

    fn normalized_rms(pcm: &[i16]) -> f32 {
        if pcm.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = pcm
            .iter()
            .map(|&s| {
                let v = f64::from(s) / 32768.0;
                v * v
            })
            .sum();
        let rms = (sum_sq / pcm.len() as f64).sqrt() as f32;
        if !rms.is_finite() || rms <= 0.0 {
            return 0.0;
        }
        let db = 20.0 * rms.log10();
        if db <= Self::MIN_DB {
            return 0.0;
        }
        let raw = ((db - Self::MIN_DB) / (Self::MAX_DB - Self::MIN_DB)).clamp(0.0, 1.0);
        (raw * 100.0).round() / 100.0
    }

    fn json_level(level: f32) -> f64 {
        (f64::from(level) * 100.0).round() / 100.0
    }

    fn push(&mut self, pcm: &[i16], muted: bool) -> Option<f32> {
        if muted {
            self.frames = 0;
            self.window_max = 0.0;
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        self.window_max = self.window_max.max(Self::normalized_rms(pcm));
        self.frames += 1;
        if self.frames < self.frames_per_emit {
            return None;
        }
        let emit_level = self.window_max;
        self.frames = 0;
        self.window_max = 0.0;
        if emit_level == 0.0 {
            if self.last_emitted > 0.0 {
                self.last_emitted = 0.0;
                return Some(0.0);
            }
            return None;
        }
        if self.last_emitted == 0.0 || (emit_level - self.last_emitted).abs() >= Self::MIN_DELTA {
            self.last_emitted = emit_level;
            return Some(emit_level);
        }
        None
    }
}

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug)]
enum PulseStream {
    Microphone,
    #[cfg(target_os = "linux")]
    Monitor,
    Playback,
}

#[cfg(not(windows))]
fn resolve_pulse_device(stream: PulseStream, requested: Option<&str>) -> Option<String> {
    use freefall::audio_devices::{
        ResolvedDevice, resolve_linux_input_device, resolve_linux_output_device,
    };

    let resolved = match stream {
        PulseStream::Microphone => resolve_linux_input_device(requested),
        PulseStream::Playback => resolve_linux_output_device(requested),
        #[cfg(target_os = "linux")]
        PulseStream::Monitor => return None,
    };
    match resolved {
        ResolvedDevice::SystemDefault => None,
        ResolvedDevice::Selected(id) => Some(id),
        ResolvedDevice::FallbackToDefault { requested } => {
            let role = match stream {
                PulseStream::Microphone => "microphone",
                PulseStream::Playback => "speaker",
                #[cfg(target_os = "linux")]
                PulseStream::Monitor => "monitor",
            };
            log(format!(
                "[AUDIO] Saved {role} \"{requested}\" unavailable; falling back to system default"
            ));
            None
        }
    }
}

#[cfg(not(windows))]
fn pulse(stream: PulseStream, device: Option<&str>) -> Result<Child> {
    let latency = "--latency-msec=60";
    #[cfg(target_os = "linux")]
    let latency = match (
        stream,
        std::env::var("FREEFALL_MIC_LATENCY_MS").ok().as_deref(),
    ) {
        (PulseStream::Microphone, Some("20")) => "--latency-msec=20",
        (PulseStream::Microphone, Some("30")) => "--latency-msec=30",
        _ => latency,
    };
    let mut command = Command::new("pacat");
    command
        .args([
            "--raw",
            "--format=s16le",
            "--rate=48000",
            "--channels=1",
            latency,
            "--client-name=freefall",
        ])
        .kill_on_drop(true);
    #[cfg(target_os = "linux")]
    let is_monitor = matches!(stream, PulseStream::Monitor);
    #[cfg(not(target_os = "linux"))]
    let is_monitor = false;

    if is_monitor {
        command.arg("--device=@DEFAULT_MONITOR@");
    } else if let Some(dev) = resolve_pulse_device(stream, device) {
        command.arg(format!("--device={dev}"));
    }
    if !matches!(stream, PulseStream::Playback) {
        command
            .arg("--record")
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
    } else {
        command
            .arg("--playback")
            .stdin(Stdio::piped())
            .stdout(Stdio::null());
    }
    command.spawn().context("starting pacat")
}

#[cfg(not(windows))]
fn is_permanent_spawn_error(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io_err| io_err.kind() == std::io::ErrorKind::NotFound)
    })
}

#[cfg(any(windows, test))]
mod pcm {
    use std::collections::VecDeque;

    use anyhow::{Result, bail};
    use tokio::sync::broadcast;

    use super::{FRAME, SPEC};

    // Match PulseCapture's 160 ms (8 * 20 ms) cap so an independent capture clock
    // cannot accumulate latency relative to the 20 ms Opus pacing interval.
    pub const QUEUE_CAPACITY: usize = 8;

    pub struct LinearResampler {
        step: f64,
        pos: f64,
        prev: f32,
        initialized: bool,
    }

    impl LinearResampler {
        pub fn new(in_rate: u32, out_rate: u32) -> Self {
            Self {
                step: f64::from(in_rate.max(1)) / f64::from(out_rate.max(1)),
                pos: 0.0,
                prev: 0.0,
                initialized: false,
            }
        }

        pub fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
            if input.is_empty() {
                return;
            }
            if (self.step - 1.0).abs() < 1e-6 {
                out.extend_from_slice(input);
                return;
            }
            let first = f32::from(input[0]);
            if !self.initialized {
                self.prev = first;
                self.initialized = true;
            }
            let n = input.len() as f64;
            while self.pos < n {
                let idx = self.pos.floor() as isize;
                let frac = (self.pos - idx as f64) as f32;
                let s0 = if idx <= 0 {
                    self.prev
                } else {
                    f32::from(input[(idx - 1) as usize])
                };
                let s1 = f32::from(input[idx.clamp(0, input.len() as isize - 1) as usize]);
                let sample = (s0 + (s1 - s0) * frac).round().clamp(-32768.0, 32767.0) as i16;
                out.push(sample);
                self.pos += self.step;
            }
            self.pos -= n;
            self.prev = f32::from(*input.last().unwrap());
        }
    }

    pub fn mix_interleaved_to_mono_i16<T: Copy>(
        data: &[T],
        channels: usize,
        out: &mut Vec<i16>,
        to_i16: impl Fn(T) -> i16,
    ) {
        out.clear();
        let ch = channels.max(1);
        for frame in data.chunks(ch) {
            let sum: i32 = frame.iter().map(|&s| i32::from(to_i16(s))).sum();
            out.push((sum / frame.len() as i32).clamp(-32768, 32767) as i16);
        }
    }

    pub struct FramePacketizer {
        resampler: LinearResampler,
        resampled: Vec<i16>,
        pending: VecDeque<i16>,
        tx: broadcast::Sender<Result<[i16; FRAME], String>>,
    }

    impl FramePacketizer {
        pub fn new(in_rate: u32, tx: broadcast::Sender<Result<[i16; FRAME], String>>) -> Self {
            Self {
                resampler: LinearResampler::new(in_rate, SPEC.sample_rate),
                resampled: Vec::new(),
                pending: VecDeque::with_capacity(FRAME * 2),
                tx,
            }
        }

        pub fn push_mono(&mut self, mono: &[i16]) {
            self.resampled.clear();
            self.resampler.push(mono, &mut self.resampled);
            self.pending.extend(self.resampled.iter().copied());
            while self.pending.len() >= FRAME {
                let mut frame = [0i16; FRAME];
                for sample in &mut frame {
                    *sample = self.pending.pop_front().unwrap();
                }
                let _ = self.tx.send(Ok(frame));
            }
        }
    }

    pub struct FrameReceiver(broadcast::Receiver<Result<[i16; FRAME], String>>);

    impl FrameReceiver {
        pub fn channel() -> (broadcast::Sender<Result<[i16; FRAME], String>>, Self) {
            let (tx, rx) = broadcast::channel(QUEUE_CAPACITY);
            (tx, Self(rx))
        }

        pub fn frame(&mut self) -> Result<[i16; FRAME]> {
            use broadcast::error::TryRecvError;
            loop {
                match self.0.try_recv() {
                    Ok(frame) => return frame.map_err(anyhow::Error::msg),
                    Err(TryRecvError::Lagged(_)) => continue,
                    // A suspended or silent WASAPI loopback endpoint emits no callbacks until playback starts.
                    Err(TryRecvError::Empty) => return Ok([0; FRAME]),
                    Err(TryRecvError::Closed) => bail!("Audio capture reader stopped"),
                }
            }
        }
    }
}

#[cfg(windows)]
mod wasapi {
    use std::collections::VecDeque;
    use std::sync::{
        Arc, Mutex as StdMutex,
        atomic::{AtomicBool, Ordering},
        mpsc as std_mpsc,
    };
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use anyhow::{Context, Result, anyhow, bail};
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::{FromSample, Sample, SampleFormat, SizedSample, StreamConfig};
    use tokio_util::sync::CancellationToken;

    use super::pcm::{
        FramePacketizer, FrameReceiver, LinearResampler, mix_interleaved_to_mono_i16,
    };
    use super::recovery::{
        ActiveStream, ActivityHeartbeat, ActivityWatchdog, BackoffPolicy, OpenFailure,
        RecoveryAction, SupervisorEvent, SupervisorNotice, classify_cpal_error,
        run_blocking_supervisor,
    };
    use super::{FRAME, SPEC};

    #[derive(Clone, Copy, Debug)]
    pub enum CaptureStream {
        Microphone,
        Loopback,
    }

    impl CaptureStream {
        fn label(self) -> &'static str {
            match self {
                Self::Microphone => "microphone",
                Self::Loopback => "loopback",
            }
        }

        fn thread_name(self) -> &'static str {
            match self {
                Self::Microphone => "wasapi-mic",
                Self::Loopback => "wasapi-loopback",
            }
        }
    }

    fn device_label(device: &cpal::Device) -> String {
        device
            .description()
            .map(|d| d.name().to_owned())
            .unwrap_or_else(|_| "default".into())
    }

    fn open_cpal_failure(context: &str, err: cpal::Error) -> OpenFailure {
        OpenFailure {
            action: classify_cpal_error(&err),
            detail: format!("{context}: {err}"),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn build_capture_stream<T>(
        device: &cpal::Device,
        config: StreamConfig,
        channels: usize,
        packetizer: Arc<StdMutex<FramePacketizer>>,
        heartbeat: ActivityHeartbeat,
        active_sent: Arc<AtomicBool>,
        ctrl_active: std_mpsc::Sender<SupervisorEvent>,
        generation: u64,
        err_fn: impl FnMut(cpal::Error) + Send + 'static,
    ) -> std::result::Result<cpal::Stream, cpal::Error>
    where
        T: SizedSample,
        i16: FromSample<T>,
    {
        let mut mono = Vec::new();
        device.build_input_stream(
            config,
            move |data: &[T], _| {
                heartbeat.mark();
                if !active_sent.load(Ordering::Relaxed) && !active_sent.swap(true, Ordering::AcqRel)
                {
                    let _ = ctrl_active.send(SupervisorEvent::Active { generation });
                }
                mix_interleaved_to_mono_i16(data, channels, &mut mono, i16::from_sample);
                if let Ok(mut guard) = packetizer.lock() {
                    guard.push_mono(&mono);
                }
            },
            err_fn,
            None,
        )
    }

    pub struct Capture {
        rx: FrameReceiver,
        fatal: Arc<StdMutex<Option<String>>>,
        stop: std_mpsc::Sender<SupervisorEvent>,
        cancel_watch: tokio::task::JoinHandle<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Capture {
        pub fn open(
            kind: CaptureStream,
            device_name: Option<String>,
            policy: BackoffPolicy,
            cancel: CancellationToken,
        ) -> Result<Self> {
            let (frame_tx, frame_rx) = FrameReceiver::channel();
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let (ctrl_tx, ctrl_rx) = std_mpsc::channel::<SupervisorEvent>();
            let fatal = Arc::new(StdMutex::new(None::<String>));
            let label = kind.label();

            let stop_tx = ctrl_tx.clone();
            let cancel_tx = ctrl_tx.clone();
            let cancel_watch = tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = cancel_tx.send(SupervisorEvent::Stop);
            });

            let fatal_bg = fatal.clone();
            let thread = thread::Builder::new()
                .name(kind.thread_name().into())
                .spawn(move || {
                    let epoch = Instant::now();
                    let mut ready_tx = Some(ready_tx);

                    let open_stream = |generation: u64| -> Result<ActiveStream<cpal::Stream>, OpenFailure> {
                        let host = cpal::default_host();
                        let (device, supported) = match kind {
                            CaptureStream::Microphone => {
                                let (device, resolved) =
                                    freefall::audio_devices::pick_cpal_input_device(
                                        &host,
                                        device_name.as_deref(),
                                    );
                                if let freefall::audio_devices::ResolvedDevice::FallbackToDefault {
                                    requested,
                                } = &resolved
                                {
                                    crate::log(format!(
                                        "[AUDIO] Saved microphone \"{requested}\" unavailable; falling back to system default"
                                    ));
                                }
                                let device = device.ok_or_else(|| OpenFailure {
                                    action: RecoveryAction::Reconnect,
                                    detail: "No Windows microphone found".into(),
                                })?;
                                let supported = device.default_input_config().map_err(|e| {
                                    open_cpal_failure("Reading Windows microphone config", e)
                                })?;
                                (device, supported)
                            }
                            CaptureStream::Loopback => {
                                let device = host.default_output_device().ok_or_else(|| {
                                    OpenFailure {
                                        action: RecoveryAction::Reconnect,
                                        detail: "No default Windows audio output device found for system audio".into(),
                                    }
                                })?;
                                let supported = device.default_output_config().map_err(|e| {
                                    open_cpal_failure(
                                        "Reading default Windows output config for system audio",
                                        e,
                                    )
                                })?;
                                (device, supported)
                            }
                        };
                        let dev_label = device_label(&device);
                        let channels = usize::from(supported.channels());
                        let in_rate = supported.sample_rate();
                        let sample_format = supported.sample_format();
                        let config: StreamConfig = supported.into();

                        let packetizer = Arc::new(StdMutex::new(FramePacketizer::new(
                            in_rate,
                            frame_tx.clone(),
                        )));
                        let heartbeat = ActivityHeartbeat::new(epoch);
                        let active_sent = Arc::new(AtomicBool::new(false));
                        let ctrl_active = ctrl_tx.clone();
                        let ctrl_err = ctrl_tx.clone();

                        let err_fn = move |err: cpal::Error| {
                            let action = classify_cpal_error(&err);
                            if action == RecoveryAction::Ignore {
                                crate::log(format!(
                                    "[AUDIO] WASAPI {label} notice ({:?}): {err}",
                                    err.kind()
                                ));
                                return;
                            }
                            let _ = ctrl_err.send(SupervisorEvent::StreamError {
                                generation,
                                action,
                                detail: format!("{:?}: {err}", err.kind()),
                            });
                        };

                        let stream = match sample_format {
                            SampleFormat::F32 => build_capture_stream::<f32>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::F64 => build_capture_stream::<f64>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I16 => build_capture_stream::<i16>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::U16 => build_capture_stream::<u16>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I24 => build_capture_stream::<cpal::I24>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I32 => build_capture_stream::<i32>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I64 => build_capture_stream::<i64>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::U8 => build_capture_stream::<u8>(
                                &device,
                                config,
                                channels,
                                packetizer,
                                heartbeat.clone(),
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            other => {
                                return Err(OpenFailure {
                                    action: RecoveryAction::Reconnect,
                                    detail: format!(
                                        "Unsupported WASAPI {label} sample format: {other:?}"
                                    ),
                                });
                            }
                        }
                        .map_err(|e| open_cpal_failure(&format!("Opening Windows {label} stream"), e))?;

                        stream.play().map_err(|e| {
                            open_cpal_failure(&format!("Starting Windows {label} stream"), e)
                        })?;

                        Ok(ActiveStream {
                            stream,
                            label: format!("{dev_label} ({in_rate} Hz, {channels} ch)"),
                            heartbeat,
                        })
                    };

                    let stall_timeout = match kind {
                        CaptureStream::Microphone => ActivityWatchdog::DEFAULT_STALL_TIMEOUT,
                        // Silent desktop audio may pause WASAPI loopback callbacks indefinitely.
                        CaptureStream::Loopback => Duration::from_secs(86_400),
                    };

                    let failed = run_blocking_supervisor(
                        policy,
                        stall_timeout,
                        &ctrl_rx,
                        open_stream,
                        |notice| match notice {
                            SupervisorNotice::Opened { label: dev, recovered } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                if !recovered {
                                    crate::log(format!("[AUDIO] WASAPI {label} opened on {dev}"));
                                }
                            }
                            SupervisorNotice::Active { label: dev, recovered } => {
                                if recovered {
                                    crate::log(format!("[AUDIO] WASAPI {label} recovered on {dev}"));
                                }
                            }
                            SupervisorNotice::Reconnecting {
                                reason,
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                crate::log(format!(
                                    "[AUDIO] WASAPI {label} disconnected ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                            }
                            SupervisorNotice::Failed(msg) => {
                                crate::log(format!("[AUDIO] WASAPI {label} failed: {msg}"));
                                let full = format!("WASAPI {label} failed: {msg}");
                                if let Ok(mut guard) = fatal_bg.lock() {
                                    *guard = Some(full.clone());
                                }
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(anyhow!(full)));
                                }
                            }
                        },
                    );

                    let _ = failed;
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                })
                .with_context(|| format!("Spawning WASAPI {label} thread"))?;

            if let Err(err) = ready_rx
                .recv()
                .with_context(|| format!("WASAPI {label} thread exited unexpectedly"))?
            {
                cancel_watch.abort();
                let _ = stop_tx.send(SupervisorEvent::Stop);
                let _ = thread.join();
                return Err(err);
            }

            Ok(Self {
                rx: frame_rx,
                fatal,
                stop: stop_tx,
                cancel_watch,
                thread: Some(thread),
            })
        }

        pub fn frame(&mut self) -> Result<[i16; FRAME]> {
            if let Some(msg) = self.fatal.lock().ok().and_then(|g| g.clone()) {
                bail!("{msg}");
            }
            self.rx.frame()
        }
    }

    impl Drop for Capture {
        fn drop(&mut self) {
            self.cancel_watch.abort();
            let _ = self.stop.send(SupervisorEvent::Stop);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    struct PlaybackBuffer {
        queue: VecDeque<i16>,
        resampler: LinearResampler,
        channels: usize,
        max_samples: usize,
    }

    impl PlaybackBuffer {
        fn new(out_rate: u32, channels: usize) -> Self {
            let channels = channels.max(1);
            Self {
                queue: VecDeque::new(),
                resampler: LinearResampler::new(SPEC.sample_rate, out_rate),
                channels,
                max_samples: (out_rate as usize * channels / 2).max(FRAME * channels),
            }
        }

        fn reconfigure(&mut self, out_rate: u32, channels: usize) {
            let channels = channels.max(1);
            self.queue.clear();
            self.resampler = LinearResampler::new(SPEC.sample_rate, out_rate);
            self.channels = channels;
            self.max_samples = (out_rate as usize * channels / 2).max(FRAME * channels);
        }

        fn push_mono(&mut self, pcm: &[i16]) {
            let mut resampled = Vec::with_capacity(pcm.len() + 16);
            self.resampler.push(pcm, &mut resampled);
            for sample in resampled {
                for _ in 0..self.channels {
                    if self.queue.len() >= self.max_samples {
                        self.queue.pop_front();
                    }
                    self.queue.push_back(sample);
                }
            }
        }
    }

    pub struct Speaker {
        buffer: Arc<StdMutex<PlaybackBuffer>>,
        fatal: Arc<StdMutex<Option<String>>>,
        stop: std_mpsc::Sender<SupervisorEvent>,
        cancel_watch: tokio::task::JoinHandle<()>,
        thread: Option<JoinHandle<()>>,
    }

    impl Speaker {
        pub fn open(
            device_name: Option<String>,
            policy: BackoffPolicy,
            cancel: CancellationToken,
        ) -> Result<Self> {
            let buffer = Arc::new(StdMutex::new(PlaybackBuffer::new(SPEC.sample_rate, 1)));
            let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<()>>(1);
            let (ctrl_tx, ctrl_rx) = std_mpsc::channel::<SupervisorEvent>();
            let fatal = Arc::new(StdMutex::new(None::<String>));

            let stop_tx = ctrl_tx.clone();
            let cancel_tx = ctrl_tx.clone();
            let cancel_watch = tokio::spawn(async move {
                cancel.cancelled().await;
                let _ = cancel_tx.send(SupervisorEvent::Stop);
            });

            let buffer_bg = buffer.clone();
            let fatal_bg = fatal.clone();
            let thread = thread::Builder::new()
                .name("wasapi-speaker".into())
                .spawn(move || {
                    let epoch = Instant::now();
                    let mut ready_tx = Some(ready_tx);

                    let open_stream = |generation: u64| -> Result<ActiveStream<cpal::Stream>, OpenFailure> {
                        let host = cpal::default_host();
                        let (device, resolved) = freefall::audio_devices::pick_cpal_output_device(
                            &host,
                            device_name.as_deref(),
                        );
                        if let freefall::audio_devices::ResolvedDevice::FallbackToDefault {
                            requested,
                        } = &resolved
                        {
                            crate::log(format!(
                                "[AUDIO] Saved speaker \"{requested}\" unavailable; falling back to system default"
                            ));
                        }
                        let device = device.ok_or_else(|| OpenFailure {
                            action: RecoveryAction::Reconnect,
                            detail: "No Windows audio output device found".into(),
                        })?;
                        let label = device_label(&device);
                        let supported = device
                            .default_output_config()
                            .map_err(|e| open_cpal_failure("Reading default Windows speaker config", e))?;
                        let channels = usize::from(supported.channels());
                        let out_rate = supported.sample_rate();
                        let sample_format = supported.sample_format();
                        let config: StreamConfig = supported.into();

                        if let Ok(mut guard) = buffer_bg.lock() {
                            guard.reconfigure(out_rate, channels);
                        }

                        let heartbeat = ActivityHeartbeat::new(epoch);
                        let hb_cb = heartbeat.clone();
                        let active_sent = Arc::new(AtomicBool::new(false));
                        let ctrl_active = ctrl_tx.clone();
                        let ctrl_err = ctrl_tx.clone();

                        let err_fn = move |err: cpal::Error| {
                            let action = classify_cpal_error(&err);
                            if action == RecoveryAction::Ignore {
                                crate::log(format!(
                                    "[AUDIO] WASAPI speaker notice ({:?}): {err}",
                                    err.kind()
                                ));
                                return;
                            }
                            let _ = ctrl_err.send(SupervisorEvent::StreamError {
                                generation,
                                action,
                                detail: format!("{:?}: {err}", err.kind()),
                            });
                        };

                        fn fill_output<T>(
                            out: &mut [T],
                            buffer: &StdMutex<PlaybackBuffer>,
                            heartbeat: &ActivityHeartbeat,
                            active_sent: &AtomicBool,
                            ctrl_active: &std_mpsc::Sender<SupervisorEvent>,
                            generation: u64,
                        ) where
                            T: Sample + FromSample<i16>,
                        {
                            heartbeat.mark();
                            if !active_sent.load(Ordering::Relaxed)
                                && !active_sent.swap(true, Ordering::AcqRel)
                            {
                                let _ = ctrl_active.send(SupervisorEvent::Active { generation });
                            }
                            let mut guard = buffer.lock().ok();
                            for slot in out.iter_mut() {
                                let sample = guard
                                    .as_mut()
                                    .and_then(|b| b.queue.pop_front())
                                    .unwrap_or(0);
                                *slot = T::from_sample(sample);
                            }
                        }

                        #[allow(clippy::too_many_arguments)]
                        fn build_output<T>(
                            device: &cpal::Device,
                            config: StreamConfig,
                            buffer: Arc<StdMutex<PlaybackBuffer>>,
                            heartbeat: ActivityHeartbeat,
                            active_sent: Arc<AtomicBool>,
                            ctrl_active: std_mpsc::Sender<SupervisorEvent>,
                            generation: u64,
                            err_fn: impl FnMut(cpal::Error) + Send + 'static,
                        ) -> std::result::Result<cpal::Stream, cpal::Error>
                        where
                            T: SizedSample + FromSample<i16>,
                        {
                            device.build_output_stream(
                                config,
                                move |data: &mut [T], _| {
                                    fill_output(
                                        data,
                                        &buffer,
                                        &heartbeat,
                                        &active_sent,
                                        &ctrl_active,
                                        generation,
                                    );
                                },
                                err_fn,
                                None,
                            )
                        }

                        let stream = match sample_format {
                            SampleFormat::F32 => build_output::<f32>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::F64 => build_output::<f64>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I16 => build_output::<i16>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::U16 => build_output::<u16>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I24 => build_output::<cpal::I24>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I32 => build_output::<i32>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::I64 => build_output::<i64>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            SampleFormat::U8 => build_output::<u8>(
                                &device,
                                config,
                                buffer_bg.clone(),
                                hb_cb,
                                active_sent,
                                ctrl_active,
                                generation,
                                err_fn,
                            ),
                            other => {
                                return Err(OpenFailure {
                                    action: RecoveryAction::Reconnect,
                                    detail: format!(
                                        "Unsupported WASAPI output sample format: {other:?}"
                                    ),
                                });
                            }
                        }
                        .map_err(|e| open_cpal_failure("Opening Windows speaker stream", e))?;

                        stream
                            .play()
                            .map_err(|e| open_cpal_failure("Starting Windows speaker stream", e))?;

                        Ok(ActiveStream {
                            stream,
                            label: format!("{label} ({out_rate} Hz, {channels} ch)"),
                            heartbeat,
                        })
                    };

                    let failed = run_blocking_supervisor(
                        policy,
                        ActivityWatchdog::DEFAULT_STALL_TIMEOUT,
                        &ctrl_rx,
                        open_stream,
                        |notice| match notice {
                            SupervisorNotice::Opened { label, recovered } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                if !recovered {
                                    crate::log(format!(
                                        "[AUDIO] WASAPI speaker opened on {label}"
                                    ));
                                }
                            }
                            SupervisorNotice::Active { label, recovered } => {
                                if recovered {
                                    crate::log(format!(
                                        "[AUDIO] WASAPI speaker recovered on {label}"
                                    ));
                                }
                            }
                            SupervisorNotice::Reconnecting {
                                reason,
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Ok(()));
                                }
                                crate::log(format!(
                                    "[AUDIO] WASAPI speaker disconnected ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                            }
                            SupervisorNotice::Failed(msg) => {
                                crate::log(format!("[AUDIO] WASAPI speaker failed: {msg}"));
                                let full = format!("WASAPI speaker failed: {msg}");
                                if let Ok(mut guard) = fatal_bg.lock() {
                                    *guard = Some(full.clone());
                                }
                                if let Some(tx) = ready_tx.take() {
                                    let _ = tx.send(Err(anyhow!(full)));
                                }
                            }
                        },
                    );

                    let _ = failed;
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(Ok(()));
                    }
                })
                .context("Spawning WASAPI speaker thread")?;

            if let Err(err) = ready_rx
                .recv()
                .context("WASAPI speaker thread exited unexpectedly")?
            {
                cancel_watch.abort();
                let _ = stop_tx.send(SupervisorEvent::Stop);
                let _ = thread.join();
                return Err(err);
            }

            Ok(Self {
                buffer,
                fatal,
                stop: stop_tx,
                cancel_watch,
                thread: Some(thread),
            })
        }

        pub fn write(&mut self, pcm: &[i16]) -> Result<()> {
            if let Some(msg) = self.fatal.lock().ok().and_then(|g| g.clone()) {
                bail!("{msg}");
            }
            if let Ok(mut buffer) = self.buffer.lock() {
                buffer.push_mono(pcm);
            }
            Ok(())
        }
    }

    impl Drop for Speaker {
        fn drop(&mut self) {
            self.cancel_watch.abort();
            let _ = self.stop.send(SupervisorEvent::Stop);
            if let Some(handle) = self.thread.take() {
                let _ = handle.join();
            }
        }
    }

    #[cfg(test)]
    #[tokio::test]
    #[ignore = "requires a Windows audio output device, sends silence only"]
    async fn windows_speaker_smoke() -> Result<()> {
        let cancel = CancellationToken::new();
        let policy = BackoffPolicy {
            max_retries: 0,
            ..BackoffPolicy::RTC
        };
        let mut speaker = Speaker::open(None, policy, cancel.clone())?;
        speaker.write(&[0; FRAME * 5])?;
        // Opening can succeed while reconnecting. Require actual playback callbacks.
        tokio::time::timeout(Duration::from_secs(3), async {
            while !speaker.buffer.lock().unwrap().queue.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .context("WASAPI did not consume queued silence")?;
        cancel.cancel();
        Ok(())
    }
}

#[cfg(not(windows))]
struct PulseCapture(tokio::sync::broadcast::Receiver<Result<[i16; FRAME], String>>);

#[cfg(not(windows))]
impl PulseCapture {
    fn start(
        stream: PulseStream,
        device: Option<String>,
        policy: BackoffPolicy,
        cancel: CancellationToken,
        readers: &mut JoinSet<()>,
    ) -> Result<Self> {
        let (initial_child, initial_err) = match pulse(stream, device.as_deref()) {
            Ok(child) => (Some(child), None),
            Err(err) if is_permanent_spawn_error(&err) => {
                return Err(err).with_context(|| format!("Opening {stream:?}"));
            }
            Err(err) => (None, Some(err)),
        };

        // Pulse sources have independent clocks. Keep up to 160 ms per source
        // and drop the oldest frames when capture runs ahead of the Opus clock.
        let (tx, rx) = tokio::sync::broadcast::channel(8);
        readers.spawn(async move {
            #[cfg(target_os = "linux")]
            let allow_idle_stability = matches!(stream, PulseStream::Monitor);
            #[cfg(not(target_os = "linux"))]
            let allow_idle_stability = false;

            let mut retry = RetryState::new(policy).with_idle_stability(allow_idle_stability);
            let mut recovering = false;
            let mut pending_child = initial_child;
            let mut pending_err = initial_err;
            let mut raw = [0; FRAME * 2];

            loop {
                if cancel.is_cancelled() || tx.receiver_count() == 0 {
                    break;
                }

                let child = if let Some(err) = pending_err.take() {
                    Err(err)
                } else if let Some(child) = pending_child.take() {
                    Ok(child)
                } else {
                    pulse(stream, device.as_deref())
                };

                let mut child = match child {
                    Ok(child) => child,
                    Err(err) => {
                        if is_permanent_spawn_error(&err) {
                            let _ = tx.send(Err(format!(
                                "pacat {stream:?} capture unavailable: {err:#}"
                            )));
                            break;
                        }
                        match retry.on_failure(Instant::now()) {
                            RetryDecision::Retry {
                                attempt,
                                max_retries,
                                delay,
                            } => {
                                recovering = true;
                                log(format!(
                                    "[AUDIO] pacat {stream:?} open failed ({err:#}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                                    delay.as_millis()
                                ));
                                tokio::select! {
                                    biased;
                                    _ = cancel.cancelled() => break,
                                    _ = time::sleep(delay) => {}
                                }
                                continue;
                            }
                            RetryDecision::Exhausted { attempts } => {
                                log(format!(
                                    "[AUDIO] pacat {stream:?} capture recovery exhausted after {attempts} attempts: {err:#}"
                                ));
                                let _ = tx.send(Err(format!(
                                    "pacat {stream:?} capture stopped after {attempts} reconnect attempts: {err:#}"
                                )));
                                break;
                            }
                        }
                    }
                };

                let Some(mut stdout) = child.stdout.take() else {
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    let _ = tx.send(Err(format!(
                        "pacat {stream:?} capture stopped: missing stdout pipe"
                    )));
                    break;
                };

                retry.mark_connected(Instant::now());

                let read_err = loop {
                    let read_res = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {
                            drop(stdout);
                            let _ = child.kill().await;
                            let _ = child.wait().await;
                            return;
                        }
                        res = stdout.read_exact(&mut raw) => res,
                    };
                    match read_res {
                        Ok(_) => {
                            retry.mark_activity(Instant::now());
                            if recovering {
                                recovering = false;
                                log(format!("[AUDIO] pacat {stream:?} capture recovered"));
                            }
                            let mut pcm = [0; FRAME];
                            for (sample, pair) in pcm.iter_mut().zip(raw.as_chunks::<2>().0) {
                                *sample = i16::from_le_bytes(*pair);
                            }
                            if tx.send(Ok(pcm)).is_err() {
                                drop(stdout);
                                let _ = child.kill().await;
                                let _ = child.wait().await;
                                return;
                            }
                        }
                        Err(e) => break e,
                    }
                };

                drop(stdout);
                let _ = child.kill().await;
                let _ = child.wait().await;

                if cancel.is_cancelled() || tx.receiver_count() == 0 {
                    break;
                }

                match retry.on_failure(Instant::now()) {
                    RetryDecision::Retry {
                        attempt,
                        max_retries,
                        delay,
                    } => {
                        recovering = true;
                        log(format!(
                            "[AUDIO] pacat {stream:?} capture stopped ({read_err}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                            delay.as_millis()
                        ));
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => break,
                            _ = time::sleep(delay) => {}
                        }
                    }
                    RetryDecision::Exhausted { attempts } => {
                        log(format!(
                            "[AUDIO] pacat {stream:?} capture recovery exhausted after {attempts} attempts: {read_err}"
                        ));
                        let _ = tx.send(Err(format!(
                            "pacat {stream:?} capture stopped after {attempts} reconnect attempts: {read_err}"
                        )));
                        break;
                    }
                }
            }
        });
        Ok(Self(rx))
    }

    fn frame(&mut self) -> Result<[i16; FRAME]> {
        use tokio::sync::broadcast::error::TryRecvError;
        loop {
            match self.0.try_recv() {
                Ok(frame) => return frame.map_err(anyhow::Error::msg),
                Err(TryRecvError::Lagged(_)) => continue,
                // A suspended output monitor or a stream in reconnect backoff emits silence.
                Err(TryRecvError::Empty) => return Ok([0; FRAME]),
                Err(TryRecvError::Closed) => bail!("Audio capture reader stopped"),
            }
        }
    }
}

#[cfg(any(target_os = "linux", windows))]
#[derive(Default)]
struct SpeechDetector {
    detector: earshot::Detector,
    activity: VoiceActivity,
    samples: Vec<i16>,
}

#[cfg(any(target_os = "linux", windows))]
impl SpeechDetector {
    fn detect(&mut self, pcm: &[i16], report: bool) -> bool {
        // The detector takes 16 ms at 16 kHz. Keep the remainder between 20 ms Opus frames.
        self.samples.extend(
            pcm.as_chunks::<3>()
                .0
                .iter()
                .map(|&[a, b, c]| ((i32::from(a) + i32::from(b) + i32::from(c)) / 3) as i16),
        );
        let mut speech = false;
        while self.samples.len() >= earshot::FRAME_SIZE {
            let voiced = self
                .detector
                .predict(&self.samples[..earshot::FRAME_SIZE])
                .is_voice();
            speech |= voiced;
            if self.activity.push(report && voiced) {
                send(json!({"kind":"voice_activity"}));
            }
            self.samples.drain(..earshot::FRAME_SIZE);
        }
        speech
    }
}

// Require four consecutive 16 ms voiced frames. Only notify the parent
// process once every 400 ms during continuous speech.
#[cfg(any(target_os = "linux", windows))]
#[derive(Default)]
struct VoiceActivity {
    voiced: u8,
    cooldown: u8,
}

#[cfg(any(target_os = "linux", windows))]
impl VoiceActivity {
    fn push(&mut self, voiced: bool) -> bool {
        self.cooldown = self.cooldown.saturating_sub(1);
        self.voiced = if voiced {
            self.voiced.saturating_add(1)
        } else {
            0
        };
        if self.voiced >= 4 && self.cooldown == 0 {
            self.cooldown = 25;
            return true;
        }
        false
    }
}

#[cfg(any(target_os = "linux", windows))]
#[derive(Default)]
struct MicPriority {
    voice: SpeechDetector,
    preroll: std::collections::VecDeque<[i16; FRAME]>,
    hold: usize,
}

#[cfg(any(target_os = "linux", windows))]
impl MicPriority {
    // Each outgoing packet spans 20 ms. Delay only the microphone to preserve
    // the first syllable and hold it through brief pauses between words.
    const PREROLL_FRAMES: usize = 5;
    const HOLD_FRAMES: usize = 20;

    fn select(&mut self, mic: [i16; FRAME], desktop: [i16; FRAME], report: bool) -> [i16; FRAME] {
        let speech = self.voice.detect(&mic, report);
        self.route(speech, mic, desktop)
    }

    fn route(&mut self, speech: bool, mic: [i16; FRAME], desktop: [i16; FRAME]) -> [i16; FRAME] {
        self.preroll.push_back(mic);
        let delayed = if self.preroll.len() > Self::PREROLL_FRAMES {
            self.preroll.pop_front().unwrap()
        } else {
            [0; FRAME]
        };
        if speech {
            self.hold = Self::HOLD_FRAMES;
            delayed
        } else if self.hold > 0 {
            self.hold -= 1;
            delayed
        } else {
            desktop
        }
    }
}

enum Source {
    Silent,
    Wav(WavReader<BufReader<File>>),
    Mic,
    #[cfg(any(target_os = "linux", windows))]
    Monitor,
    #[cfg(any(target_os = "linux", windows))]
    MicPriority,
}

impl Source {
    fn open(options: &Options) -> Result<Vec<Self>> {
        if let Some(path) = &options.input {
            ensure!(
                !options.mic && !options.system_audio,
                "WAV input cannot be mixed with live audio"
            );
            let reader = WavReader::open(path)?;
            ensure!(
                reader.spec() == SPEC && reader.len() > 0,
                "expected nonempty 48 kHz mono 16-bit PCM WAV"
            );
            return Ok(vec![Self::Wav(reader)]);
        }
        ensure!(
            !options.system_audio || cfg!(any(target_os = "linux", windows)),
            "System audio requires Linux or Windows"
        );
        let mut sources = Vec::new();
        if options.mic {
            sources.push(Self::Mic);
        }
        #[cfg(any(target_os = "linux", windows))]
        if options.system_audio {
            sources.push(Self::Monitor);
        }
        if sources.is_empty() {
            sources.push(Self::Silent);
        }
        Ok(sources)
    }

    async fn transmit(
        self,
        track: Arc<SampleTrack>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        mic_device: Option<String>,
        cancel: CancellationToken,
    ) -> Result<()> {
        self.transmit_with_policy(
            track,
            stats,
            mic_muted,
            mic_device,
            cancel,
            BackoffPolicy::RTC,
        )
        .await
    }

    async fn transmit_with_policy(
        mut self,
        track: Arc<SampleTrack>,
        stats: Arc<Stats>,
        mic_muted: Arc<AtomicBool>,
        mic_device: Option<String>,
        cancel: CancellationToken,
        policy: BackoffPolicy,
    ) -> Result<()> {
        #[cfg(not(windows))]
        let mut readers = JoinSet::new();
        #[cfg(not(windows))]
        let mut input = match self {
            Self::Mic => Some(PulseCapture::start(
                PulseStream::Microphone,
                mic_device.clone(),
                policy,
                cancel.clone(),
                &mut readers,
            )?),
            #[cfg(target_os = "linux")]
            Self::Monitor => Some(PulseCapture::start(
                PulseStream::Monitor,
                None,
                policy,
                cancel.clone(),
                &mut readers,
            )?),
            #[cfg(target_os = "linux")]
            Self::MicPriority => Some(PulseCapture::start(
                PulseStream::Microphone,
                mic_device,
                policy,
                cancel.clone(),
                &mut readers,
            )?),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        let mut priority = if matches!(self, Self::MicPriority) {
            Some((
                PulseCapture::start(
                    PulseStream::Monitor,
                    None,
                    policy,
                    cancel.clone(),
                    &mut readers,
                )?,
                MicPriority::default(),
            ))
        } else {
            None
        };
        #[cfg(windows)]
        let mut input = match self {
            Self::Mic | Self::MicPriority => Some(wasapi::Capture::open(
                wasapi::CaptureStream::Microphone,
                mic_device,
                policy,
                cancel.clone(),
            )?),
            Self::Monitor => Some(wasapi::Capture::open(
                wasapi::CaptureStream::Loopback,
                None,
                policy,
                cancel.clone(),
            )?),
            _ => None,
        };
        #[cfg(windows)]
        let mut priority = if matches!(self, Self::MicPriority) {
            Some((
                wasapi::Capture::open(
                    wasapi::CaptureStream::Loopback,
                    None,
                    policy,
                    cancel.clone(),
                )?,
                MicPriority::default(),
            ))
        } else {
            None
        };
        let mut codec = Encoder::new(48_000, Channels::Mono, Application::Voip)?;
        let mut clock = time::interval(PERIOD);
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut pcm = [0i16; FRAME];
        #[cfg(any(target_os = "linux", windows))]
        let mic_source = matches!(self, Self::Mic | Self::MicPriority);
        #[cfg(not(any(target_os = "linux", windows)))]
        let mic_source = matches!(self, Self::Mic);
        let mut mic_meter = MicMeter::new();
        // MicPriority already runs the detector before mixing in desktop audio.
        #[cfg(any(target_os = "linux", windows))]
        let mut voice =
            (matches!(self, Self::Mic) && stats.report_voice).then(Box::<SpeechDetector>::default);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = clock.tick() => {}
            }
            let muted = mic_source && mic_muted.load(Relaxed);
            match &mut self {
                Self::Wav(file) => {
                    pcm.fill(0);
                    let mut samples = file.samples::<i16>();
                    for sample in &mut pcm {
                        let Some(value) = samples.next() else { break };
                        *sample = value?;
                    }
                    if samples.len() == 0 {
                        self = Self::Silent;
                        log("[AUDIO] Input WAV complete");
                    }
                }
                Self::Silent => pcm.fill(0),
                _ => {
                    let capture = input.as_mut().context("Missing audio capture stream")?;
                    pcm = capture.frame()?;
                    if muted {
                        pcm.fill(0);
                    }
                    if mic_source && let Some(level) = mic_meter.push(&pcm, muted) {
                        send(json!({"kind":"mic_level","level":MicMeter::json_level(level)}));
                    }
                    #[cfg(any(target_os = "linux", windows))]
                    if let Some((monitor, selector)) = &mut priority {
                        pcm = selector.select(pcm, monitor.frame()?, stats.report_voice && !muted);
                    } else if let Some(voice) = &mut voice {
                        voice.detect(&pcm, !muted);
                    }
                }
            }
            let data = Bytes::from(codec.encode_vec(&pcm, 4000)?);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = track.write(data, PERIOD) => res?,
            }
            stats.outgoing_peak.fetch_max(peak(&pcm), Relaxed);
            let count = stats.sent.fetch_add(1, Relaxed) + 1;
            if count == 50 || count.is_multiple_of(250) {
                send(stats.snapshot(false));
            }
        }
        #[cfg(not(windows))]
        readers.shutdown().await;
        Ok(())
    }
}

#[cfg(not(windows))]
struct PulseSpeaker {
    device: Option<String>,
    child: Option<Child>,
    retry: RetryState,
    next_retry_at: Option<Instant>,
    recovering: bool,
    writes_since_open: usize,
    cancel: CancellationToken,
}

#[cfg(not(windows))]
impl PulseSpeaker {
    fn new(device: Option<String>, policy: BackoffPolicy, cancel: CancellationToken) -> Self {
        Self {
            device,
            child: None,
            retry: RetryState::new(policy),
            next_retry_at: None,
            recovering: false,
            writes_since_open: 0,
            cancel,
        }
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Ok(());
        }
        let now = Instant::now();
        if self.next_retry_at.is_some_and(|at| now < at) {
            return Ok(());
        }

        if self.child.is_none() {
            match pulse(PulseStream::Playback, self.device.as_deref()) {
                Ok(child) => {
                    self.child = Some(child);
                    self.next_retry_at = None;
                    self.writes_since_open = 0;
                    self.retry.mark_connected(now);
                }
                Err(err) if is_permanent_spawn_error(&err) => return Err(err),
                Err(err) => return self.handle_failure(now, format!("{err:#}")),
            }
        }

        if let Some(child) = self.child.as_mut()
            && let Ok(Some(status)) = child.try_wait()
        {
            self.drop_child().await;
            return self.handle_failure(
                Instant::now(),
                format!("pacat playback exited with {status}"),
            );
        }

        let Some(output) = self.child.as_mut().and_then(|c| c.stdin.as_mut()) else {
            self.drop_child().await;
            return self.handle_failure(Instant::now(), "speaker pipe closed".into());
        };
        let bytes: Vec<_> = pcm.iter().flat_map(|s| s.to_le_bytes()).collect();
        let write_res = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => return Ok(()),
            res = time::timeout(Duration::from_secs(1), output.write_all(&bytes)) => res,
        };
        match write_res {
            Ok(Ok(())) => {
                self.writes_since_open = self.writes_since_open.saturating_add(1);
                if self.writes_since_open >= 3 {
                    self.retry.mark_activity(Instant::now());
                    if self.recovering {
                        self.recovering = false;
                        log("[AUDIO] pacat Playback recovered");
                    }
                }
                Ok(())
            }
            Ok(Err(e)) => {
                self.drop_child().await;
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                self.handle_failure(Instant::now(), e.to_string())
            }
            Err(_) => {
                self.drop_child().await;
                if self.cancel.is_cancelled() {
                    return Ok(());
                }
                self.handle_failure(Instant::now(), "playback write timed out".into())
            }
        }
    }

    async fn drop_child(&mut self) {
        if let Some(mut child) = self.child.take() {
            drop(child.stdin.take());
            let _ = child.start_kill();
            let _ = time::timeout(Duration::from_millis(100), child.wait()).await;
        }
    }

    fn handle_failure(&mut self, now: Instant, reason: String) -> Result<()> {
        match self.retry.on_failure(now) {
            RetryDecision::Retry {
                attempt,
                max_retries,
                delay,
            } => {
                self.recovering = true;
                self.next_retry_at = Some(now + delay);
                log(format!(
                    "[AUDIO] pacat Playback failed ({reason}); reconnecting in {} ms (attempt {attempt}/{max_retries})",
                    delay.as_millis()
                ));
                Ok(())
            }
            RetryDecision::Exhausted { attempts } => {
                log(format!(
                    "[AUDIO] pacat Playback recovery exhausted after {attempts} attempts: {reason}"
                ));
                bail!("Audio playback failed after {attempts} reconnect attempts: {reason}")
            }
        }
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(mut speaker) = self.child.take() {
            drop(speaker.stdin.take());
            if let Ok(result) = time::timeout(Duration::from_millis(750), speaker.wait()).await
                && !result?.success()
                && !self.recovering
            {
                bail!("audio playback failed");
            }
        }
        Ok(())
    }
}

struct Sink {
    play: bool,
    speaker_device: Option<String>,
    cancel: CancellationToken,
    policy: BackoffPolicy,
    #[cfg(not(windows))]
    speaker: Option<PulseSpeaker>,
    #[cfg(windows)]
    speaker: Option<wasapi::Speaker>,
    file: Option<WavWriter<BufWriter<File>>>,
}

impl Sink {
    fn open(options: &Options, cancel: CancellationToken) -> Result<Self> {
        Self::open_with_policy(options, cancel, BackoffPolicy::RTC)
    }

    fn open_with_policy(
        options: &Options,
        cancel: CancellationToken,
        policy: BackoffPolicy,
    ) -> Result<Self> {
        let file = if let Some(path) = &options.output {
            let mut open = OpenOptions::new();
            open.write(true).create_new(true);
            #[cfg(unix)]
            open.mode(0o600);
            let output = open.open(path).context("create a new audio output file")?;
            Some(WavWriter::new(BufWriter::new(output), SPEC)?)
        } else {
            None
        };
        Ok(Self {
            play: options.play,
            speaker_device: options.speaker_device.clone(),
            cancel,
            policy,
            speaker: None,
            file,
        })
    }

    async fn write(&mut self, pcm: &[i16]) -> Result<()> {
        if let Some(file) = &mut self.file {
            for sample in pcm {
                file.write_sample(*sample)?;
            }
        }
        if self.play && !self.cancel.is_cancelled() {
            #[cfg(not(windows))]
            {
                let speaker = self.speaker.get_or_insert_with(|| {
                    PulseSpeaker::new(
                        self.speaker_device.clone(),
                        self.policy,
                        self.cancel.clone(),
                    )
                });
                speaker.write(pcm).await?;
            }
            #[cfg(windows)]
            {
                if self.speaker.is_none() {
                    self.speaker = Some(wasapi::Speaker::open(
                        self.speaker_device.clone(),
                        self.policy,
                        self.cancel.clone(),
                    )?);
                }
                if let Some(speaker) = &mut self.speaker {
                    speaker.write(pcm)?;
                }
            }
        }
        Ok(())
    }

    async fn finish(&mut self) -> Result<()> {
        if let Some(file) = self.file.take() {
            file.finalize()?;
        }
        #[cfg(not(windows))]
        if let Some(mut speaker) = self.speaker.take() {
            speaker.finish().await?;
        }
        #[cfg(windows)]
        {
            self.speaker.take();
        }
        Ok(())
    }
}

pub struct Audio {
    sources: Vec<Source>,
    mic_device: Option<String>,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Stats>,
    mic_muted: Arc<AtomicBool>,
    cancel: CancellationToken,
    tx: JoinSet<()>,
}

async fn receive_track(
    track: Arc<dyn TrackRemote>,
    sink: Arc<Mutex<Sink>>,
    stats: Arc<Stats>,
    cancel: CancellationToken,
) {
    let result: Result<()> = async {
        let mut decoder = Decoder::new(48000, Channels::Mono)?;
        let mut pcm = [0i16; 5760];
        #[cfg(any(target_os = "linux", windows))]
        let mut voice = stats.report_voice.then(Box::<SpeechDetector>::default);
        loop {
            let packet = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                event = track.poll() => match event {
                    Some(TrackRemoteEvent::OnRtpPacket(packet)) => packet,
                    Some(TrackRemoteEvent::OnEnded) | None => break,
                    Some(_) => continue,
                },
            };
            stats.received.fetch_add(1, Relaxed);
            let samples = decoder.decode(&packet.payload, &mut pcm, false)?;
            #[cfg(any(target_os = "linux", windows))]
            if let Some(voice) = &mut voice {
                voice.detect(&pcm[..samples], true);
            }
            stats
                .incoming_peak
                .fetch_max(peak(&pcm[..samples]), Relaxed);
            stats.rx_samples.fetch_add(samples as u64, Relaxed);
            sink.lock().await.write(&pcm[..samples]).await?;
        }
        Ok(())
    }
    .await;
    if let Err(e) = result
        && !cancel.is_cancelled()
    {
        send(json!({"kind":"fatal","message":format!("Audio receive failed: {e:#}")}));
    }
}

impl Audio {
    pub fn open(options: &Options) -> Result<Self> {
        let cancel = CancellationToken::new();
        Ok(Self {
            sources: Source::open(options)?,
            mic_device: options.mic_device.clone(),
            sink: Arc::new(Mutex::new(Sink::open(options, cancel.clone())?)),
            stats: Arc::new(Stats {
                report_voice: options.report_voice,
                ..Default::default()
            }),
            mic_muted: Arc::default(),
            cancel,
            tx: JoinSet::new(),
        })
    }

    pub fn set_mic(&self, enabled: bool) {
        if self.mic_muted.swap(!enabled, Relaxed) == enabled {
            log(if enabled {
                "[AUDIO] Microphone unmuted"
            } else {
                "[AUDIO] Microphone muted"
            });
        }
    }

    pub fn receive(&self, mut tracks: mpsc::UnboundedReceiver<Arc<dyn TrackRemote>>) {
        let sink = self.sink.clone();
        let stats = self.stats.clone();
        let cancel = self.cancel.clone();
        tokio::spawn(async move {
            while let Some(track) = tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                track = tracks.recv() => track,
            } {
                if track.kind().await != RtpCodecKind::Audio {
                    continue;
                }
                tokio::spawn(receive_track(
                    track,
                    sink.clone(),
                    stats.clone(),
                    cancel.clone(),
                ));
            }
        });
    }

    pub async fn add_tracks(&self, pc: &Peer) -> Result<Vec<Arc<SampleTrack>>> {
        let mut tracks = vec![
            SampleTrack::add(
                pc,
                peer::opus(),
                "audio",
                RTCRtpTransceiverDirection::Sendrecv,
            )
            .await?,
        ];
        if self.sources.len() == 2 {
            tracks.push(
                SampleTrack::add(
                    pc,
                    peer::opus(),
                    "system-audio",
                    RTCRtpTransceiverDirection::Sendonly,
                )
                .await?,
            );
        }
        Ok(tracks)
    }

    #[cfg(any(target_os = "linux", windows))]
    pub fn negotiate(
        &mut self,
        mut tracks: Vec<Arc<SampleTrack>>,
        answer: &RTCSessionDescription,
    ) -> Result<Vec<Arc<SampleTrack>>> {
        if tracks.len() == 2 || matches!(self.sources.as_slice(), [Source::Monitor]) {
            let sdp = answer.unmarshal()?;
            let directions = ["sendrecv", "recvonly", "sendonly", "inactive"];
            let session_direction = directions.iter().find(|d| sdp.has_attribute(d));
            let accepted: Vec<_> = sdp
                .media_descriptions
                .iter()
                .filter(|m| m.media_name.media == "audio")
                .take(tracks.len())
                .enumerate()
                .filter(|(_, m)| {
                    let direction = directions
                        .iter()
                        .find(|d| m.has_attribute(d))
                        .or(session_direction)
                        .copied()
                        .unwrap_or("sendrecv");
                    m.media_name.port.value != 0 && matches!(direction, "sendrecv" | "recvonly")
                })
                .map(|(index, _)| index)
                .collect();
            match accepted.as_slice() {
                [] => bail!("Server declined all offered audio inputs"),
                [_] if tracks.len() == 1 => return Ok(tracks),
                [index] => {
                    log("[AUDIO] One track accepted. Speech takes priority over system audio.");
                    self.sources = vec![Source::MicPriority];
                    return Ok(vec![tracks.remove(*index)]);
                }
                _ => log("[AUDIO] Sending microphone and system audio on separate tracks."),
            }
        }
        Ok(tracks)
    }

    pub fn start(&mut self, tracks: Vec<Arc<SampleTrack>>, dc: Arc<dyn DataChannel>) {
        assert_eq!(tracks.len(), self.sources.len());
        for (source, track) in self.sources.drain(..).zip(tracks) {
            let stats = self.stats.clone();
            let mic_muted = self.mic_muted.clone();
            let mic_device = self.mic_device.clone();
            let cancel = self.cancel.clone();
            let dc = dc.clone();
            self.tx.spawn(async move {
                while dc.ready_state().await.ok() != Some(RTCDataChannelState::Open) {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return,
                        _ = time::sleep(PERIOD) => {}
                    }
                }
                if let Err(e) = source
                    .transmit(track, stats, mic_muted, mic_device, cancel.clone())
                    .await
                    && !cancel.is_cancelled()
                {
                    send(json!({"kind":"fatal","message":format!("Audio input failed: {e:#}")}));
                }
            });
        }
    }

    pub async fn finish(&mut self) -> Result<()> {
        self.cancel.cancel();
        self.tx.shutdown().await;
        self.sink.lock().await.finish().await?;
        send(self.stats.snapshot(true));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::Events;
    use webrtc::peer_connection::{SettingEngine, SettingEngineBuilder};

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn idle_timeout_filters_short_bursts_and_throttles_continuous_speech() {
        let mut activity = VoiceActivity::default();
        for voiced in [true, true, true, false, true, true, true] {
            assert!(!activity.push(voiced));
        }
        assert!(activity.push(true));
        for _ in 0..24 {
            assert!(!activity.push(true));
        }
        assert!(activity.push(true));
        for _ in 0..100 {
            assert!(!activity.push(false));
        }
    }

    async fn gather(
        pc: &Peer,
        events: &Events,
        sdp: RTCSessionDescription,
    ) -> Result<RTCSessionDescription> {
        pc.set_local_description(sdp).await?;
        events.gathered().await;
        pc.local_description().await.context("missing loopback SDP")
    }

    #[tokio::test]
    async fn opus_over_local_webrtc_reaches_the_wav_sink() -> Result<()> {
        time::timeout(Duration::from_secs(8), loopback()).await?
    }

    async fn loopback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let input = dir.path().join("tone.wav");
        let output = dir.path().join("result.wav");
        let mut writer = WavWriter::create(&input, SPEC)?;
        for i in 0..24_000 {
            let phase = std::f64::consts::TAU * 440.0 * f64::from(i) / 48_000.0;
            writer.write_sample((phase.sin() * 12000.0) as i16)?;
        }
        writer.finalize()?;
        let source = Source::open(&Options {
            input: Some(input),
            ..Default::default()
        })?;
        let pcm = round_trip(source.into_iter().next().unwrap(), output).await?;
        assert!(peak(&pcm) > 5000);
        let crossings = pcm.windows(2).filter(|s| s[0] < 0 && s[1] >= 0).count();
        let hz = crossings * 48000 / pcm.len();
        assert!((410..=470).contains(&hz), "decoded frequency was {hz} Hz");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn isolates_microphone_and_output_monitor_over_webrtc() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        // Run with a private PATH so the test can never open the host microphone.
        if std::env::var_os("FREEFALL_FAKE_PACAT").is_none() {
            let dir = tempfile::tempdir()?;
            let pacat = dir.path().join("pacat");
            std::fs::write(
                &pacat,
                r#"#!/bin/sh
case "$*" in
    *--playback*)
        if test -e "stop-playback"; then exit 1; fi
        if test -e "fail-once-playback"; then
            "$RM" -f "fail-once-playback"
            exit 1
        fi
        exec "$CAT" > playback.raw
        ;;
    *--device=@DEFAULT_MONITOR@*) source=speaker ;;
    *--record*) source=mic ;;
    *) exit 1 ;;
esac
if test -e "stop-$source"; then exit 1; fi
if test -e "fail-once-$source"; then
    "$RM" -f "fail-once-$source"
    exit 1
fi
if test -e "idle-$source"; then exec "$SLEEP" 10; fi
while "$CAT" "$source.pcm"; do "$SLEEP" 0.095; done
"#,
            )?;
            std::fs::set_permissions(pacat, std::fs::Permissions::from_mode(0o700))?;
            // Use whole cycles per Opus frame so scheduler jitter cannot shift phase.
            for (name, hz) in [("mic.pcm", 450.0), ("speaker.pcm", 1350.0)] {
                let samples: Vec<u8> = (0..4_800)
                    .flat_map(|i| {
                        let phase = std::f64::consts::TAU * hz * f64::from(i) / 48_000.0;
                        ((phase.sin() * 12_000.0) as i16).to_le_bytes()
                    })
                    .collect();
                std::fs::write(dir.path().join(name), samples)?;
            }
            let status = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "audio::tests::isolates_microphone_and_output_monitor_over_webrtc",
                ])
                .env_clear()
                .env("FREEFALL_FAKE_PACAT", dir.path())
                .env("PATH", dir.path())
                .env(
                    "CAT",
                    freefall::options::executable("cat").context("missing cat")?,
                )
                .env(
                    "RM",
                    freefall::options::executable("rm").context("missing rm")?,
                )
                .env(
                    "SLEEP",
                    freefall::options::executable("sleep").context("missing sleep")?,
                )
                .current_dir(dir.path())
                .status()
                .await?;
            ensure!(status.success(), "isolated audio test failed");
            return Ok(());
        }
        assert_eq!(
            std::env::var("PATH")?,
            std::env::var("FREEFALL_FAKE_PACAT")?
        );
        for (mic, system) in [(false, false), (true, false), (false, true)] {
            let opts: Options = serde_json::from_value(json!({"mic":mic, "system_audio":system}))?;
            let mut sources = Source::open(&opts)?;
            assert_eq!(sources.len(), 1);
            let file = PathBuf::from(format!("received-{mic}-{system}.wav"));
            let pcm = time::timeout(Duration::from_secs(8), round_trip(sources.remove(0), file))
                .await??;
            check_tones(&pcm, mic, system);
        }
        time::timeout(Duration::from_secs(8), simultaneous_inputs()).await??;
        std::fs::write("idle-mic", "")?;
        let pcm = time::timeout(
            Duration::from_secs(3),
            round_trip(Source::MicPriority, "idle-mic.wav".into()),
        )
        .await??;
        assert!(peak(&pcm) > 5000, "idle microphone blocked playback");
        std::fs::write("idle-speaker", "")?;
        let pcm = time::timeout(
            Duration::from_secs(3),
            round_trip(Source::Monitor, "idle-monitor.wav".into()),
        )
        .await??;
        assert!(peak(&pcm) < 100, "idle monitor should send silence");
        let _ = std::fs::remove_file("idle-speaker");

        // Transient capture disconnect: emits silence while reconnecting, then recovers.
        let fast_policy = BackoffPolicy {
            initial_delay: Duration::from_millis(30),
            max_delay: Duration::from_millis(60),
            max_retries: 3,
            stable_reset: Duration::from_secs(5),
        };
        std::fs::write("fail-once-speaker", "")?;
        {
            let cancel = CancellationToken::new();
            let mut readers = JoinSet::new();
            let mut capture = PulseCapture::start(
                PulseStream::Monitor,
                None,
                fast_policy,
                cancel.clone(),
                &mut readers,
            )?;
            // During reconnect backoff, frame() returns silence instead of failing.
            let initial = capture.frame()?;
            assert_eq!(initial, [0; FRAME]);
            let mut recovered_peak = 0u64;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let pcm = capture.frame()?;
                recovered_peak = recovered_peak.max(peak(&pcm));
                if recovered_peak > 5000 {
                    break;
                }
                time::sleep(PERIOD).await;
            }
            assert!(
                recovered_peak > 5000,
                "expected monitor capture to recover after transient exit (peak={recovered_peak})"
            );
            cancel.cancel();
            readers.shutdown().await;
        }

        // Permanent capture failure: sends silence during retries, then exhausts with error.
        std::fs::write("stop-speaker", "")?;
        let peers = loopback_peers().await?;
        let track = SampleTrack::add(
            &peers.sender,
            peer::opus(),
            "audio",
            RTCRtpTransceiverDirection::Sendrecv,
        )
        .await?;
        connect(&peers).await?;
        let (sender, receiver) = (&peers.sender, &peers.receiver);
        let stats = Arc::new(Stats::default());
        let cancel = CancellationToken::new();
        let error = time::timeout(
            Duration::from_secs(3),
            Source::Monitor.transmit_with_policy(
                track,
                stats.clone(),
                Arc::default(),
                None,
                cancel,
                fast_policy,
            ),
        )
        .await?
        .unwrap_err();
        assert!(
            error.to_string().contains("Monitor capture stopped"),
            "{error}"
        );
        assert!(
            stats.sent.load(Relaxed) > 0,
            "expected silence frames to be sent while retrying before failing"
        );
        assert_eq!(
            stats.outgoing_peak.load(Relaxed),
            0,
            "expected only silence during reconnect backoff"
        );
        sender.close().await?;
        receiver.close().await?;

        // Immediate cancellation mid-backoff must not hang waiting for a long retry delay.
        {
            let slow_policy = BackoffPolicy {
                initial_delay: Duration::from_secs(30),
                max_delay: Duration::from_secs(60),
                max_retries: 4,
                stable_reset: Duration::from_secs(5),
            };
            let cancel = CancellationToken::new();
            let mut readers = JoinSet::new();
            let _capture = PulseCapture::start(
                PulseStream::Monitor,
                None,
                slow_policy,
                cancel.clone(),
                &mut readers,
            )?;
            time::sleep(Duration::from_millis(40)).await;
            let started = Instant::now();
            cancel.cancel();
            time::timeout(Duration::from_secs(1), readers.shutdown()).await?;
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "capture cancellation hung in backoff"
            );
        }

        // Playback recovery: survives transient broken pipe and resumes writing audio,
        // then fails cleanly once retries are permanently exhausted.
        {
            let cancel = CancellationToken::new();
            let mut speaker = PulseSpeaker::new(None, fast_policy, cancel.clone());
            let tone = [2_000i16; FRAME];
            std::fs::write("fail-once-playback", "")?;
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut recovered = false;
            while Instant::now() < deadline {
                speaker.write(&tone).await?;
                if std::fs::metadata("playback.raw").is_ok_and(|m| m.len() >= (FRAME * 2) as u64) {
                    recovered = true;
                    break;
                }
                time::sleep(Duration::from_millis(15)).await;
            }
            assert!(
                recovered,
                "expected playback to recover after transient exit"
            );
            speaker.finish().await?;

            // Permanent playback failure exhausts bounded retries.
            std::fs::write("stop-playback", "")?;
            let mut broken = PulseSpeaker::new(None, fast_policy, cancel);
            let mut playback_err = None;
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                if let Err(err) = broken.write(&tone).await {
                    playback_err = Some(err);
                    break;
                }
                time::sleep(Duration::from_millis(15)).await;
            }
            let err =
                playback_err.context("expected permanent playback failure to exhaust retries")?;
            assert!(
                err.to_string()
                    .contains("Audio playback failed after 3 reconnect attempts"),
                "{err}"
            );
        }

        Ok(())
    }

    #[cfg(target_os = "linux")]
    fn check_tones(pcm: &[i16], mic: bool, system: bool) {
        for (hz, present) in [(450.0, mic), (1350.0, system)] {
            let (mut x, mut y) = (0.0, 0.0);
            for (i, &v) in pcm.iter().enumerate() {
                let angle = std::f64::consts::TAU * hz * i as f64 / 48_000.0;
                x += f64::from(v) * angle.cos();
                y += f64::from(v) * angle.sin();
            }
            let amplitude = 2.0 * x.hypot(y) / pcm.len() as f64;
            let expected = if present { 8500.0..15000.0 } else { 0.0..500.0 };
            assert!(
                expected.contains(&amplitude),
                "{hz} Hz amplitude {amplitude}, mic={mic}, system={system}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    async fn simultaneous_inputs() -> Result<()> {
        let mut sound = Audio::open(&Options {
            mic: true,
            system_audio: true,
            ..Default::default()
        })?;
        let mut peers = loopback_peers().await?;
        let tracks = sound.add_tracks(&peers.sender).await?;
        let answer = connect(&peers).await?;
        let sender = &peers.sender;
        let receiver = &peers.receiver;
        let tracks = sound.negotiate(tracks, &answer)?;
        assert_eq!(tracks.len(), 2);
        let mut tasks = JoinSet::new();
        let cancel = CancellationToken::new();
        for (source, track) in sound.sources.drain(..).zip(tracks) {
            tasks.spawn(source.transmit(
                track,
                Arc::default(),
                Arc::default(),
                None,
                cancel.clone(),
            ));
        }
        let mut received = std::collections::HashSet::new();
        for _ in 0..2 {
            let track = peers.tracks.recv().await.context("Missing audio track")?;
            let id = track.track_id().await;
            assert!(received.insert(id.clone()));
            let mut decoder = Decoder::new(48_000, Channels::Mono)?;
            let mut pcm = Vec::new();
            while pcm.len() < 16_000 {
                let packet = match track.poll().await.context("Audio track ended")? {
                    TrackRemoteEvent::OnRtpPacket(packet) => packet,
                    _ => continue,
                };
                let mut frame = [0; FRAME];
                let len = decoder.decode(&packet.payload, &mut frame, false)?;
                pcm.extend_from_slice(&frame[..len]);
            }
            check_tones(&pcm, id == "audio", id == "system-audio");
        }
        tasks.shutdown().await;
        sender.close().await?;
        receiver.close().await?;
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn priority_preserves_onset_and_pauses_then_restores_playback() {
        let mut selector = MicPriority::default();
        let desktop = [1234; FRAME];
        for _ in 0..10 {
            assert_eq!(selector.select([0; FRAME], desktop, false), desktop);
        }
        let mic = [-456; FRAME];
        for _ in 0..MicPriority::PREROLL_FRAMES {
            assert_eq!(selector.route(false, mic, desktop), desktop);
        }
        assert_eq!(selector.route(true, mic, desktop), mic);
        for _ in 0..10 {
            assert_eq!(selector.route(false, mic, desktop), mic);
        }
        assert_eq!(selector.route(true, mic, desktop), mic);
        for _ in 0..MicPriority::HOLD_FRAMES {
            assert_eq!(selector.route(false, mic, desktop), mic);
        }
        assert_eq!(selector.route(false, mic, desktop), desktop);
    }

    #[cfg(any(target_os = "linux", windows))]
    #[tokio::test]
    async fn remote_audio_directions_choose_separate_tracks_or_mic_priority() -> Result<()> {
        let (events, _tracks) = Events::new(|_| {});
        let pc = peer::build(SettingEngine::default(), events, &["127.0.0.1:0"], &[]).await?;
        let mut audio = Audio::open(&Options {
            mic: true,
            system_audio: true,
            ..Default::default()
        })?;
        let tracks = audio.add_tracks(&pc).await?;
        assert_eq!(tracks[0].id().await, "audio");
        assert_eq!(tracks[1].id().await, "system-audio");
        let answer = |session: &str, first: &str, second: &str| {
            RTCSessionDescription::answer(format!(
                "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n{session}m=audio {first}\r\nm=audio {second}\r\n"
            ))
        };
        let default = "9 UDP/TLS/RTP/SAVPF 111";
        let receive = "9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly";
        let disabled = "0 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv";
        for both in [
            answer("", default, default)?,
            answer("a=recvonly\r\n", default, default)?,
            answer("a=inactive\r\n", receive, receive)?,
        ] {
            assert_eq!(audio.negotiate(tracks.clone(), &both)?.len(), 2);
        }
        assert!(matches!(
            audio.sources.as_slice(),
            [Source::Mic, Source::Monitor]
        ));
        let neither = answer("a=sendonly\r\n", default, disabled)?;
        assert!(audio.negotiate(tracks.clone(), &neither).is_err());
        let mut monitor = Audio::open(&Options {
            system_audio: true,
            ..Default::default()
        })?;
        assert!(
            monitor
                .negotiate(vec![tracks[0].clone()], &neither)
                .is_err()
        );
        assert!(matches!(monitor.sources.as_slice(), [Source::Monitor]));
        let second = answer("", disabled, receive)?;
        let selected = audio.negotiate(tracks.clone(), &second)?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id().await, "system-audio");
        assert!(matches!(audio.sources.as_slice(), [Source::MicPriority]));
        let one = answer("", receive, "9 UDP/TLS/RTP/SAVPF 111\r\na=inactive")?;
        let selected = audio.negotiate(tracks, &one)?;
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].id().await, "audio");
        assert!(matches!(audio.sources.as_slice(), [Source::MicPriority]));
        pc.close().await?;
        Ok(())
    }

    struct Loopback {
        sender: Peer,
        sender_events: Arc<Events>,
        receiver: Peer,
        receiver_events: Arc<Events>,
        tracks: mpsc::UnboundedReceiver<Arc<dyn TrackRemote>>,
    }

    async fn loopback_peers() -> Result<Loopback> {
        let loopback = || {
            SettingEngineBuilder::new()
                .with_include_loopback_candidate(true)
                .build()
        };
        let (sender_events, _) = Events::new(|_| {});
        let sender = peer::build(loopback(), sender_events.clone(), &["127.0.0.1:0"], &[]).await?;
        let (receiver_events, tracks) = Events::new(|_| {});
        let receiver =
            peer::build(loopback(), receiver_events.clone(), &["127.0.0.1:0"], &[]).await?;
        Ok(Loopback {
            sender,
            sender_events,
            receiver,
            receiver_events,
            tracks,
        })
    }

    async fn connect(peers: &Loopback) -> Result<RTCSessionDescription> {
        let (sender, receiver) = (&peers.sender, &peers.receiver);
        let offer = gather(
            sender,
            &peers.sender_events,
            sender.create_offer(None).await?,
        )
        .await?;
        receiver.set_remote_description(offer).await?;
        let answer = gather(
            receiver,
            &peers.receiver_events,
            receiver.create_answer(None).await?,
        )
        .await?;
        sender.set_remote_description(answer.clone()).await?;
        peers.sender_events.wait_connected().await;
        Ok(answer)
    }

    async fn round_trip(source: Source, output: PathBuf) -> Result<Vec<i16>> {
        let mut sound = Audio::open(&Options {
            output: Some(output.clone()),
            play: std::env::var("FREEFALL_TEST_SPEAKER").is_ok_and(|socket| {
                socket.starts_with("unix:")
                    && std::env::var("PULSE_SERVER").as_deref() == Ok(socket.as_str())
                    && std::env::var("PULSE_SINK").as_deref() == Ok("readback")
            }),
            ..Default::default()
        })?;
        let peers = loopback_peers().await?;
        let track = SampleTrack::add(
            &peers.sender,
            peer::opus(),
            "audio",
            RTCRtpTransceiverDirection::Sendrecv,
        )
        .await?;
        connect(&peers).await?;
        let Loopback {
            sender,
            receiver,
            tracks,
            ..
        } = peers;
        sound.receive(tracks);
        let cancel = CancellationToken::new();
        let tx = tokio::spawn(source.transmit(
            track,
            Arc::default(),
            Arc::default(),
            None,
            cancel.clone(),
        ));
        while sound.stats.rx_samples.load(Relaxed) < 16_000 {
            if tx.is_finished() {
                tx.await??;
                anyhow::bail!("Audio sender ended before the test received enough packets");
            }
            time::sleep(PERIOD).await;
        }
        cancel.cancel();
        let _ = time::timeout(Duration::from_secs(1), tx).await;
        sender.close().await?;
        receiver.close().await?;
        sound.finish().await?;
        let mut recording = WavReader::open(output)?;
        assert_eq!(recording.spec(), SPEC);
        let pcm = recording
            .samples::<i16>()
            .collect::<hound::Result<Vec<_>>>()?;
        Ok(pcm)
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn source_open_handles_standalone_and_combined_system_audio() -> Result<()> {
        assert!(matches!(
            Source::open(&Options::default())?.as_slice(),
            [Source::Silent]
        ));
        assert!(matches!(
            Source::open(&Options {
                mic: true,
                ..Default::default()
            })?
            .as_slice(),
            [Source::Mic]
        ));
        assert!(matches!(
            Source::open(&Options {
                system_audio: true,
                ..Default::default()
            })?
            .as_slice(),
            [Source::Monitor]
        ));
        assert!(matches!(
            Source::open(&Options {
                mic: true,
                system_audio: true,
                ..Default::default()
            })?
            .as_slice(),
            [Source::Mic, Source::Monitor]
        ));
        assert!(
            Source::open(&Options {
                system_audio: true,
                input: Some(PathBuf::from("sample.wav")),
                ..Default::default()
            })
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn pcm_resampler_and_packetizer_convert_multichannel_rates_to_48khz_mono_frames() -> Result<()>
    {
        use super::pcm::{FramePacketizer, FrameReceiver, mix_interleaved_to_mono_i16};

        fn tone_amplitude(pcm: &[i16], hz: f64) -> f64 {
            let (mut x, mut y) = (0.0, 0.0);
            for (i, &v) in pcm.iter().enumerate() {
                let angle = std::f64::consts::TAU * hz * i as f64 / 48_000.0;
                x += f64::from(v) * angle.cos();
                y += f64::from(v) * angle.sin();
            }
            2.0 * x.hypot(y) / pcm.len() as f64
        }

        let (tx, mut rx) = FrameReceiver::channel();
        let mut packetizer = FramePacketizer::new(44_100, tx);
        let mut mono = Vec::new();
        let mut stereo = Vec::new();
        for i in 0..4_410 {
            let sample = (std::f64::consts::TAU * 900.0 * f64::from(i) / 44_100.0).sin() as f32;
            stereo.push(sample * 0.5);
            stereo.push(sample * 0.5);
        }
        mix_interleaved_to_mono_i16(&stereo, 2, &mut mono, |s| (s * 32_768.0) as i16);
        packetizer.push_mono(&mono);
        let mut out = Vec::new();
        for _ in 0..5 {
            out.extend_from_slice(&rx.frame()?);
        }
        let amp = tone_amplitude(&out, 900.0);
        assert!(
            (14_000.0..17_500.0).contains(&amp),
            "44.1 kHz stereo -> 48 kHz mono 900 Hz amplitude was {amp}"
        );

        let (tx, mut rx) = FrameReceiver::channel();
        let mut packetizer = FramePacketizer::new(96_000, tx);
        let mut surround = Vec::new();
        for i in 0..9_600 {
            let v = ((std::f64::consts::TAU * 1200.0 * f64::from(i) / 96_000.0).sin() * 18_000.0)
                as i16;
            surround.extend_from_slice(&[v, v, 0, 0, 0, 0]);
        }
        mix_interleaved_to_mono_i16(&surround, 6, &mut mono, |s| s);
        packetizer.push_mono(&mono);
        let mut out = Vec::new();
        for _ in 0..5 {
            out.extend_from_slice(&rx.frame()?);
        }
        let amp = tone_amplitude(&out, 1200.0);
        assert!(
            (5_500.0..6_500.0).contains(&amp),
            "96 kHz 6ch -> 48 kHz mono 1200 Hz amplitude was {amp}"
        );

        let mut saturated = Vec::new();
        mix_interleaved_to_mono_i16(&[1.5_f32, -1.5, f32::NAN, 0.0], 1, &mut saturated, |s| {
            (s * 32_768.0) as i16
        });
        assert_eq!(saturated, vec![i16::MAX, i16::MIN, 0, 0]);
        Ok(())
    }

    #[test]
    fn capture_frame_receiver_returns_silence_when_idle_drops_lag_and_propagates_errors()
    -> Result<()> {
        use super::pcm::{FrameReceiver, QUEUE_CAPACITY};

        let (tx, mut rx) = FrameReceiver::channel();
        assert_eq!(rx.frame()?, [0; FRAME]);
        assert_eq!(rx.frame()?, [0; FRAME]);

        let played = [4242; FRAME];
        let _ = tx.send(Ok(played));
        assert_eq!(rx.frame()?, played);
        assert_eq!(rx.frame()?, [0; FRAME]);

        for i in 1..=(QUEUE_CAPACITY as i16 + 4) {
            let _ = tx.send(Ok([i; FRAME]));
        }
        let first_after_lag = rx.frame()?;
        assert_eq!(first_after_lag[0], 5);

        let _ = tx.send(Err("WASAPI loopback capture stopped: invalidated".into()));
        let mut saw_err = None;
        for _ in 0..=QUEUE_CAPACITY {
            if let Err(err) = rx.frame() {
                saw_err = Some(err);
                break;
            }
        }
        let err = saw_err.context("expected capture error")?;
        assert!(
            err.to_string().contains("loopback capture stopped"),
            "{err}"
        );

        let (tx, mut rx) = FrameReceiver::channel();
        drop(tx);
        assert!(rx.frame().is_err());
        Ok(())
    }

    #[cfg(any(target_os = "linux", windows))]
    #[test]
    fn mic_priority_routes_idle_loopback_and_idle_mic_without_stalling() -> Result<()> {
        use super::pcm::FrameReceiver;

        let (mic_tx, mut mic_rx) = FrameReceiver::channel();
        let (loop_tx, mut loop_rx) = FrameReceiver::channel();
        let mut selector = MicPriority::default();
        let desktop = [2000; FRAME];

        let _ = loop_tx.send(Ok(desktop));
        assert_eq!(
            selector.select(mic_rx.frame()?, loop_rx.frame()?, false),
            desktop
        );

        assert_eq!(
            selector.select(mic_rx.frame()?, loop_rx.frame()?, false),
            [0; FRAME]
        );

        let _ = mic_tx.send(Ok([9000; FRAME]));
        let _ = loop_tx.send(Ok(desktop));
        let mut mic_frame = mic_rx.frame()?;
        mic_frame.fill(0);
        assert_eq!(selector.select(mic_frame, loop_rx.frame()?, false), desktop);
        Ok(())
    }

    #[test]
    fn mic_meter_throttles_suppresses_silence_and_zeros_immediately_on_mute() {
        let mut meter = MicMeter::new();
        let silent = [0i16; FRAME];
        let noise_floor = [60i16; FRAME];
        let soft = [800i16; FRAME];
        let loud = [10_000i16; FRAME];

        for _ in 0..16 {
            assert_eq!(meter.push(&silent, false), None);
            assert_eq!(meter.push(&noise_floor, false), None);
        }

        for _ in 0..3 {
            assert_eq!(meter.push(&soft, false), None);
        }
        let soft_level = meter.push(&soft, false).expect("window flush emits speech");
        assert!(soft_level > 0.2 && soft_level < 0.7, "soft={soft_level}");

        for _ in 0..8 {
            assert_eq!(meter.push(&soft, false), None);
        }

        for _ in 0..3 {
            assert_eq!(meter.push(&loud, false), None);
        }
        let loud_level = meter.push(&loud, false).expect("louder speech emits");
        assert!(
            loud_level > soft_level && loud_level <= 1.0,
            "loud={loud_level}"
        );

        for _ in 0..3 {
            assert_eq!(meter.push(&silent, false), None);
        }
        assert_eq!(meter.push(&silent, false), Some(0.0));
        for _ in 0..12 {
            assert_eq!(meter.push(&silent, false), None);
        }

        for _ in 0..4 {
            let _ = meter.push(&loud, false);
        }
        assert_eq!(meter.push(&loud, true), Some(0.0));
        for _ in 0..12 {
            assert_eq!(meter.push(&loud, true), None);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn linux_pacat_uses_selected_devices_and_falls_back_when_unplugged() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;

        if std::env::var_os("FREEFALL_FAKE_AUDIO_DEVICES").is_none() {
            let dir = tempfile::tempdir()?;
            let pactl = dir.path().join("pactl");
            std::fs::write(
                &pactl,
                r#"#!/bin/sh
case "$*" in
    "list short sources")
        printf '1\talsa_input.usb-Yeti\tPipeWire\ts16le 1ch 48000Hz\tRUNNING\n'
        printf '2\talsa_output.usb-DAC.monitor\tPipeWire\ts16le 2ch 48000Hz\tSUSPENDED\n'
        ;;
    "list short sinks")
        printf '10\talsa_output.usb-DAC\tPipeWire\ts16le 2ch 48000Hz\tRUNNING\n'
        ;;
    *) exit 1 ;;
esac
"#,
            )?;
            std::fs::set_permissions(&pactl, std::fs::Permissions::from_mode(0o700))?;

            let pacat = dir.path().join("pacat");
            std::fs::write(
                &pacat,
                r#"#!/bin/sh
printf '%s\n' "$*" >> pacat.args
case "$*" in
    *--playback*)
        "$CAT" > /dev/null
        exit 0
        ;;
    *--record*)
        "$CAT" silence.pcm
        exit 0
        ;;
    *) exit 1 ;;
esac
"#,
            )?;
            std::fs::set_permissions(&pacat, std::fs::Permissions::from_mode(0o700))?;
            std::fs::write(dir.path().join("silence.pcm"), vec![0u8; FRAME * 4])?;

            for latency in [
                None,
                Some("60"),
                Some("30"),
                Some("20"),
                Some("unsupported"),
            ] {
                let mut child = Command::new(std::env::current_exe()?);
                child
                    .args([
                        "--exact",
                        "audio::tests::linux_pacat_uses_selected_devices_and_falls_back_when_unplugged",
                    ])
                    .env_clear()
                    .env("FREEFALL_FAKE_AUDIO_DEVICES", dir.path())
                    .env("PATH", dir.path())
                    .env(
                        "CAT",
                        freefall::options::executable("cat").context("missing cat")?,
                    )
                    .current_dir(dir.path());
                if let Some(latency) = latency {
                    child.env("FREEFALL_MIC_LATENCY_MS", latency);
                }
                let status = child.status().await?;
                ensure!(
                    status.success(),
                    "isolated audio device/latency test failed"
                );
                std::fs::remove_file(dir.path().join("pacat.args"))?;
            }
            return Ok(());
        }

        let mut mic_ok = pulse(PulseStream::Microphone, Some("alsa_input.usb-Yeti"))?;
        assert!(mic_ok.wait().await?.success());
        let mut spk_ok = pulse(PulseStream::Playback, Some("alsa_output.usb-DAC"))?;
        drop(spk_ok.stdin.take());
        assert!(spk_ok.wait().await?.success());

        let mut mic_fallback = pulse(PulseStream::Microphone, Some("alsa_input.unplugged"))?;
        assert!(mic_fallback.wait().await?.success());
        let mut spk_fallback = pulse(PulseStream::Playback, Some("alsa_output.unplugged"))?;
        drop(spk_fallback.stdin.take());
        assert!(spk_fallback.wait().await?.success());

        let mut monitor = pulse(PulseStream::Monitor, None)?;
        assert!(monitor.wait().await?.success());

        let logged = std::fs::read_to_string("pacat.args")?;
        let lines: Vec<&str> = logged.lines().collect();
        assert_eq!(lines.len(), 5);
        assert!(lines[0].contains("--device=alsa_input.usb-Yeti"));
        assert!(lines[1].contains("--device=alsa_output.usb-DAC"));
        assert!(!lines[2].contains("--device="));
        assert!(!lines[3].contains("--device="));
        assert!(lines[4].contains("--device=@DEFAULT_MONITOR@"));
        let mic_latency = match std::env::var("FREEFALL_MIC_LATENCY_MS").ok().as_deref() {
            Some("20") => "--latency-msec=20",
            Some("30") => "--latency-msec=30",
            _ => "--latency-msec=60",
        };
        for (line, expected) in lines.into_iter().zip([
            mic_latency,
            "--latency-msec=60",
            mic_latency,
            "--latency-msec=60",
            "--latency-msec=60",
        ]) {
            assert_eq!(
                line.split_whitespace()
                    .filter(|arg| arg.starts_with("--latency-msec="))
                    .collect::<Vec<_>>(),
                [expected]
            );
        }
        Ok(())
    }
}
