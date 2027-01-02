//! One exchange for both peers. Receiving and frame delivery keep running while
//! a command is executing. Closing the peer drops the command future immediately.
use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{sleep, timeout},
};

use crate::{
    backend::{
        Backend, Capture,
        takeover::{LocalInput, Permit, Takeover},
    },
    config::ReviewChange,
    demo,
    frame::{FrameEncoding, VideoFrame},
    ice::{IceState, IceTracker},
    ink::{self, Tone},
    options::{Options, Transport},
    protocol::{self, Screen, Trace},
    readback::Readback,
    renderer::{Renderer, StatusKind},
};

mod planner;
use planner::Planner;
pub use planner::prepare_planner;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Disconnected,
    Connecting,
    Connected,
    Demo,
}

pub const DEFAULT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(60);
const APPROVAL_SETTLE_LIMIT: Duration = Duration::from_secs(10);
const CAPTURE_RETRY_BASE: Duration = Duration::from_millis(150);
const CAPTURE_RETRY_MAX: Duration = Duration::from_secs(1);
const CAPTURE_OUTAGE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SCTP_EVENT_BYTES: usize = 65_536;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub command_id: String,
    pub title: String,
    pub detail: Option<String>,
}

fn clean_single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_detail_text(text: &str) -> String {
    text.lines()
        .map(clean_single_line)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub(crate) fn confirm_title(cmd: &Value) -> String {
    const TITLE_KEYS: &[&str] = &[
        "title",
        "prompt",
        "text",
        "message",
        "description",
        "action",
    ];
    TITLE_KEYS
        .iter()
        .find_map(|key| cmd[*key].as_str().map(clean_single_line))
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "Action confirmation requested".to_owned())
}

fn confirm_detail(cmd: &Value, title: &str) -> Option<String> {
    const DETAIL_KEYS: &[&str] = &[
        "description",
        "message",
        "body",
        "detail",
        "reason",
        "text",
        "action",
    ];
    DETAIL_KEYS
        .iter()
        .find_map(|key| cmd[*key].as_str().map(clean_detail_text))
        .filter(|value| !value.is_empty() && !value.eq_ignore_ascii_case(title))
}

fn confirm_cancel_target(cmd: &Value) -> Option<String> {
    ["target_command_id", "confirm_id", "command_id"]
        .iter()
        .find_map(|key| cmd[*key].as_str().map(str::trim))
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

impl ConfirmRequest {
    pub fn from_command(command_id: &str, cmd: &Value) -> Self {
        let title = confirm_title(cmd);
        let detail = confirm_detail(cmd, &title);
        Self {
            command_id: command_id.to_owned(),
            title,
            detail,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConfirmOutcome {
    Approved,
    Denied,
    Canceled,
    TimedOut,
}

impl ConfirmOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Canceled => "canceled",
            Self::TimedOut => "timed_out",
        }
    }
}

struct PendingConfirm {
    command_id: String,
    seq: (u64, usize),
    responder: oneshot::Sender<ConfirmOutcome>,
}

#[derive(Default)]
struct ConfirmHubState {
    latest_cancel_seq: (u64, usize),
    canceled_ids: HashSet<String>,
    pending: Option<PendingConfirm>,
}

#[derive(Default)]
struct ConfirmHub {
    state: Mutex<ConfirmHubState>,
}

impl ConfirmHub {
    fn register(
        &self,
        command_id: &str,
        seq: (u64, usize),
    ) -> Result<oneshot::Receiver<ConfirmOutcome>, ConfirmOutcome> {
        let mut state = self.state.lock().unwrap();
        if seq < state.latest_cancel_seq || state.canceled_ids.remove(command_id) {
            return Err(ConfirmOutcome::Canceled);
        }
        let (tx, rx) = oneshot::channel();
        if let Some(prev) = state.pending.replace(PendingConfirm {
            command_id: command_id.to_owned(),
            seq,
            responder: tx,
        }) {
            let _ = prev.responder.send(ConfirmOutcome::Canceled);
        }
        Ok(rx)
    }

    fn resolve(&self, command_id: Option<&str>, approved: bool) -> bool {
        let mut state = self.state.lock().unwrap();
        let matches = state
            .pending
            .as_ref()
            .is_some_and(|pending| command_id.is_none_or(|id| pending.command_id == id));
        if !matches {
            return false;
        }
        if let Some(pending) = state.pending.take() {
            let outcome = if approved {
                ConfirmOutcome::Approved
            } else {
                ConfirmOutcome::Denied
            };
            let _ = pending.responder.send(outcome);
            return true;
        }
        false
    }

    fn has_pending(&self) -> bool {
        self.state.lock().unwrap().pending.is_some()
    }

    fn cancel(&self, seq: (u64, usize), target_id: Option<&str>) {
        let mut state = self.state.lock().unwrap();
        if let Some(target_id) = target_id {
            if state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.command_id == target_id && pending.seq < seq)
            {
                if let Some(pending) = state.pending.take() {
                    let _ = pending.responder.send(ConfirmOutcome::Canceled);
                }
            } else {
                state.canceled_ids.insert(target_id.to_owned());
            }
            return;
        }
        if seq > state.latest_cancel_seq {
            state.latest_cancel_seq = seq;
        }
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.seq < seq)
            && let Some(pending) = state.pending.take()
        {
            let _ = pending.responder.send(ConfirmOutcome::Canceled);
        }
    }

    fn clear(&self, command_id: &str) {
        let mut state = self.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|pending| pending.command_id == command_id)
        {
            state.pending = None;
        }
    }
}

struct ConfirmGuard<'a> {
    confirm: &'a ConfirmHub,
    command_id: String,
    observer: Option<&'a mpsc::UnboundedSender<SessionEvent>>,
    chrome_outgoing: Option<&'a mpsc::Sender<Packet>>,
    active: bool,
}

impl ConfirmGuard<'_> {
    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for ConfirmGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.confirm.clear(&self.command_id);
        if let Some(observer) = self.observer {
            let _ = observer.send(SessionEvent::ConfirmPrompt(None));
        }
        if let Some(outgoing) = self.chrome_outgoing {
            let _ = outgoing.try_send(Packet::Json(json!({
                "kind": "confirm_clear",
                "command_id": self.command_id,
            })));
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlCommand {
    BarInput,
    PauseActions(bool),
    SubmitText(String),
    PlannerReview(ReviewChange),
    UpdateSessionContext(String),
    ConfirmResponse {
        command_id: String,
        approved: bool,
    },
    TestOverlay,
    #[cfg(target_os = "linux")]
    Typewriter(bool),
    /// Locally hide or show overlay ink without erasing drawings.
    SetOverlayVisible(bool),
    ClearOverlay,
    /// Clear a safety notice without erasing drawings.
    DismissStatus,
    /// Mute or unmute a session that started with the microphone.
    Mic(bool),
    Disconnect,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PlannerMessage {
    pub text: String,
    pub accepted: bool,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct PlannerReport {
    pub directive_number: u64,
    pub text: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PlannerActivity {
    pub goal: String,
    pub latest_update: Option<String>,
    pub directive_number: u64,
    pub directive: Option<PlannerMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub queue: Option<PlannerMessage>,
    pub message: Option<PlannerMessage>,
    pub reports: Vec<PlannerReport>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct PlannerStatus {
    pub model: String,
    pub activity: Option<Box<PlannerActivity>>,
    pub text: String,
    pub paused: bool,
    pub awaiting_reply: bool,
    pub interval_seconds: u64,
    pub review_on_report: bool,
}

#[derive(Clone, Debug)]
pub enum SessionEvent {
    State(ConnectionState),
    Status {
        text: String,
        tone: Tone,
    },
    ConfirmPrompt(Option<ConfirmRequest>),
    Reply(String),
    Planner(PlannerStatus),
    PlannerActivity(Box<PlannerActivity>),
    PlannerReview(ReviewChange),
    Log(String),
    /// Command and protocol activity, shown only when log details are on.
    Debug(String),
    ActionsPaused(bool),
    /// Desktop actions are waiting for the person at the computer.
    LocalInput(bool),
    /// When an idle session will disconnect, or `None` once activity resumes.
    IdleEnding(Option<Instant>),
    OverlayVisible(bool),
    MicLevel(f32),
    Cleared,
}

/// How long before an idle disconnect the bar warns about it.
const IDLE_NOTICE: Duration = Duration::from_secs(15);

struct Freshness {
    capture: Capture,
    delivered: Mutex<Option<(u64, Instant)>>,
    max_age: Duration,
}

impl Freshness {
    fn is_current(&self, epoch: u64) -> bool {
        self.capture.current_epoch() == Some(epoch)
    }

    fn record_delivery(&self, epoch: u64) {
        let mut delivered = self.delivered.lock().unwrap();
        if self.is_current(epoch) {
            *delivered = Some((epoch, Instant::now()));
        }
    }

    fn fresh_epoch(&self) -> Option<u64> {
        let (epoch, at) = (*self.delivered.lock().unwrap())?;
        (self.is_current(epoch) && at.elapsed() <= self.max_age).then_some(epoch)
    }

    fn authorize(&self, ingress: Option<u64>) -> Result<()> {
        let epoch = ingress.context("Waiting for a fresh screen capture")?;
        ensure!(
            self.is_current(epoch),
            "Display changed after command was received"
        );
        ensure!(
            self.fresh_epoch() == ingress,
            "Waiting for a fresh screen capture"
        );
        Ok(())
    }
}

pub struct Delivery {
    revision: u64,
    epoch: u64,
    freshness: Arc<Freshness>,
    completed: oneshot::Sender<bool>,
    sample: Option<planner::Sample>,
}

impl Delivery {
    pub async fn transmit<E>(self, send: impl Future<Output = Result<(), E>>) -> Result<(), E> {
        let current = || {
            self.freshness.capture.banner_revision() == self.revision
                && self.freshness.is_current(self.epoch)
        };
        let mut delivered = false;
        if current() {
            send.await?;
            if current() {
                self.freshness.record_delivery(self.epoch);
                delivered = true;
                if let Some(sample) = self.sample {
                    sample.deliver(self.epoch);
                }
            }
        }
        let _ = self.completed.send(delivered);
        Ok(())
    }
}

// Stamp the first packet of each command before it can wait in either queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ActionState {
    paused: bool,
    generation: u64,
}

impl ActionState {
    fn set_paused(&mut self, paused: bool) -> bool {
        if self.paused == paused {
            return false;
        }
        self.paused = paused;
        if !paused {
            self.generation += 1;
        }
        true
    }

    fn permits(self, started: Self) -> bool {
        !self.paused && self == started
    }
}

pub struct StampedPacket {
    received: Instant,
    actions: ActionState,
    packet: Value,
    ingress: Option<u64>,
}

pub struct Incoming {
    send: mpsc::Sender<StampedPacket>,
    actions: watch::Receiver<ActionState>,
    freshness: Arc<Freshness>,
}

impl Incoming {
    pub async fn send(&self, packet: Value) -> Result<()> {
        let received = Instant::now();
        let actions = *self.actions.borrow();
        let ingress = self.freshness.fresh_epoch();
        self.send
            .send(StampedPacket {
                packet,
                ingress,
                actions,
                received,
            })
            .await
            .context("Session closed")
    }
}

enum Command {
    LocalClearOverlay,
    AudioClear,
    Status {
        text: String,
        kind: StatusKind,
    },
    RemoteClear {
        ingress: Option<u64>,
    },
    RemoteBatch {
        received: Instant,
        actions: ActionState,
        seq: u64,
        event: Value,
        ingress: Option<u64>,
        directive: Option<String>,
    },
}

pub enum Packet {
    Frame(VideoFrame, Delivery),
    Json(Value),
}

pub struct Peer {
    pub incoming: Incoming,
    pub outgoing: mpsc::Receiver<Packet>,
    pub ready: watch::Receiver<bool>,
}

pub struct Session<'a> {
    opts: &'a Options,
    // None while the serial command executor is busy.
    last_activity: Mutex<Option<tokio::time::Instant>>,
    trace: &'a Trace,
    start: Instant,
    outgoing: mpsc::Sender<Packet>,
    ready: watch::Sender<bool>,
    freshness: Arc<Freshness>,
    // FIFO renderer replies can wake the command and local clear futures in either order.
    speech: tokio::sync::Mutex<Option<Readback>>,
    takeover: Option<Arc<Takeover>>,
    confirm: ConfirmHub,
    confirm_timeout: Duration,
    startup_timeout: Duration,
    ice: Arc<Mutex<IceTracker>>,
    disconnected: AtomicBool,
    actions: watch::Sender<ActionState>,
    observer: Option<mpsc::UnboundedSender<SessionEvent>>,
    planner: Option<Box<Planner>>,
    pub(crate) memory: Option<crate::task_memory::Link>,
}

pub fn pair<'a>(
    opts: &'a Options,
    trace: &'a Trace,
    capture: &Capture,
) -> (Session<'a>, mpsc::Receiver<StampedPacket>, Peer) {
    let (send, events) = mpsc::channel(128);
    let (outgoing, receive) = mpsc::channel(8);
    let (ready, connected) = watch::channel(false);
    let freshness = Arc::new(Freshness {
        capture: capture.clone(),
        delivered: Mutex::new(None),
        max_age: Duration::from_secs_f64(1.0 / opts.fps())
            .saturating_mul(2)
            .max(Duration::from_secs(2)),
    });
    let (actions, action_rx) = watch::channel(ActionState::default());
    let session = Session {
        opts,
        last_activity: Mutex::new(Some(tokio::time::Instant::now())),
        trace,
        start: Instant::now(),
        outgoing,
        ready,
        freshness: freshness.clone(),
        speech: tokio::sync::Mutex::new(None),
        takeover: (cfg!(windows)
            && opts.mode == crate::options::Mode::Windows
            && !opts.loaded_config.input_grace().is_zero())
        .then(|| Arc::new(Takeover::default())),
        confirm: ConfirmHub::default(),
        confirm_timeout: DEFAULT_CONFIRM_TIMEOUT,
        startup_timeout: Duration::from_secs(8),
        ice: Arc::new(Mutex::new(IceTracker::default())),
        disconnected: AtomicBool::new(false),
        actions,
        observer: None,
        planner: Planner::new(opts).map(Box::new),
        memory: opts
            .task_memory_enabled()
            .then(crate::task_memory::Link::default),
    };
    (
        session,
        events,
        Peer {
            incoming: Incoming {
                send,
                freshness,
                actions: action_rx,
            },
            outgoing: receive,
            ready: connected,
        },
    )
}

pub fn stats(trace: &Trace, event: &Value) {
    trace.record("stats", event);
    println!(
        "[AUDIO] tx={} peak={} rx={} peak={} samples={}",
        event["audio_tx"],
        event["tx_peak"],
        event["audio_rx"],
        event["rx_peak"],
        event["rx_samples"]
    );
}

/// Describes a command for the log without revealing what it types or writes.
fn command_summary(cmd: &Value) -> String {
    let kind = cmd["type"].as_str().unwrap_or("unknown command");
    let mut summary = marker_text(kind.strip_prefix("computer.").unwrap_or(kind)).to_string();
    if let Some(text) = cmd["text"].as_str().or_else(|| cmd["character"].as_str()) {
        summary.push_str(&format!(" ({} characters)", text.chars().count()));
    }
    if let (Some(x), Some(y)) = (cmd["x"].as_f64(), cmd["y"].as_f64()) {
        summary.push_str(&format!(" at {x:.0}, {y:.0}"));
    }
    for field in ["button", "key", "name"] {
        // A single character can be part of a password.
        if let Some(value) = cmd[field].as_str().filter(|v| v.chars().count() > 1) {
            summary.push_str(&format!(" {}", marker_text(value)));
        }
    }
    summary
}

pub fn log(trace: &Trace, message: &str) {
    println!("{message}");
    trace.record("ui", &json!({"message":message}));
}

pub(crate) fn suppressed_chrome_bar_log(message: &str) -> bool {
    [
        "[SKYDIVE TEXT]",
        "[SKYDIVE]",
        "[USER SEND]",
        "[CONFIRM]",
        "[PLANNER]",
        "[STATS]",
    ]
    .iter()
    .any(|prefix| message.starts_with(*prefix))
}

fn marker_text(value: &str) -> String {
    value.replace(
        |c: char| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'),
        " ",
    )
}

fn planner_reply_text(cmd: &Value) -> Option<&str> {
    if !ink::is_reply(cmd) {
        return None;
    }
    let text = cmd["text"].as_str()?;
    let trimmed = text.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("@label ")
        || text.contains('\0')
        || text.len() > 65536
    {
        return None;
    }
    Some(text)
}

pub(crate) fn clear_speech(transport: Transport) {
    if transport == Transport::Rust {
        println!("[SKYDIVE CLEAR]");
    }
}

impl Session<'_> {
    fn touch(&self) {
        if self.opts.idle_timeout().is_some()
            && let Some(last) = self.last_activity.lock().unwrap().as_mut()
        {
            *last = tokio::time::Instant::now();
        }
    }

    fn set_working(&self, working: bool) {
        *self.last_activity.lock().unwrap() = (!working).then(tokio::time::Instant::now);
    }

    // This future belongs to just one session. Returning uses the ordinary
    // disconnect path, including release of held input and the desktop overlay.
    async fn idle_disconnect(&self) -> Result<()> {
        let Some(seconds) = self.opts.idle_timeout() else {
            return std::future::pending().await;
        };
        self.ready.subscribe().wait_for(|ready| *ready).await?;
        self.touch();
        let limit = Duration::from_secs(u64::from(seconds));
        let notice = IDLE_NOTICE.min(limit / 2);
        let mut warned = false;
        loop {
            let last = *self.last_activity.lock().unwrap();
            let now = tokio::time::Instant::now();
            let deadline = last.unwrap_or(now) + limit;
            if deadline <= now {
                let reason = format!("Disconnected after {seconds}s of inactivity");
                self.disconnected(&reason);
                self.notify(SessionEvent::Status {
                    text: reason,
                    tone: Tone::Info,
                });
                return Ok(());
            }
            let warn_at = deadline - notice;
            let warning = now >= warn_at;
            if warning != warned {
                warned = warning;
                self.notify(SessionEvent::IdleEnding(
                    warning.then(|| deadline.into_std()),
                ));
            }
            // Poll during the warning so activity withdraws it promptly.
            let wake = if warning {
                deadline.min(now + Duration::from_millis(250))
            } else {
                warn_at
            };
            tokio::time::sleep_until(wake).await;
        }
    }

    pub fn with_observer(mut self, observer: mpsc::UnboundedSender<SessionEvent>) -> Self {
        self.observer = Some(observer);
        self
    }

    pub(crate) fn with_ice_tracker(mut self, ice: Arc<Mutex<IceTracker>>) -> Self {
        self.ice = ice;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.confirm_timeout = timeout;
        self
    }

    #[cfg(test)]
    pub(crate) fn with_startup_timeout(mut self, timeout: Duration) -> Self {
        self.startup_timeout = timeout;
        self
    }

    fn interactive_confirm_enabled(&self, has_control: bool) -> bool {
        self.opts.interactive
            || (self.opts.bar && has_control)
            || (self.opts.transport() == Transport::Chrome && self.opts.ui)
    }

    fn is_chrome_ui(&self) -> bool {
        self.opts.transport() == Transport::Chrome && self.opts.ui
    }

    fn notify(&self, event: SessionEvent) {
        if let Some(observer) = &self.observer {
            let _ = observer.send(event);
        }
    }

    fn cancel_speech(&self, readback: &mut Option<Readback>) {
        *readback = None;
        clear_speech(self.opts.transport());
    }

    fn debug(&self, message: impl std::fmt::Display) {
        self.notify(SessionEvent::Debug(format!(
            "[{:.2}s] {message}",
            self.start.elapsed().as_secs_f64()
        )));
    }

    fn disconnected(&self, reason: impl std::fmt::Display) {
        if self.opts.transport() == Transport::Rust
            && !self.disconnected.swap(true, Ordering::AcqRel)
        {
            println!("[DISCONNECTED] {}", marker_text(&reason.to_string()));
        }
    }

    async fn send(&self, message: Value) -> Result<()> {
        self.outgoing
            .send(Packet::Json(message))
            .await
            .context("Peer closed")?;
        Ok(())
    }

    async fn event(&self, event: Value) -> Result<()> {
        let encoded_len = serde_json::to_vec(&event)
            .context("Failed to serialize Skydive event")?
            .len();
        ensure!(
            encoded_len <= MAX_SCTP_EVENT_BYTES,
            "Skydive event exceeded the 64 KiB data-channel limit ({encoded_len} bytes)"
        );
        let permit = self.outgoing.reserve().await.context("Peer closed")?;
        self.send_event(permit, event);
        Ok(())
    }

    fn send_event(&self, permit: mpsc::Permit<'_, Packet>, event: Value) {
        if event["type"] == "input.text.append" {
            self.touch();
        }
        self.trace.record("out", &event);
        permit.send(Packet::Json(json!({"kind":"dc_send","event":event})));
    }

    async fn frames(&self) -> Result<()> {
        let mut capture = self.freshness.capture.clone();
        let mut banner = capture.watch_banner();
        let period = Duration::from_secs_f64(1.0 / self.opts.fps());
        let encoding = match self.opts.transport() {
            Transport::Rust => FrameEncoding::NativeRaw,
            Transport::Chrome => FrameEncoding::Jpeg,
        };
        let mut ever_delivered = false;
        let mut failures: u32 = 0;
        let mut outage_since: Option<tokio::time::Instant> = None;
        let mut retry_delay = CAPTURE_RETRY_BASE;
        let mut notified_stall = false;
        loop {
            let start = tokio::time::Instant::now();
            let target = capture.wait_target().await?;
            let epoch = target.epoch();
            let revision = banner.revision();
            let frame = capture.frame_target(&target, revision, encoding).await;
            if !self.freshness.is_current(epoch) {
                continue;
            }
            let frame = match frame {
                Ok(Some(bytes)) => bytes,
                Ok(None) => {
                    failures = 0;
                    outage_since = None;
                    retry_delay = CAPTURE_RETRY_BASE;
                    continue;
                }
                Err(e) => {
                    *self.freshness.delivered.lock().unwrap() = None;
                    failures += 1;
                    let elapsed = outage_since.get_or_insert(start).elapsed();
                    eprintln!("[CAPTURE] {e:#}");
                    if !ever_delivered {
                        if failures >= 3 {
                            return Err(
                                e.context("Screen capture failed three times, disconnecting")
                            );
                        }
                    } else if failures >= 3 && elapsed >= CAPTURE_OUTAGE_TIMEOUT {
                        return Err(e.context(format!(
                            "Screen capture failed {failures} times over {}s, disconnecting",
                            elapsed.as_secs()
                        )));
                    } else if !notified_stall {
                        notified_stall = true;
                        self.notify(SessionEvent::Log(format!(
                            "Screen capture stalled ({e}), retrying..."
                        )));
                    }
                    let delay = retry_delay;
                    if ever_delivered {
                        retry_delay = (retry_delay * 2).min(CAPTURE_RETRY_MAX);
                    }
                    tokio::select! {
                        changed = capture.display_changed() => changed?,
                        _ = sleep(delay) => {}
                    }
                    continue;
                }
            };
            failures = 0;
            outage_since = None;
            retry_delay = CAPTURE_RETRY_BASE;
            if capture.banner_revision() != revision {
                continue;
            }
            let permit = self.outgoing.reserve().await.context("Peer closed")?;
            if !self.freshness.is_current(epoch) || capture.banner_revision() != revision {
                continue;
            }
            let (completed, delivered) = oneshot::channel();
            let sample = self.planner.as_ref().and_then(|p| p.sample(&frame));
            permit.send(Packet::Frame(
                frame,
                Delivery {
                    epoch,
                    revision,
                    freshness: self.freshness.clone(),
                    completed,
                    sample,
                },
            ));
            // Dropping an obsolete or failed packet also frees the producer.
            let delivered = timeout(Duration::from_secs(4), delivered)
                .await
                .context("Frame delivery stalled")?;
            if matches!(delivered, Ok(true)) {
                ever_delivered = true;
                if notified_stall {
                    notified_stall = false;
                    self.notify(SessionEvent::Log("Screen capture recovered".into()));
                }
            }
            tokio::select! {
                changed = capture.display_changed() => changed?,
                changed = banner.changed() => changed?,
                _ = sleep(period.saturating_sub(start.elapsed())) => {}
            }
        }
    }

    // Bypass the ordinary event trace for history, which can contain old prompts.
    async fn send_memory_replies(&self, replies: Vec<Value>) -> Result<bool> {
        let mut sent_page = false;
        for packet in replies {
            sent_page |=
                packet["kind"] == "dc_binary" || packet["event"]["type"] == "memory.history.page";
            let revision = (packet["event"]["type"] == "memory.updated")
                .then(|| packet["event"]["revision"].as_u64())
                .flatten();
            self.send(packet).await?;
            if let Some(revision) = revision {
                let status = format!("[Memory] Committed revision {revision}");
                println!("{status}");
                self.notify(SessionEvent::Log(status));
            }
        }
        Ok(sent_page)
    }

    async fn receive(
        &self,
        mut input: mpsc::Receiver<StampedPacket>,
        commands: mpsc::Sender<Command>,
    ) -> Result<()> {
        let mut batch_seq: u64 = 0;
        // Wait briefly for the first update on a new archive, or for the
        // history request before sending a reconnect prompt. Keep reading
        // the ordered channel while either one is pending.
        let mut draft: Option<String> = None;
        let mut sent_history_page = false;
        let mut deadline = None;
        loop {
            let next = if let (Some(at), Some(link)) = (deadline, &self.memory) {
                tokio::select! {
                    biased;
                    _ = tokio::time::sleep_until(at) => {
                        deadline = None;
                        if self.send_memory_replies(link.flush_initial_page().await?).await? {
                            sent_history_page = true;
                        }
                        if let Some(text) = draft.take() {
                            self.event(protocol::text_event(&text)).await?;
                        }
                        continue;
                    }
                    next = input.recv() => next,
                }
            } else {
                input.recv().await
            };
            let Some(StampedPacket {
                packet,
                ingress,
                actions,
                received,
            }) = next
            else {
                break;
            };
            match packet["kind"].as_str().unwrap_or_default() {
                "voice_activity" => self.touch(),
                "ice_state" => {
                    if let Some(state) = packet["state"].as_str().and_then(IceState::parse) {
                        self.ice.lock().unwrap().record_state(state);
                    }
                }
                "stats" => stats(self.trace, &packet),
                "mic_level" => {
                    if let Some(level) = packet["level"].as_f64() {
                        let clamped = if level.is_finite() {
                            (level as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                        self.notify(SessionEvent::MicLevel(clamped));
                    }
                }
                "log" => {
                    let message = packet["message"].as_str().unwrap_or_default();
                    log(self.trace, message);
                    // The page echoes raw data-channel events, text, and periodic
                    // stats for its debug console. Do not copy these into the
                    // native bar log while still preserving trace/stdout logging.
                    if self.opts.bar
                        && self.opts.transport() == Transport::Chrome
                        && suppressed_chrome_bar_log(message)
                    {
                        continue;
                    }
                    self.notify(SessionEvent::Log(message.to_owned()));
                }
                "fatal" => bail!("{}", packet["message"].as_str().unwrap_or("Media error")),
                "dc_open" => self.trace.record("channel", &json!({"state":"open"})),
                "planner_setting"
                    if self.opts.ui && self.planner.is_some() && *self.ready.borrow() =>
                {
                    let opts = self.opts.clone();
                    let value = packet["change"].clone();
                    let saved = tokio::task::spawn_blocking(move || {
                        let change =
                            serde_json::from_value(value).context("Invalid planner setting")?;
                        opts.save_review_change(change)?;
                        Ok::<_, anyhow::Error>(change)
                    })
                    .await?;
                    match saved {
                        Ok(change) => self.update_planner_review(change).await?,
                        Err(error) => {
                            self.send(
                                json!({"kind":"planner_setting_error","message":error.to_string()}),
                            )
                            .await?
                        }
                    }
                }
                "submit_text" if self.opts.ui && self.planner.is_some() && *self.ready.borrow() => {
                    if let Some(text) = packet["text"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        self.submit_text(text).await?;
                    }
                }
                "dc_closed" => {
                    self.trace.record("channel", &json!({"state":"closed"}));
                    self.disconnected("Data channel closed");
                    break;
                }
                "sent" => {
                    self.trace.record("out", &packet["event"]);
                    if packet["event"]["type"] == "audio_clear" {
                        commands
                            .try_send(Command::AudioClear)
                            .context("Input queue full")?;
                    }
                }
                "clear_overlay" => {
                    self.freshness.capture.clear_banner();
                    commands
                        .try_send(Command::LocalClearOverlay)
                        .context("Input queue full")?;
                }
                "confirm_response" => {
                    if let (Some(id), Some(approved)) =
                        (packet["command_id"].as_str(), packet["approved"].as_bool())
                    {
                        self.confirm.resolve(Some(id), approved);
                    }
                }
                "dc_recv" => {
                    let raw = packet["raw"].as_str().context("Missing channel payload")?;
                    let event: Value = serde_json::from_str(raw)?;
                    let kind = event["type"].as_str().context("Missing event type")?;
                    if kind.starts_with("memory.")
                        && let Some(link) = &self.memory
                    {
                        let requested = kind == "memory.history.request";
                        let replies = link.receive(event).await?;
                        if requested && replies.is_empty() {
                            deadline = Some(tokio::time::Instant::now() + Duration::from_secs(3));
                        }
                        if self.send_memory_replies(replies).await? {
                            sent_history_page = true;
                            deadline = None;
                            if let Some(text) = draft.take() {
                                self.event(protocol::text_event(&text)).await?;
                            }
                        }
                        continue;
                    }
                    let raw = if kind == "session.created"
                        && let Some(link) = &self.memory
                    {
                        link.receive(event.clone()).await?;
                        if let Some(text) = link.take_draft() {
                            if sent_history_page {
                                self.event(protocol::text_event(&text)).await?;
                            } else {
                                draft = Some(text);
                                deadline =
                                    Some(tokio::time::Instant::now() + Duration::from_millis(1500));
                            }
                        }
                        // A session echo may include the snapshot from our offer.
                        self.trace.record("in", &json!({"type":kind}));
                        "[task memory enabled]"
                    } else {
                        self.trace.record("in", &event);
                        raw
                    };
                    if kind == "telemetry.frame" {
                        continue;
                    }
                    if matches!(
                        kind,
                        "computer.label.updated"
                            | "annotations.clear"
                            | "input.accepted"
                            | "computer.safety.started"
                            | "computer.safety.finished"
                            | "computer.confirm.cancel"
                    ) {
                        self.touch();
                    }
                    let elapsed = self.start.elapsed().as_secs_f64();
                    println!(
                        "[{elapsed:5.2}s] [SKYDIVE -> CLIENT] {}: {}",
                        marker_text(kind),
                        marker_text(&raw.chars().take(500).collect::<String>())
                    );
                    if kind != "computer.commands" {
                        self.debug(format_args!("Received {}", marker_text(kind)));
                    }
                    let command = match kind {
                        "error" if !*self.ready.borrow() => {
                            bail!("{}", protocol::startup_error(&event["error"]));
                        }
                        "session.created" => {
                            self.ready.send_replace(true);
                            self.notify(SessionEvent::State(ConnectionState::Connected));
                            self.notify(SessionEvent::Log("Connected to Skydive".into()));
                            continue;
                        }
                        "session.closed" => {
                            let reason = event["reason"].as_str().unwrap_or_default();
                            if reason.is_empty() {
                                self.disconnected("Session closed");
                            } else {
                                self.disconnected(format_args!("Session closed ({reason})"));
                                self.notify(SessionEvent::Log(format!("Session closed: {reason}")));
                            }
                            ensure!(
                                !reason.ends_with("_error"),
                                "Skydive closed the session ({reason})"
                            );
                            break;
                        }
                        "input.accepted" => {
                            if let Some(planner) = &self.planner
                                && let Some(id) = event["client_event_id"].as_str()
                                && planner.accepted(id)
                            {
                                self.refresh_planner_activity(planner).await?;
                            }
                            continue;
                        }
                        "computer.commands" => {
                            batch_seq += 1;
                            if let Some(updates) = event["updates"].as_array() {
                                for (idx, update) in updates.iter().enumerate() {
                                    if update["op"] == "ready"
                                        && update["command"]["type"].as_str()
                                            == Some("computer.confirm.cancel")
                                    {
                                        let target = confirm_cancel_target(&update["command"]);
                                        self.confirm.cancel((batch_seq, idx), target.as_deref());
                                    }
                                }
                            }
                            Command::RemoteBatch {
                                received,
                                actions,
                                seq: batch_seq,
                                event,
                                ingress,
                                directive: self.planner.as_ref().and_then(|p| p.directive_id()),
                            }
                        }
                        "computer.confirm.cancel" => {
                            batch_seq += 1;
                            let target = confirm_cancel_target(&event);
                            self.confirm.cancel((batch_seq, 0), target.as_deref());
                            Command::Status {
                                text: String::new(),
                                kind: StatusKind::Message(Tone::Info),
                            }
                        }
                        "annotations.clear" => Command::RemoteClear { ingress },
                        "computer.label.updated" => {
                            let text = ["title", "text", "label"]
                                .iter()
                                .find_map(|k| event[*k].as_str())
                                .unwrap_or_default();
                            if let Some(planner) = &self.planner
                                && planner.label(text)
                            {
                                self.refresh_planner_activity(planner).await?;
                            }
                            Command::Status {
                                text: text.to_owned(),
                                kind: StatusKind::Message(Tone::Info),
                            }
                        }
                        "computer.safety.started" => {
                            if let Some(planner) = &self.planner {
                                planner.safety_started();
                            }
                            Command::Status {
                                text: "Safety check…".into(),
                                kind: StatusKind::SafetyCheck,
                            }
                        }
                        "computer.safety.finished" => {
                            let blocked = event["outcome"] == "blocked";
                            if let Some(planner) = &self.planner {
                                planner.safety_finished(blocked);
                                if blocked {
                                    self.confirm.resolve(None, false);
                                    self.planner_notice(
                                        "Safety check blocked work. Type a new goal to continue.",
                                    )
                                    .await?;
                                }
                            }
                            if blocked {
                                let why = event["explanation"].as_str().unwrap_or("Action blocked");
                                Command::Status {
                                    text: format!("Blocked: {why}"),
                                    kind: StatusKind::SafetyBlocked,
                                }
                            } else {
                                Command::Status {
                                    text: String::new(),
                                    kind: StatusKind::SafetyFinished,
                                }
                            }
                        }
                        _ => continue,
                    };
                    ensure!(
                        *self.ready.borrow(),
                        "Received a command before session.created"
                    );
                    commands
                        .try_send(command)
                        .context("Command backlog exceeded")?;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn confirm_command(
        &self,
        backend: &mut Backend,
        id: &str,
        seq: (u64, usize),
        cmd: &Value,
    ) -> Result<bool> {
        let request = ConfirmRequest::from_command(id, cmd);
        let rx = match self.confirm.register(id, seq) {
            Ok(rx) => rx,
            Err(_) => {
                self.trace.record(
                    "confirm_result",
                    &json!({"command_id": id, "outcome": ConfirmOutcome::Canceled.as_str()}),
                );
                bail!("Confirmation canceled");
            }
        };
        let mut guard = ConfirmGuard {
            confirm: &self.confirm,
            command_id: id.to_owned(),
            observer: self.observer.as_ref(),
            chrome_outgoing: self.is_chrome_ui().then_some(&self.outgoing),
            active: true,
        };
        self.trace.record(
            "confirm_prompt",
            &json!({"command_id": id, "title": request.title, "detail": request.detail}),
        );
        backend
            .status(&format!("Confirm: {}", request.title), Tone::Warning)
            .await;
        self.notify(SessionEvent::ConfirmPrompt(Some(request.clone())));
        if self.opts.interactive {
            println!("[CONFIRM] {}", marker_text(&request.title));
            if let Some(detail) = &request.detail {
                for line in detail.lines() {
                    println!("[CONFIRM] {}", marker_text(line));
                }
            }
            println!("[CONFIRM] Type /allow (or y) to allow, or /deny (or n) to deny.");
        }
        if self.is_chrome_ui() {
            self.send(json!({
                "kind": "confirm_request",
                "command_id": request.command_id,
                "title": request.title,
                "detail": request.detail,
            }))
            .await?;
        }
        let outcome = match timeout(self.confirm_timeout, rx).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(_)) => ConfirmOutcome::Canceled,
            Err(_) => ConfirmOutcome::TimedOut,
        };
        guard.disarm();
        self.confirm.clear(id);
        self.notify(SessionEvent::ConfirmPrompt(None));
        if self.is_chrome_ui() {
            let _ = self
                .send(json!({"kind": "confirm_clear", "command_id": id}))
                .await;
        }
        backend.status("", Tone::Info).await;
        self.trace.record(
            "confirm_result",
            &json!({"command_id": id, "outcome": outcome.as_str()}),
        );
        match outcome {
            ConfirmOutcome::Approved => {
                let summary = format!("Allowed: {}", request.title);
                if self.opts.transport() == Transport::Rust {
                    println!("[CONFIRM] {}", marker_text(&summary));
                }
                self.notify(SessionEvent::Log(summary));
                Ok(false)
            }
            ConfirmOutcome::Denied => bail!("Confirmation denied by user"),
            ConfirmOutcome::Canceled => bail!("Confirmation canceled"),
            ConfirmOutcome::TimedOut => bail!("Confirmation timed out"),
        }
    }

    async fn watch_local_input(&self) -> Result<()> {
        match &self.takeover {
            Some(guard) => {
                guard
                    .watch(|active| self.notify(SessionEvent::LocalInput(active)))
                    .await
            }
            None => std::future::pending().await,
        }
    }

    async fn local_input(&self) {
        match &self.takeover {
            Some(guard) => guard.release.notified().await,
            None => std::future::pending().await,
        }
    }

    async fn apply_action_change(
        &self,
        backend: &mut Backend,
        changes: &mut watch::Receiver<ActionState>,
    ) -> Result<()> {
        // A pause and resume can coalesce while a command is in flight.
        backend.release_inputs().await?;
        let paused = changes.borrow_and_update().paused;
        self.notify(SessionEvent::ActionsPaused(paused));
        Ok(())
    }

    async fn commands(
        &self,
        backend: &mut Backend,
        mut queue: mpsc::Receiver<Command>,
        interactive_confirm: bool,
    ) -> Result<()> {
        let mut executed = HashSet::new();
        let mut streaming = HashMap::new();
        let mut approved: Option<Instant> = None;
        let mut steered = false;
        let mut changes = self.actions.subscribe();
        if changes.borrow().paused {
            changes.mark_changed();
        }
        let mut polling_since = None;
        loop {
            let command = tokio::select! {
                biased;
                Ok(()) = changes.changed() => {
                    polling_since = None;
                    self.apply_action_change(backend, &mut changes).await?;
                    continue;
                }
                _ = self.local_input() => {
                    polling_since = None;
                    backend.release_inputs().await?;
                    continue;
                }
                Some(()) = futures_util::future::OptionFuture::from(
                    self.planner.as_ref().map(|planner| planner.release.notified())
                ) => {
                    polling_since = None;
                    backend.release_inputs().await?;
                    continue;
                }
                command = queue.recv() => command,
            };
            let Some(command) = command else { break };
            match command {
                Command::Status { text, kind } => {
                    let tone = kind.tone();
                    backend.display_status(&text, kind).await;
                    self.notify(SessionEvent::Status { text, tone });
                }
                Command::RemoteClear { .. } | Command::LocalClearOverlay => {
                    if let Command::RemoteClear { ingress } = command
                        && !self.freshness.is_current(0)
                        && let Err(error) = self.freshness.authorize(ingress)
                    {
                        let message = format!("Ignored annotations.clear: {error}");
                        log(self.trace, &message);
                        self.notify(SessionEvent::Log(message));
                        continue;
                    }
                    if backend.screen.ink {
                        let mut speech = self.speech.lock().await;
                        backend
                            .execute(&json!({"type":"annotations.clear"}))
                            .await?;
                        self.cancel_speech(&mut speech);
                        self.notify(SessionEvent::Cleared);
                    }
                }
                Command::AudioClear => {
                    let mut speech = self.speech.lock().await;
                    self.cancel_speech(&mut speech);
                }
                Command::RemoteBatch {
                    received,
                    actions,
                    seq,
                    event,
                    ingress,
                    directive,
                } => {
                    let mut results = Vec::new();
                    let mut stop = false;
                    let mut batch_denied = false;
                    let mut batch_failed = false;
                    let updates = event["updates"]
                        .as_array()
                        .context("Missing command updates")?;
                    for (idx, update) in updates.iter().enumerate() {
                        if update["op"] != "ready" {
                            // A streamed command can span a pause or directive change.
                            // Deltas may omit the command type, including for waits.
                            if (self.planner.is_some()
                                || self.opts.idle_timeout().is_some()
                                || self.opts.can_pause_actions()
                                || self.takeover.is_some())
                                && matches!(update["op"].as_str(), Some("begin" | "delta"))
                                && let Some(id) = update["command_id"].as_str()
                                && !executed.contains(id)
                            {
                                let (_, active, _) =
                                    streaming.entry(id.to_owned()).or_insert_with(|| {
                                        (directive.clone(), false, (actions, received))
                                    });
                                if let Some(kind) = update["command"]["type"].as_str() {
                                    *active = !matches!(kind, "computer.wait" | "computer.sleep");
                                }
                                if *active {
                                    self.touch();
                                }
                            }
                            continue;
                        }
                        let id = update["command_id"]
                            .as_str()
                            .context("Missing command id")?;
                        if !executed.insert(id.to_owned()) {
                            continue;
                        }
                        let arrived = received;
                        let (superseded, (started, received)) = streaming
                            .remove(id)
                            .map_or((false, (actions, received)), |(start, _, first)| {
                                (start != directive, first)
                            });
                        let cmd = &update["command"];
                        let kind = cmd["type"].as_str().unwrap_or_default();
                        let working = self.opts.idle_timeout().is_some()
                            && !matches!(kind, "computer.wait" | "computer.sleep");
                        if working {
                            self.set_working(true);
                        }
                        // `stop` finishes a request, `hangup` ends the session.
                        let ended = stop;
                        let finished = kind == "computer.stop";
                        stop |= kind == "computer.hangup"
                            || finished && !self.opts.accepts_follow_ups();
                        if finished && !stop {
                            // Ending a session releases anything still held.
                            backend.release_inputs().await?;
                        }
                        let reply = ink::is_reply(cmd);
                        let planner_reply =
                            self.planner.is_some() && planner_reply_text(cmd).is_some();
                        let speech = if ink::is_drawing(kind) && !planner_reply {
                            Some(self.speech.lock().await)
                        } else {
                            None
                        };
                        let authorized = self.freshness.authorize(ingress);
                        if authorized.is_err() {
                            backend.discard_pending_gesture();
                        }
                        let action = backend.action_request(cmd);
                        let always_allowed = matches!(
                            kind,
                            "computer.release"
                                | "computer.hangup"
                                | "computer.stop"
                                | "computer.confirm.cancel"
                        );
                        let held = self
                            .planner
                            .as_ref()
                            .is_some_and(|p| !p.permits(directive.as_deref()));
                        if held {
                            backend.release_inputs().await?;
                        }
                        if changes.has_changed()? {
                            self.apply_action_change(backend, &mut changes).await?;
                        }
                        let authorized = if changes.borrow().permits(started) {
                            authorized
                        } else {
                            Err(anyhow!("Skipped across a local pause"))
                        };
                        // Independent polls can arrive faster than their requested sleep.
                        // Count overlapping time only within a run of sleep-only batches.
                        let already_waited = if kind == "computer.sleep"
                            && updates.len() == 1
                            && !backend.has_holds()
                        {
                            let start = *polling_since.get_or_insert_with(Instant::now);
                            arrived.max(start).elapsed()
                        } else {
                            polling_since = None;
                            Duration::ZERO
                        };
                        let drawing = ink::is_drawing(kind);
                        let is_wait = matches!(kind, "computer.wait" | "computer.sleep");
                        let began = Instant::now();
                        let result = if (held || superseded) && !always_allowed && !is_wait {
                            Err(anyhow!("Waiting for an accepted planner directive"))
                        } else if batch_denied && !always_allowed {
                            Err(anyhow!("Skipped after unapproved confirmation"))
                        } else if ended && !drawing && !always_allowed {
                            Err(anyhow!("Skipped after the session ended"))
                        } else if batch_failed && !drawing && !always_allowed {
                            Err(anyhow!("Skipped after failed command in batch"))
                        } else if kind == "computer.confirm" {
                            // The approval dialog can stay open for minutes.
                            if self.takeover.is_some() {
                                backend.release_inputs().await?;
                            }
                            if let Some(planner) = &self.planner {
                                planner.confirmation_started();
                            }
                            let res = if authorized.is_ok() {
                                if interactive_confirm {
                                    self.confirm_command(backend, id, (seq, idx), cmd).await
                                } else {
                                    backend.execute_command(cmd, Duration::ZERO).await
                                }
                            } else {
                                authorized.map(|_| false)
                            };
                            if res.is_ok()
                                && let Some(guard) = &self.takeover
                            {
                                // The approving click must not reject the work it approved,
                                // so later commands count from when control came back.
                                let limit =
                                    self.opts.loaded_config.input_grace() + APPROVAL_SETTLE_LIMIT;
                                approved = guard.settled(limit).await.or(approved);
                            }
                            if let Some(planner) = &self.planner
                                && planner.confirmation_finished(res.is_ok())
                            {
                                self.planner_notice(
                                    "Confirmation was not granted. Type a new goal to continue.",
                                )
                                .await?;
                            }
                            res
                        } else if authorized.is_ok() || always_allowed {
                            if planner_reply {
                                Ok(false)
                            } else if self.takeover.is_some() && is_wait {
                                tokio::select! {
                                    _ = self.local_input() => {
                                        backend.release_inputs().await?;
                                        Err(LocalInput.into())
                                    }
                                    result = backend.execute_command(cmd, already_waited) => result,
                                }
                            } else {
                                let received = approved.map_or(received, |at| at.max(received));
                                let permit = Permit::new(self.takeover.as_ref(), received);
                                let result = backend
                                    .execute_with_permit(cmd, permit, already_waited)
                                    .await;
                                batch_failed |= !drawing
                                    && !always_allowed
                                    && action.is_none()
                                    && result.as_ref().is_err_and(|e| !e.is::<LocalInput>());
                                result
                            }
                        } else {
                            authorized.map(|_| false)
                        };
                        batch_denied |= kind == "computer.confirm" && result.is_err();
                        if changes.has_changed()? {
                            self.apply_action_change(backend, &mut changes).await?;
                        }
                        if working {
                            self.set_working(false);
                        }
                        results.push(protocol::result(id, self.start, result.is_ok()));
                        if !is_wait || result.is_err() {
                            self.debug(format_args!(
                                "{} {} in {} ms",
                                command_summary(cmd),
                                if result.is_ok() {
                                    "succeeded"
                                } else {
                                    "failed"
                                },
                                began.elapsed().as_millis()
                            ));
                        }
                        let reply_text = if reply {
                            // Keep X11 placement instructions out of the planner, bar, logs, and speech.
                            #[cfg(target_os = "linux")]
                            {
                                let strip_x11 = self.opts.replies.is_some()
                                    || (self.opts.bar && backend.capture.is_x11());
                                cmd["text"].as_str().map(|text| {
                                    if strip_x11 {
                                        ink::x11_caption_text(text)
                                    } else {
                                        text
                                    }
                                })
                            }
                            #[cfg(not(target_os = "linux"))]
                            {
                                cmd["text"].as_str()
                            }
                        } else {
                            None
                        };
                        if !superseded
                            && let Some(planner) = &self.planner
                            && planner.command(
                                directive.as_deref(),
                                kind,
                                result.is_ok(),
                                reply_text,
                            )
                        {
                            self.refresh_planner_activity(planner).await?;
                        }
                        match (result, action) {
                            (Err(e), _) if e.is::<LocalInput>() => {
                                let message =
                                    format!("Skipped {kind}: you were using the computer");
                                self.trace
                                    .record("skipped", &json!({"command_id":id,"message":message}));
                                log(self.trace, &message);
                                self.notify(SessionEvent::Log(message.clone()));
                                if self.opts.ui {
                                    self.send(json!({"kind":"log","message":message})).await?;
                                }
                            }
                            (Err(e), _) => {
                                let message = format!("{kind}: {e:#}");
                                eprintln!("[COMMAND FAILED] {message}");
                                self.trace
                                    .record("failure", &json!({"command_id":id,"message":message}));
                                self.notify(SessionEvent::Log(format!(
                                    "Command failed: {message}"
                                )));
                                if self.opts.ui {
                                    self.send(json!({"kind":"failed","message":message}))
                                        .await?;
                                }
                            }
                            (Ok(true), _) => {
                                if let Some(mut readback) = speech {
                                    self.cancel_speech(&mut readback);
                                }
                            }
                            (Ok(false), Some(action)) => {
                                let has_output = backend.capture.has_banner();
                                self.trace.record(
                                    "action",
                                    &json!({"name":action,"has_output":has_output}),
                                );
                                let summary = if has_output {
                                    format!("Ran @ff {action} (output in video)")
                                } else {
                                    format!("Ran @ff {action}")
                                };
                                self.notify(SessionEvent::Log(summary.clone()));
                                if self.opts.ui {
                                    self.send(
                                        json!({"kind":"log","message":format!("[ACTION] {summary}")}),
                                    )
                                    .await?;
                                } else {
                                    println!("[ACTION] {summary}");
                                }
                            }
                            (Ok(false), None) if reply => {
                                let text = reply_text.unwrap_or_default();
                                if self.opts.transport() == Transport::Rust {
                                    println!("[SKYDIVE TEXT] {}", marker_text(text));
                                }
                                if !text.trim().is_empty() {
                                    self.notify(SessionEvent::Reply(text.to_owned()));
                                }
                                if self.opts.speak_labels()
                                    && let Some(mut readback) = speech
                                {
                                    let speaker_device = self.opts.speaker_device();
                                    readback
                                        .get_or_insert_with(|| Readback::start(speaker_device))
                                        .add(text);
                                }
                            }
                            (Ok(false), None) => {}
                        }
                    }
                    if !results.is_empty() {
                        println!(
                            "[{:5.2}s] [CLIENT -> SKYDIVE] computer.command.results ({} cmds)",
                            self.start.elapsed().as_secs_f64(),
                            results.len()
                        );
                        self.event(protocol::acknowledgment(results, backend.modifiers()))
                            .await?;
                    }
                    backend.check_input()?;
                    ensure!(
                        backend.capture.current_epoch().is_some(),
                        "Display unavailable"
                    );
                    if !steered && backend.step == 2 && !self.opts.steer_on_step2.is_empty() {
                        steered = true;
                        self.submit_text(&self.opts.steer_on_step2).await?;
                    }
                    if stop || self.opts.sandbox_task() && backend.step == 3 {
                        if stop {
                            self.disconnected("Remote hangup");
                            println!("[DONE] Session ended by model");
                        } else {
                            println!("[DONE] Both targets clicked");
                        }
                        sleep(Duration::from_millis(250)).await;
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    async fn clear_overlay(&self, renderer: Option<&Renderer>) -> Result<()> {
        let mut speech = self.speech.lock().await;
        self.freshness.capture.clear_banner();
        let result = match renderer {
            Some(renderer) => renderer
                .apply(&json!({"type":"annotations.clear"}))
                .await
                .map(|_| ()),
            None => Ok(()),
        };
        self.cancel_speech(&mut speech);
        result
    }

    async fn set_overlay_visible(&self, renderer: Option<&Renderer>, visible: bool) {
        match renderer {
            Some(renderer) => {
                if let Err(error) = renderer.set_visible(visible).await {
                    eprintln!("[OVERLAY] Visibility change failed: {error:#}");
                }
            }
            None => eprintln!("[OVERLAY] No desktop overlay available"),
        }
    }

    async fn terminal(&self, renderer: Option<Renderer>) -> Result<()> {
        self.ready.subscribe().wait_for(|ready| *ready).await?;
        println!(
            "[READY] Enter an instruction, /allow or /deny for confirmations, /overlay off or /overlay on to hide or show overlay ink, /clear to erase drawings, or /quit to disconnect."
        );
        // A blocking Tokio stdin read would hold runtime shutdown open on SIGINT.
        let (tx, lines) = mpsc::channel(16);
        std::thread::Builder::new()
            .name("terminal".into())
            .spawn(move || {
                for line in io::stdin().lock().lines() {
                    if tx.blocking_send(line).is_err() {
                        break;
                    }
                }
            })?;
        self.terminal_lines(renderer, lines).await
    }

    async fn terminal_lines(
        &self,
        renderer: Option<Renderer>,
        mut lines: mpsc::Receiver<io::Result<String>>,
    ) -> Result<()> {
        while let Some(line) = lines.recv().await {
            match line?.trim() {
                "/quit" => break,
                "/clear" => self.clear_overlay(renderer.as_ref()).await?,
                "/allow" | "/yes" => {
                    if !self.confirm.resolve(None, true) {
                        println!("[CONFIRM] No pending confirmation.");
                    }
                }
                "/deny" | "/no" => {
                    if !self.confirm.resolve(None, false) {
                        println!("[CONFIRM] No pending confirmation.");
                    }
                }
                "" => {}
                text => {
                    if self.confirm.has_pending() {
                        if text.eq_ignore_ascii_case("y") || text.eq_ignore_ascii_case("yes") {
                            self.confirm.resolve(None, true);
                            continue;
                        }
                        if text.eq_ignore_ascii_case("n") || text.eq_ignore_ascii_case("no") {
                            self.confirm.resolve(None, false);
                            continue;
                        }
                    }
                    let mut parts = text.split_whitespace();
                    if parts.next() == Some("/overlay") {
                        match (parts.next(), parts.next()) {
                            (Some("on"), None) => {
                                self.set_overlay_visible(renderer.as_ref(), true).await;
                            }
                            (Some("off"), None) => {
                                self.set_overlay_visible(renderer.as_ref(), false).await;
                            }
                            _ => eprintln!("[OVERLAY] Usage: /overlay on | /overlay off"),
                        }
                    } else {
                        self.submit_text(text).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn control(
        &self,
        mut commands: mpsc::Receiver<ControlCommand>,
        renderer: Option<Renderer>,
        screen: Screen,
    ) -> Result<()> {
        let mut ready = self.ready.subscribe();
        loop {
            let status_closed = async {
                match &renderer {
                    Some(renderer) => renderer.status_closed().await,
                    None => std::future::pending().await,
                }
            };
            let command = tokio::select! {
                command = commands.recv() => command,
                () = status_closed => {
                    self.notify(SessionEvent::Status {
                        text: String::new(),
                        tone: Tone::Info,
                    });
                    continue;
                }
            };
            let Some(command) = command else { break };
            self.touch();
            match command {
                ControlCommand::BarInput => {}
                ControlCommand::PauseActions(paused) => {
                    if !self.opts.can_pause_actions() {
                        continue;
                    }
                    self.actions
                        .send_if_modified(|state| state.set_paused(paused));
                    if paused {
                        self.confirm.resolve(None, false);
                    }
                }
                ControlCommand::Disconnect => break,
                ControlCommand::Mic(enabled) => {
                    self.send(json!({"kind":"mic","enabled":enabled})).await?;
                }
                ControlCommand::SetOverlayVisible(visible) => match &renderer {
                    Some(renderer) => match renderer.set_visible(visible).await {
                        Ok(()) => {
                            self.notify(SessionEvent::OverlayVisible(visible));
                            self.notify(SessionEvent::Status {
                                text: if visible {
                                    "Overlay ink shown".into()
                                } else {
                                    "Overlay ink hidden".into()
                                },
                                tone: Tone::Info,
                            });
                        }
                        Err(e) => {
                            self.notify(SessionEvent::OverlayVisible(!visible));
                            self.notify(SessionEvent::Log(format!(
                                "Overlay visibility failed: {e:#}"
                            )));
                        }
                    },
                    None => {
                        self.notify(SessionEvent::OverlayVisible(!visible));
                        self.notify(SessionEvent::Log(
                            "Overlay visibility failed: no desktop overlay available".into(),
                        ));
                    }
                },
                ControlCommand::ClearOverlay => {
                    if let Err(e) = self.clear_overlay(renderer.as_ref()).await {
                        self.notify(SessionEvent::Log(format!("Clear overlay failed: {e:#}")));
                    } else if let Some(renderer) = &renderer {
                        let _ = renderer.status("", Tone::Info).await;
                    }
                    self.notify(SessionEvent::Cleared);
                }
                ControlCommand::DismissStatus => {
                    // X11 shows safety notices separately from other statuses.
                    if let Some(renderer) = &renderer
                        && let Err(e) = renderer
                            .display_status("", StatusKind::SafetyFinished)
                            .await
                    {
                        self.notify(SessionEvent::Log(format!(
                            "Dismissing notice failed: {e:#}"
                        )));
                    }
                }
                #[cfg(target_os = "linux")]
                ControlCommand::Typewriter(enabled) => {
                    if let Some(renderer) = &renderer
                        && let Err(e) = renderer.set_typewriter(enabled).await
                    {
                        self.notify(SessionEvent::Log(format!(
                            "Updating reply animation failed: {e:#}"
                        )));
                    }
                }
                ControlCommand::TestOverlay => {
                    let result = match &renderer {
                        Some(renderer) => demo::draw_sample_overlay(renderer, screen).await,
                        None => Err(anyhow::anyhow!("no desktop overlay available")),
                    };
                    self.notify(SessionEvent::Log(match result {
                        Ok(()) => "Drew test overlay on active session".into(),
                        Err(e) => format!("Overlay test failed: {e:#}"),
                    }));
                }
                ControlCommand::SubmitText(text) => {
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    if !*ready.borrow() && ready.wait_for(|r| *r).await.is_err() {
                        break;
                    }
                    self.submit_text(trimmed).await?;
                }
                ControlCommand::PlannerReview(change) => {
                    self.update_planner_review(change).await?;
                }
                ControlCommand::UpdateSessionContext(context) => {
                    if !*ready.borrow() && ready.wait_for(|r| *r).await.is_err() {
                        break;
                    }
                    let trimmed = context.trim();
                    self.update_session_context(trimmed).await?;
                    let summary = if trimmed.is_empty() {
                        "Injected cleared session context".to_owned()
                    } else {
                        "Injected updated session context".to_owned()
                    };
                    self.notify(SessionEvent::Log(summary));
                }
                ControlCommand::ConfirmResponse {
                    command_id,
                    approved,
                } => {
                    self.confirm.resolve(Some(&command_id), approved);
                }
            }
        }
        Ok(())
    }

    async fn startup(&self) -> Result<()> {
        let mut ready = self.ready.subscribe();
        timeout(self.startup_timeout, ready.wait_for(|r| *r))
            .await
            .map_err(|_| {
                let base = "No session.created message within 8 seconds";
                anyhow!("{}", self.ice.lock().unwrap().format_startup_error(base))
            })??;
        std::future::pending().await
    }

    #[cfg(test)]
    pub(crate) fn test_delivery(
        &self,
        epoch: u64,
        revision: u64,
    ) -> (Delivery, oneshot::Receiver<bool>) {
        let (completed, wait) = oneshot::channel();
        (
            Delivery {
                epoch,
                revision,
                freshness: self.freshness.clone(),
                completed,
                sample: None,
            },
            wait,
        )
    }

    pub async fn run(
        self,
        backend: &mut Backend,
        input: mpsc::Receiver<StampedPacket>,
    ) -> Result<()> {
        self.run_with_control(backend, input, None).await
    }

    pub async fn run_with_control(
        self,
        backend: &mut Backend,
        input: mpsc::Receiver<StampedPacket>,
        control: Option<mpsc::Receiver<ControlCommand>>,
    ) -> Result<()> {
        #[cfg(windows)]
        let _listener = self
            .takeover
            .as_ref()
            .map(|guard| {
                crate::backend::takeover::win32::Listener::start(
                    guard.clone(),
                    self.opts.loaded_config.input_grace(),
                )
            })
            .transpose()?;
        let (send, commands) = mpsc::channel(256);
        let renderer = backend.renderer.clone();
        let control_renderer = renderer.clone();
        let screen = backend.screen;
        let has_control = control.is_some();
        let planning = self.planner.as_ref().map(|p| Box::pin(p.run(&self)));
        let interactive_confirm = self.interactive_confirm_enabled(has_control);
        let control_fut = async {
            match control {
                Some(rx) => self.control(rx, control_renderer, screen).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            result = self.receive(input, send) => result,
            result = self.commands(backend, commands, interactive_confirm) => result,
            result = async {
                #[cfg(target_os="linux")]
                return self.freshness.capture.x11_layout_changed().await;
                #[cfg(not(target_os="linux"))]
                std::future::pending().await
            } => result,
            result = self.frames() => result,
            result = self.watch_local_input() => result,
            Some(result) = futures_util::future::OptionFuture::from(planning) => result,
            result = self.startup(), if self.opts.transport()==Transport::Rust => result,
            result = self.idle_disconnect(), if self.opts.idle_timeout().is_some() => result,
            result = self.terminal(renderer), if self.opts.interactive => result,
            result = control_fut, if has_control => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::capture::Source;
    use clap::Parser;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    async fn receive(peer: &Peer, event: Value) -> Result<()> {
        peer.incoming
            .send(json!({"kind":"dc_recv","raw":event.to_string()}))
            .await?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn task_memory_sends_the_prompt_once_if_history_arrives_late() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mem_dir = dir.path().join("task-memory");
        let opts = Options::parse_from(["freefall", "--task-memory", "--prompt", "new question"]);
        let backend = Backend::open(&opts).await?;
        let trace = Trace::default();
        let key = "test".to_owned();
        {
            let first = crate::task_memory::Link::default();
            first
                .prepare(mem_dir.clone(), key.clone(), json!({}))
                .await?;
            first
                .receive(json!({
                    "type": "memory.update", "update": {"base_revision":0, "update_id":"a"}
                }))
                .await?;
        }

        let (session, incoming, mut peer) = pair(&opts, &trace, &backend.capture);
        let memory = session.memory.as_ref().unwrap();
        memory
            .prepare(mem_dir, key, backend.screen.session(&opts))
            .await?;
        let (tx, _rx) = mpsc::channel(2);
        let service = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Some(Packet::Json(prompt)) = peer.outgoing.recv().await else {
                bail!("missing prompt")
            };
            assert_eq!(prompt["event"]["text"], "new question");
            receive(
                &peer,
                json!({
                    "type": "memory.history.request", "page_index": 0, "origin_revision": 1,
                }),
            )
            .await?;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<_, anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.receive(incoming, tx), service)
        })
        .await??;
        let Packet::Json(page) = peer.outgoing.try_recv()? else {
            bail!("missing late page")
        };
        assert_eq!(page["event"]["type"], "memory.history.page");
        assert!(peer.outgoing.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn task_memory_session_roundtrip_over_both_transports() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mem_dir = dir.path().join("task-memory");
        let path = dir.path().join("trace.jsonl");
        let trace = Trace::open(Some(&path))?;
        for (index, transport) in ["rust", "chrome"].into_iter().enumerate() {
            let opts = Options::parse_from([
                "freefall",
                "--task-memory",
                "--transport",
                transport,
                "--prompt",
                "new question",
            ]);
            let backend = Backend::open(&opts).await?;
            let (session, incoming, mut peer) = pair(&opts, &trace, &backend.capture);
            let offer = session
                .memory
                .as_ref()
                .unwrap()
                .prepare(
                    mem_dir.clone(),
                    "test".into(),
                    backend.screen.session(&opts),
                )
                .await?;
            assert_eq!(offer["state_snapshot"]["revision"], index);
            if index == 0 {
                assert!(offer["input"][0]["submission_id"].is_string());
            } else {
                assert!(offer.get("input").is_none());
            }
            let (tx, mut rx) = mpsc::channel(2);
            receive(
                &peer,
                json!({
                    "type": "session.created",
                    "session": {"state_revision":index, "state_snapshot":{"tasks":[{"title":"private"}]}}
                }),
            )
            .await?;
            if index == 0 {
                receive(
                    &peer,
                    json!({
                        "type": "memory.update",
                        "update": {
                            "base_revision": 0, "update_id": "a",
                            "upsert_items": [{"id":"sealed","created":1,"ciphertext":"private"}]
                        }
                    }),
                )
                .await?;
            } else {
                receive(
                    &peer,
                    json!({
                        "type": "memory.history.request",
                        "page_index": 0, "origin_revision": 1, "stream": "gzip-binary-v1"
                    }),
                )
                .await?;
            }
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            session.receive(incoming, tx).await?;
            let Packet::Json(reply) = peer.outgoing.try_recv()? else {
                panic!("expected memory response")
            };
            if index == 0 {
                assert_eq!(reply["event"]["type"], "memory.updated");
            } else {
                assert_eq!(reply["kind"], "dc_binary");
                let Packet::Json(message) = peer.outgoing.try_recv()? else {
                    panic!("expected deferred question")
                };
                assert_eq!(message["event"]["type"], "input.text.append");
                assert_eq!(message["event"]["text"], "new question");
                assert!(peer.outgoing.try_recv().is_err());
            }
            assert!(rx.try_recv().is_err());
        }
        let recorded = std::fs::read_to_string(path)?;
        assert!(recorded.contains("session.created"));
        assert!(!recorded.contains("private"));
        assert!(!recorded.contains("memory.update"));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn task_memory_sends_prompt_immediately_if_history_preceded_session_created() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let mem_dir = dir.path().join("task-memory");
        let opts = Options::parse_from(["freefall", "--task-memory", "--prompt", "early page"]);
        let backend = Backend::open(&opts).await?;
        let trace = Trace::default();
        let key = "early".to_owned();
        {
            let first = crate::task_memory::Link::default();
            first
                .prepare(mem_dir.clone(), key.clone(), json!({}))
                .await?;
            first
                .receive(json!({
                    "type": "memory.update", "update": {"base_revision": 0, "update_id": "a"}
                }))
                .await?;
        }

        let (session, incoming, mut peer) = pair(&opts, &trace, &backend.capture);
        session
            .memory
            .as_ref()
            .unwrap()
            .prepare(mem_dir, key, backend.screen.session(&opts))
            .await?;
        let (tx, _rx) = mpsc::channel(2);
        receive(
            &peer,
            json!({
                "type": "memory.history.request", "page_index": 0, "origin_revision": 1,
            }),
        )
        .await?;
        receive(&peer, json!({"type": "session.created"})).await?;
        peer.incoming.send(json!({"kind": "dc_closed"})).await?;
        session.receive(incoming, tx).await?;
        let Packet::Json(page) = peer.outgoing.try_recv()? else {
            bail!("missing page")
        };
        assert_eq!(page["event"]["type"], "memory.history.page");
        let Packet::Json(prompt) = peer.outgoing.try_recv()? else {
            bail!("missing prompt")
        };
        assert_eq!(prompt["event"]["type"], "input.text.append");
        assert_eq!(prompt["event"]["text"], "early page");
        assert!(peer.outgoing.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn task_memory_disabled_leaves_memory_events_traced_and_inert() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("trace.jsonl");
        let trace = Trace::open(Some(&path))?;
        let opts = Options::parse_from(["freefall"]);
        let backend = Backend::open(&opts).await?;
        let (session, incoming, mut peer) = pair(&opts, &trace, &backend.capture);
        assert!(session.memory.is_none());
        let (tx, mut rx) = mpsc::channel(2);
        receive(&peer, json!({"type": "session.created"})).await?;
        receive(
            &peer,
            json!({"type": "memory.update", "update": {"base_revision": 0, "update_id": "a"}}),
        )
        .await?;
        peer.incoming.send(json!({"kind": "dc_closed"})).await?;
        session.receive(incoming, tx).await?;
        assert!(peer.outgoing.try_recv().is_err());
        assert!(rx.try_recv().is_err());
        let recorded = std::fs::read_to_string(path)?;
        assert!(recorded.contains("memory.update"));
        Ok(())
    }

    #[tokio::test]
    async fn ending_the_session_blocks_later_input_in_the_same_batch() -> Result<()> {
        for (args, kind, click_allowed) in [
            (&["--interactive", "--no-mic"][..], "computer.hangup", false),
            (&["--prompt", "x", "--no-mic"], "computer.stop", false),
            (&["--interactive", "--no-mic"], "computer.stop", true),
        ] {
            let opts = Options::parse_from([&["freefall"], args].concat());
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            let (session, _, mut peer) = pair(&opts, &trace, &backend.capture);
            let (observer, mut events) = mpsc::unbounded_channel();
            let session = session.with_observer(observer);
            session.freshness.record_delivery(0);
            let (tx, rx) = mpsc::channel(1);
            tx.send(Command::RemoteBatch {
                received: Instant::now(),
                actions: ActionState::default(),
                directive: None,
                seq: 1,
                ingress: Some(0),
                event: json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"end","command":{"type":kind}},
                    {"op":"ready","command_id":"late","command":{"type":"computer.click","x":100,"y":100}},
                    {"op":"ready","command_id":"target","command":{"type":"computer.click","x":310,"y":360}},
                    {"op":"ready","command_id":"answer","command":{"type":"text1","points":[[64,32]],"text":"All done"}},
                    {"op":"ready","command_id":"release","command":{"type":"computer.release"}}
                ]}),
            })
            .await?;
            drop(tx);
            session.commands(&mut backend, rx, false).await?;
            check_results(
                &next_acknowledgment(&mut peer).await?,
                &[
                    ("end", true),
                    ("late", click_allowed),
                    ("target", click_allowed),
                    ("answer", true),
                    ("release", true),
                ],
            );
            assert_eq!(backend.step, if click_allowed { 2 } else { 1 });
            let events: Vec<_> = std::iter::from_fn(|| events.try_recv().ok()).collect();
            assert!(
                events
                    .iter()
                    .any(|e| matches!(e, SessionEvent::Reply(text) if text == "All done"))
            );
            let skipped = events
                .iter()
                .filter(|e| matches!(e, SessionEvent::Log(text) if text.ends_with("Skipped after the session ended")))
                .count();
            assert_eq!(skipped, if click_allowed { 0 } else { 2 });
        }
        Ok(())
    }

    #[tokio::test]
    async fn stop_keeps_sessions_open_only_when_the_user_can_follow_up() -> Result<()> {
        for (args, first, stays_open) in [
            (&["--mic"][..], "computer.stop", true),
            (&["--bar", "--no-mic"], "computer.stop", true),
            (&["--interactive", "--no-mic"], "computer.stop", true),
            (&["--ui", "--no-mic"], "computer.stop", true),
            (&["--prompt", "x", "--mic"], "computer.stop", true),
            (&["--prompt", "x"], "computer.stop", false),
            (&["--prompt", "x", "--no-mic"], "computer.stop", false),
            (&["--interactive", "--planner"], "computer.stop", false),
            (&["--mic"], "computer.hangup", false),
            (&["--bar", "--no-mic"], "computer.hangup", false),
        ] {
            let opts = Options::parse_from([&["freefall"], args].concat());
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            backend.use_desktop_input_for_tests();
            backend
                .execute(&json!({"type":"computer.hold","character":"w"}))
                .await?;
            assert!(backend.has_holds());
            let (session, _, mut peer) = pair(&opts, &trace, &backend.capture);
            session.freshness.record_delivery(0);
            let (tx, rx) = mpsc::channel(2);
            for (seq, kind) in [(1, first), (2, "computer.wait")] {
                tx.send(Command::RemoteBatch {
                    received: Instant::now(),
                    actions: ActionState::default(),
                    directive: None,
                    seq,
                    ingress: Some(0),
                    event: json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":kind,"command":{"type":kind,"ms":1}}
                    ]}),
                })
                .await?;
            }
            drop(tx);
            session.commands(&mut backend, rx, false).await?;
            let mut acknowledged = Vec::new();
            while let Ok(packet) = peer.outgoing.try_recv() {
                if let Packet::Json(msg) = packet
                    && msg["event"]["type"] == "computer.command.results"
                {
                    let result = &msg["event"]["results"][0];
                    assert_eq!(result["status"], "succeeded", "{args:?}");
                    acknowledged.push(result["command_id"].as_str().unwrap().to_owned());
                }
            }
            let mut expected = vec![first];
            if stays_open {
                expected.push("computer.wait");
                assert!(!backend.has_holds(), "{args:?} left input held");
            }
            assert_eq!(acknowledged, expected, "{args:?} after {first}");
        }
        Ok(())
    }

    #[tokio::test]
    async fn terminal_toggles_overlay_locally_with_or_without_a_renderer() -> Result<()> {
        use crate::renderer::Request;
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, _, mut peer) = pair(&opts, &trace, &backend.capture);
        for enabled in [true, false] {
            let (renderer, mut requests) = Renderer::channel();
            let (tx, lines) = mpsc::channel(6);
            for line in [
                " /overlay   off ",
                "/overlay bogus",
                "/overlay",
                "/overlay on",
                "/quit",
            ] {
                tx.send(Ok(line.to_owned())).await?;
            }
            let terminal = session.terminal_lines(enabled.then_some(renderer), lines);
            let replies = async {
                let mut changes = Vec::new();
                while let Some(request) = requests.recv().await {
                    let Request::Visible(visible, reply) = request else {
                        panic!("Unexpected renderer request")
                    };
                    changes.push(visible);
                    reply.send(Ok(())).unwrap();
                }
                changes
            };
            let (result, changes) = tokio::join!(terminal, replies);
            result?;
            if enabled {
                assert_eq!(changes, [false, true]);
            } else {
                assert!(changes.is_empty());
            }
            assert!(peer.outgoing.try_recv().is_err());
        }
        // Unsupported sandbox visibility errors are reported locally without disconnecting.
        let sandbox = Renderer::sandbox(false)?;
        assert!(sandbox.set_visible(false).await.is_err());
        let (tx, lines) = mpsc::channel(2);
        tx.send(Ok("/overlay off".to_owned())).await?;
        tx.send(Ok("/quit".to_owned())).await?;
        session.terminal_lines(Some(sandbox), lines).await?;
        assert!(peer.outgoing.try_recv().is_err());
        Ok(())
    }

    #[tokio::test]
    async fn native_stdout_marks_speech_clears_and_disconnects() -> Result<()> {
        const CHILD: &str = "FREEFALL_STDOUT_TEST";
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "session::tests::native_stdout_marks_speech_clears_and_disconnects",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let stdout = String::from_utf8(output.stdout)?;
            let (native, chrome) = stdout
                .split_once("testing --ui")
                .context("Chrome session missing")?;
            let (native, queued) = native.split_once("testing queued clear").unwrap();
            assert_eq!(
                queued
                    .lines()
                    .filter(|s| s.starts_with("[SKYDIVE ") || *s == "acknowledging clear")
                    .collect::<Vec<_>>(),
                [
                    "[SKYDIVE TEXT] queued",
                    "acknowledging clear",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE TEXT] after clear",
                ],
                "{stdout}"
            );
            assert_eq!(
                native
                    .lines()
                    .filter(|s| s.starts_with("[SKYDIVE "))
                    .collect::<Vec<_>>(),
                [
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE TEXT] first",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE TEXT] second [DISCONNECTED] fake",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                    "[SKYDIVE CLEAR]",
                ],
                "{stdout}"
            );
            assert!(!chrome.contains("[SKYDIVE TEXT]"), "{stdout}");
            assert!(!chrome.contains("[SKYDIVE CLEAR]"), "{stdout}");
            assert_eq!(
                native
                    .lines()
                    .filter(|s| s.starts_with("[DISCONNECTED]"))
                    .collect::<Vec<_>>(),
                [
                    "[DISCONNECTED] Data channel closed",
                    "[DISCONNECTED] Session closed",
                    "[DISCONNECTED] Session closed (idle_timeout)",
                    "[DISCONNECTED] Session closed",
                    "[DISCONNECTED] Session closed (server_error)",
                    "[DISCONNECTED] Remote hangup",
                    "[DISCONNECTED] Remote hangup",
                ],
                "{stdout}"
            );
            assert!(!chrome.contains("[DISCONNECTED]"), "{stdout}");
            return Ok(());
        }
        for mode in ["--interactive", "--ui"] {
            println!("testing {mode}");
            let opts = Options::parse_from(["freefall", mode]);
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            {
                let (session, events, peer) = pair(&opts, &trace, &backend.capture);
                peer.incoming.send(json!({"kind":"dc_closed"})).await?;
                drop(peer);
                session.receive(events, mpsc::channel(1).0).await?;
            }
            for event in [
                json!({"type":"session.closed"}),
                json!({"type":"session.closed","reason":"idle_timeout"}),
                json!({"type":"session.closed","reason":""}),
                json!({"type":"session.closed","reason":"server_error"}),
            ] {
                let (session, events, peer) = pair(&opts, &trace, &backend.capture);
                let is_error = event["reason"] == "server_error";
                receive(&peer, event).await?;
                drop(peer);
                let result = session.receive(events, mpsc::channel(1).0).await;
                if is_error {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "Skydive closed the session (server_error)"
                    );
                } else {
                    result?;
                }
            }
            // Hangup followed immediately by session.closed and dc_closed must emit [DISCONNECTED] once.
            {
                let hangup_opts = if opts.transport() == Transport::Rust {
                    Options::parse_from(["freefall"])
                } else {
                    opts.clone()
                };
                let (session, events, mut peer) = pair(&hangup_opts, &trace, &backend.capture);
                session.freshness.record_delivery(0);
                let driver = async {
                    receive(&peer, json!({"type":"session.created"})).await?;
                    let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                        panic!("expected initial frame")
                    };
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    receive(
                        &peer,
                        json!({"type":"computer.commands","updates":[
                            {"op":"ready","command_id":"hangup-once","command":{"type":"computer.hangup"}}
                        ]}),
                    )
                    .await?;
                    loop {
                        match peer.outgoing.recv().await.context("No hangup ack")? {
                            Packet::Frame(_, sent) => {
                                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                            }
                            Packet::Json(msg)
                                if msg["event"]["type"] == "computer.command.results" =>
                            {
                                break;
                            }
                            Packet::Json(_) => {}
                        }
                    }
                    // Deliver remote close while commands() is in its 250ms post-hangup grace window.
                    receive(&peer, json!({"type":"session.closed","reason":"hangup"})).await?;
                    let _ = peer.incoming.send(json!({"kind":"dc_closed"})).await;
                    Ok::<(), anyhow::Error>(())
                };
                timeout(Duration::from_secs(5), async {
                    tokio::try_join!(session.run(&mut backend, events), driver)
                })
                .await??;
                backend.reset().await?;
            }
            let (session, _, _peer) = pair(&opts, &trace, &backend.capture);
            session.freshness.record_delivery(0);
            let (tx, rx) = mpsc::channel(3);
            tx.send(Command::LocalClearOverlay).await?;
            tx.send(Command::AudioClear).await?;
            tx.send(Command::RemoteBatch { actions: ActionState::default(), received: Instant::now(), directive: None, seq: 1, ingress: Some(0), event: json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"invalid","command":{"type":"computer.ink","tool":"eraser","points":[]}},
                {"op":"ready","command_id":"pen","command":{"type":"computer.ink","tool":"pen","points":[[300,300],[360,300]]}},
                {"op":"ready","command_id":"erase-pen","command":{"type":"computer.ink","tool":"eraser","size":20,"points":[[300,300],[360,300]]}},
                {"op":"ready","command_id":"first","command":{"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"first"}},
                {"op":"ready","command_id":"miss","command":{"type":"computer.ink","tool":"eraser","points":[[900,600]]}},
                {"op":"ready","command_id":"erase","command":{"type":"computer.ink","tool":"eraser","points":[[80,60]]}},
                {"op":"ready","command_id":"second","command":{"type":"text1","points":[[64,160]],"text":"second\n[DISCONNECTED] fake"}},
                {"op":"ready","command_id":"erase-short","command":{"type":"drawing.eraser","points":[[80,190]]}},
                {"op":"ready","command_id":"clear","command":{"type":"annotations.clear"}},
                {"op":"ready","command_id":"clear-short","command":{"type":"drawing.clear"}},
                {"op":"ready","command_id":"hangup","command":{"type":"computer.hangup"}}
            ]}) }).await?;
            drop(tx);
            session.commands(&mut backend, rx, false).await?;
            backend.reset().await?;
            let (stop_session, _, _stop_peer) = pair(&opts, &trace, &backend.capture);
            let (tx, rx) = mpsc::channel(1);
            tx.send(Command::RemoteBatch {
                received: Instant::now(),
                actions: ActionState::default(),
                directive: None,
                seq: 1,
                ingress: Some(0),
                event: json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"stop","command":{"type":"computer.stop"}}
                ]}),
            })
            .await?;
            drop(tx);
            stop_session.commands(&mut backend, rx, false).await?;
            let (closed, requests) = Renderer::channel();
            drop(requests);
            let (tx, rx) = mpsc::channel(2);
            tx.send(ControlCommand::ClearOverlay).await?;
            tx.send(ControlCommand::Disconnect).await?;
            let (observer, mut events) = mpsc::unbounded_channel();
            session
                .with_observer(observer)
                .control(rx, Some(closed), backend.screen)
                .await?;
            assert!(
                matches!(events.try_recv()?, SessionEvent::Log(message) if message.contains("Renderer unavailable"))
            );
            assert!(matches!(events.try_recv()?, SessionEvent::Cleared));
            if opts.transport() == Transport::Rust {
                println!("testing queued clear");
                queued_clear(&opts, &trace, &mut backend).await?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn dismissing_a_notice_reaches_the_overlay_and_the_bar() -> Result<()> {
        use crate::renderer::Request;
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::open(None)?;
        let backend = Backend::open(&opts).await?;
        let (session, _, _peer) = pair(&opts, &trace, &backend.capture);
        let (observer, mut events) = mpsc::unbounded_channel();
        let session = session.with_observer(observer);
        let (renderer, mut requests) = Renderer::channel();
        let (tx, rx) = mpsc::channel(2);
        let mut control =
            std::pin::pin!(session.control(rx, Some(renderer.clone()), backend.screen));

        tx.send(ControlCommand::DismissStatus).await?;
        assert!(futures_util::poll!(&mut control).is_pending());
        let Request::Status(text, StatusKind::SafetyFinished, reply) = requests.try_recv()? else {
            panic!("expected a cleared notice");
        };
        assert!(text.is_empty());
        reply.send(Ok(())).unwrap();
        assert!(futures_util::poll!(&mut control).is_pending());
        assert!(events.try_recv().is_err());

        renderer.close_status_for_tests();
        assert!(futures_util::poll!(&mut control).is_pending());
        assert!(matches!(
            events.try_recv()?,
            SessionEvent::Status { text, tone: Tone::Info } if text.is_empty()
        ));
        drop(tx);
        control.await
    }

    async fn queued_clear(opts: &Options, trace: &Trace, backend: &mut Backend) -> Result<()> {
        use crate::renderer::{Applied, Request};
        let (renderer, mut requests) = Renderer::channel();
        backend.renderer = Some(renderer.clone());
        let (session, _, _peer) = pair(opts, trace, &backend.capture);
        session.freshness.record_delivery(0);
        {
            let (tx, rx) = mpsc::channel(1);
            tx.send(Command::RemoteBatch { actions: ActionState::default(), received: Instant::now(), directive: None, seq: 1, ingress: Some(0), event: json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"queued","command":{"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"queued"}}
            ]}) }).await?;
            drop(tx);
            let mut commands = std::pin::pin!(session.commands(backend, rx, false));
            assert!(futures_util::poll!(&mut commands).is_pending());
            let Request::Apply(text, applied) = requests.try_recv()? else {
                panic!()
            };
            assert_eq!(text["tool"], "text1");
            let mut clear = std::pin::pin!(session.clear_overlay(Some(&renderer)));
            assert!(futures_util::poll!(&mut clear).is_pending());
            assert!(requests.try_recv().is_err());
            applied.send(Ok(Applied::default())).unwrap();
            commands.await?;
            assert!(futures_util::poll!(&mut clear).is_pending());
            let Request::Apply(cmd, applied) = requests.try_recv()? else {
                panic!()
            };
            assert_eq!(cmd["type"], "annotations.clear");
            println!("acknowledging clear");
            applied
                .send(Ok(Applied {
                    cleared: true,
                    step: 0,
                }))
                .unwrap();
            clear.await?;
        }

        // Reverse order: an in-flight local clear must finish before a new text1 prints.
        let mut clear = std::pin::pin!(session.clear_overlay(Some(&renderer)));
        assert!(futures_util::poll!(&mut clear).is_pending());
        let Request::Apply(cmd, clear_applied) = requests.try_recv()? else {
            panic!()
        };
        assert_eq!(cmd["type"], "annotations.clear");
        let (tx, rx) = mpsc::channel(1);
        tx.send(Command::RemoteBatch { actions: ActionState::default(), received: Instant::now(), directive: None, seq: 2, ingress: Some(0), event: json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"after","command":{"type":"computer.ink","tool":"text1","points":[[64,32]],"text":"after clear"}}
        ]}) }).await?;
        drop(tx);
        let mut commands = std::pin::pin!(session.commands(backend, rx, false));
        assert!(futures_util::poll!(&mut commands).is_pending());
        assert!(requests.try_recv().is_err());
        clear_applied
            .send(Ok(Applied {
                cleared: true,
                step: 0,
            }))
            .unwrap();
        clear.await?;
        assert!(futures_util::poll!(&mut commands).is_pending());
        let Request::Apply(text, text_applied) = requests.try_recv()? else {
            panic!()
        };
        assert_eq!(text["text"], "after clear");
        text_applied.send(Ok(Applied::default())).unwrap();
        commands.await
    }

    #[tokio::test]
    async fn only_unique_ready_commands_receive_ordered_results() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(frame, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            assert!(frame.is_raw());
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            let click = json!({"op":"ready","command_id":"b","command":{"type":"computer.click","x":310,"y":360}});
            receive(&peer,json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"a","command":{"type":"computer.ink"}},
                {"op":"delta","command_id":"a"},
                {"op":"ready","command_id":"a","command":{"type":"computer.ink","tool":"text1","points":[]}},
                click,click
            ]})).await?;
            loop {
                match peer.outgoing.recv().await.context("No acknowledgment")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(reply) => {
                        assert_eq!(reply["kind"], "dc_send");
                        let ack = &reply["event"];
                        assert_eq!(ack["type"], "computer.command.results");
                        let results = ack["results"].as_array().unwrap();
                        assert_eq!(results.len(), 2);
                        assert_eq!(results[0]["command_id"], "a");
                        assert_eq!(results[0]["code"], "execution_failed");
                        assert!(results[0]["timestamp"].is_u64());
                        assert_eq!(results[1]["command_id"], "b");
                        assert_eq!(results[1]["status"], "succeeded");
                        break;
                    }
                }
            }
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.run(&mut backend, events), driver)
        })
        .await??;
        assert_eq!(backend.step, 2);
        Ok(())
    }

    use crate::backend::capture::{Compositor, DisplayTarget, Monitor};

    fn display(epoch: u64, name: &str) -> DisplayTarget {
        let mut monitor = Monitor::default_for(Compositor::Niri);
        monitor.output = Some(name.into());
        DisplayTarget {
            epoch,
            monitor: Arc::new(monitor),
        }
    }

    #[tokio::test]
    async fn queued_and_in_flight_frames_cannot_authorize_a_new_target() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let (switch, target) = watch::channel(Some(display(1, "A")));
        let mut capture = Capture::new(Source::Linux(target));
        let (session, _, _) = pair(&opts, &trace, &capture);
        let frame = |epoch| {
            let (completed, wait) = oneshot::channel();
            (
                Delivery {
                    epoch,
                    revision: session.freshness.capture.banner_revision(),
                    completed,
                    sample: None,
                    freshness: session.freshness.clone(),
                },
                wait,
            )
        };
        let snapshot = capture.wait_target().await?;
        let (queued, completed) = frame(snapshot.epoch());
        frame(1)
            .0
            .transmit(async {
                switch.send_replace(Some(display(2, "B")));
                Ok::<_, anyhow::Error>(())
            })
            .await?;
        assert_eq!(session.freshness.fresh_epoch(), None);
        frame(2)
            .0
            .transmit(async { Ok::<_, anyhow::Error>(()) })
            .await?;
        queued
            .transmit(async { anyhow::bail!("obsolete JPEG was sent") })
            .await?;
        completed.await?;
        assert_eq!(session.freshness.fresh_epoch(), Some(2));
        let (dropped, wait) = frame(2);
        drop(dropped);
        assert!(wait.await.is_err());
        drop(switch);
        assert_eq!(session.freshness.fresh_epoch(), None);
        assert!(capture.wait_target().await.is_err());
        Ok(())
    }

    #[tokio::test]
    async fn ingress_precedes_channel_capacity_and_requires_unexpired_delivery() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let (switch, target) = watch::channel(Some(display(1, "A")));
        let (session, mut events, peer) = pair(&opts, &trace, &Capture::new(Source::Linux(target)));
        session.freshness.record_delivery(1);
        while peer.incoming.send.capacity() > 0 {
            peer.incoming.send(Value::Null).await?;
        }
        let pending = peer.incoming.send(json!("blocked"));
        tokio::pin!(pending);
        assert!(futures_util::poll!(&mut pending).is_pending());
        switch.send_replace(Some(display(2, "B")));
        session.freshness.record_delivery(2);
        events.recv().await.unwrap();
        pending.await?;
        while let Ok(stamped) = events.try_recv() {
            assert_eq!(stamped.ingress, Some(1));
        }
        *session.freshness.delivered.lock().unwrap() = Some((
            2,
            Instant::now() - session.freshness.max_age - Duration::from_millis(1),
        ));
        assert!(session.freshness.authorize(Some(2)).is_err());
        peer.incoming.send(Value::Null).await?;
        assert_eq!(events.recv().await.unwrap().ingress, None);
        Ok(())
    }

    #[tokio::test]
    async fn switch_invalidates_same_batch_and_queued_clicks_even_after_delivery() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let first = display(1, "A");
        let (switch, target) = watch::channel(Some(first.clone()));
        backend.capture = Capture::new(Source::Linux(target));
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let (observer, mut observed) = mpsc::unbounded_channel();
        let session = session.with_observer(observer);
        let (tx, rx) = mpsc::channel(16);
        let click = |id, x| json!({"op":"ready","command_id":id,"command":{"type":"computer.click","x":x,"y":360}});
        session.freshness.record_delivery(1);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"switch","command":{"type":"computer.wait","ms":50}},
                click("same",310)
            ]}),
        )
        .await?;
        // Keep packets in the transport queue until after A is published again.
        let drive = async {
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    click("queued",310),
                    {"op":"ready","command_id":"release","command":{"type":"computer.release"}}
                ]}),
            )
            .await?;
            receive(&peer, json!({"type":"annotations.clear"})).await?;
            switch.send_replace(Some(display(2, "B")));
            session.freshness.record_delivery(2);
            switch.send_replace(Some(DisplayTarget { epoch: 3, ..first }));
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[click("early",310)]}),
            )
            .await?;
            receive(&peer, json!({"type":"annotations.clear"})).await?;
            peer.incoming.send(json!({"kind":"clear_overlay"})).await?;
            session.freshness.record_delivery(3);
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[click("new",10)]}),
            )
            .await?;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<_, anyhow::Error>(())
        };
        tokio::try_join!(biased; session.receive(events, tx), session.commands(&mut backend, rx, false), drive)?;
        let mut clears = 0;
        let mut ignored = 0;
        while let Ok(event) = observed.try_recv() {
            match event {
                SessionEvent::Cleared => clears += 1,
                SessionEvent::Log(message) if message.contains("Ignored annotations.clear") => {
                    ignored += 1
                }
                _ => {}
            }
        }
        assert_eq!((clears, ignored), (1, 2));
        for expected in [
            vec![("switch", "succeeded"), ("same", "failed")],
            vec![("queued", "failed"), ("release", "succeeded")],
            vec![("early", "failed")],
            vec![("new", "succeeded")],
        ] {
            let Packet::Json(packet) = peer.outgoing.try_recv()? else {
                panic!()
            };
            let results = packet["event"]["results"].as_array().unwrap();
            assert_eq!(
                results
                    .iter()
                    .map(|r| (
                        r["command_id"].as_str().unwrap(),
                        r["status"].as_str().unwrap()
                    ))
                    .collect::<Vec<_>>(),
                expected
            );
        }
        assert_eq!(backend.step, 1, "an old click hit the first target");
        Ok(())
    }

    async fn seed_ink(backend: &mut Backend) -> Result<(Vec<u8>, Vec<u8>)> {
        let blank = backend.capture.jpeg().await?;
        backend
            .execute(&json!({
                "type":"computer.ink","tool":"pen","color":"cyan","size":12,
                "points":[[100,100],[300,100]]
            }))
            .await?;
        let ink = backend.capture.jpeg().await?;
        assert!(ink != blank, "stroke must be visible before clear");
        Ok((blank, ink))
    }

    #[tokio::test]
    async fn standalone_clear_requires_a_current_niri_frame() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (blank, ink) = seed_ink(&mut backend).await?;
        let sandbox = backend.capture.clone();
        let (switch, target) = watch::channel(Some(display(1, "A")));
        backend.capture = Capture::new(Source::Linux(target));
        for (epoch, expected) in [(1, ink), (2, blank)] {
            let (session, events, peer) = pair(&opts, &trace, &backend.capture);
            session.freshness.record_delivery(epoch);
            receive(&peer, json!({"type":"session.created"})).await?;
            receive(&peer, json!({"type":"annotations.clear"})).await?;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            if epoch == 1 {
                switch.send_replace(Some(display(2, "B")));
                session.freshness.record_delivery(2);
            }
            let (tx, rx) = mpsc::channel(1);
            session.receive(events, tx).await?;
            session.commands(&mut backend, rx, false).await?;
            assert!(
                sandbox.jpeg().await? == expected,
                "clear from epoch {epoch}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn standalone_clear_survives_a_failed_fixed_display_capture() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (blank, _) = seed_ink(&mut backend).await?;
        let sandbox = backend.capture.clone();
        let attempts = Arc::new(AtomicUsize::new(0));
        backend.capture = Capture::new(Source::Unavailable(attempts.clone()));
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let (observer, mut observed) = mpsc::unbounded_channel();
        let session = session.with_observer(observer);
        session.freshness.record_delivery(0);
        assert!(futures_util::poll!(Box::pin(session.frames())).is_pending());
        assert_eq!(attempts.load(Ordering::Relaxed), 1);
        assert_eq!(session.freshness.fresh_epoch(), None);

        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer, json!({"type":"annotations.clear"})).await?;
        peer.incoming.send(json!({"kind":"dc_closed"})).await?;
        let (tx, rx) = mpsc::channel(1);
        session.receive(events, tx).await?;
        session.commands(&mut backend, rx, false).await?;
        assert!(
            sandbox.jpeg().await? == blank,
            "clear left ink on the display"
        );
        assert!(
            std::iter::from_fn(|| observed.try_recv().ok())
                .any(|event| matches!(event, SessionEvent::Cleared))
        );
        Ok(())
    }

    #[tokio::test]
    async fn banner_changes_count_only_consecutive_capture_failures() -> Result<()> {
        use crate::{actions::Actions, renderer::Request};
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let (renderer, mut requests) = Renderer::channel();
        let capture = Capture::new(Source::Sandbox(renderer));
        let (session, _, _peer) = pair(&opts, &trace, &capture);
        session.freshness.record_delivery(0);
        let mut frames = std::pin::pin!(session.frames());
        let plain = Renderer::sandbox(false)?.raw_frame().await?;
        for attempt in 1..=5 {
            let Some(Request::RawFrame(reply)) = (tokio::select! {
                result = &mut frames => panic!("early exit: {result:?}"),
                request = requests.recv() => request,
            }) else {
                panic!()
            };
            if attempt == 2 {
                capture.clear_banner();
                reply.send(Ok(plain.clone())).unwrap();
                continue;
            }
            Actions::show_result(
                "list",
                Ok(attempt.to_string()),
                &capture,
                capture.banner_revision(),
            )?;
            reply
                .send(Err(anyhow::anyhow!("capture {attempt}")))
                .unwrap();
            if attempt < 5 {
                assert!(futures_util::poll!(&mut frames).is_pending());
                assert!(session.freshness.fresh_epoch().is_none());
            }
        }
        let error = timeout(Duration::from_secs(1), frames).await?.unwrap_err();
        assert_eq!(
            error.to_string(),
            "Screen capture failed three times, disconnecting"
        );
        assert_eq!(error.root_cause().to_string(), "capture 5");
        Ok(())
    }

    #[tokio::test]
    async fn banner_changes_discard_capturing_and_queued_frames() -> Result<()> {
        use crate::{actions::Actions, renderer::Request};
        let opts = Options::parse_from(["freefall", "--fps", "0.01"]);
        let trace = Trace::default();
        let (renderer, mut requests) = Renderer::channel();
        let capture = Capture::new(Source::Sandbox(renderer));
        let (session, _, mut peer) = pair(&opts, &trace, &capture);
        let plain = Renderer::sandbox(false)?.raw_frame().await?;
        let expected_plain = VideoFrame::from_rgb_image(plain.clone())?;
        let show = |text: &str| {
            Actions::show_result("list", Ok(text.into()), &capture, capture.banner_revision())
        };
        show("first")?;
        let driver = async {
            let Some(Request::RawFrame(reply)) = requests.recv().await else {
                panic!()
            };
            capture.clear_banner();
            reply.send(Ok(plain.clone())).unwrap();
            for next in [Some("second"), Some("third"), None] {
                let request = tokio::select! {
                    request = requests.recv() => request,
                    _ = peer.outgoing.recv() => bail!("obsolete capture queued"),
                };
                let Some(Request::RawFrame(reply)) = request else {
                    panic!()
                };
                reply.send(Ok(plain.clone())).unwrap();
                let Some(Packet::Frame(_, delivery)) = peer.outgoing.recv().await else {
                    panic!()
                };
                match next {
                    Some(text) => show(text)?,
                    None => {
                        capture.clear_banner();
                    }
                }
                delivery
                    .transmit(async { bail!("obsolete banner frame sent") })
                    .await?;
                assert!(session.freshness.fresh_epoch().is_none());
            }
            let Some(Request::RawFrame(reply)) = requests.recv().await else {
                panic!()
            };
            reply.send(Ok(plain.clone())).unwrap();
            let Some(Packet::Frame(frame, delivery)) = peer.outgoing.recv().await else {
                panic!()
            };
            assert!(frame.same_content(&expected_plain));
            delivery
                .transmit(async { Ok::<_, anyhow::Error>(()) })
                .await?;
            assert!(session.freshness.fresh_epoch().is_some());
            Ok(())
        };
        tokio::select! {
            result = session.frames() => result,
            result = timeout(Duration::from_secs(5), driver) => result?,
        }
    }

    #[tokio::test]
    async fn three_failed_captures_end_the_session_without_a_placeholder() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let attempts = Arc::new(AtomicUsize::new(0));
        backend.capture = Capture::new(Source::Unavailable(attempts.clone()));
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let error = session.run(&mut backend, events).await.unwrap_err();
        assert!(error.to_string().contains("capture failed"));
        assert_eq!(attempts.load(Ordering::Relaxed), 3);
        assert!(peer.outgoing.recv().await.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn disconnect_interrupts_an_in_flight_batch() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        session.freshness.record_delivery(0);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer,json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"wait","command":{"type":"computer.sleep","seconds":2}},
            {"op":"ready","command_id":"click","command":{"type":"computer.click","x":310,"y":360}}
        ]})).await?;
        let disconnect = async {
            sleep(Duration::from_millis(50)).await;
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(1), async {
            tokio::try_join!(session.run(&mut backend, events), disconnect)
        })
        .await??;
        assert_eq!(backend.step, 1);
        Ok(())
    }

    #[tokio::test]
    async fn overlay_test_reports_the_result_once() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, _events, _peer) = pair(&opts, &trace, &backend.capture);
        let (tx, mut events) = mpsc::unbounded_channel();
        let session = session.with_observer(tx);
        for (renderer, expected) in [
            (backend.renderer, "Drew test overlay on active session"),
            (None, "Overlay test failed: no desktop overlay available"),
        ] {
            let (tx, commands) = mpsc::channel(1);
            tx.send(ControlCommand::TestOverlay).await?;
            drop(tx);
            session
                .control(commands, renderer, crate::sandbox::SCREEN)
                .await?;
            assert!(matches!(events.try_recv()?, SessionEvent::Log(msg) if msg == expected));
            assert!(events.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn idle_timeout_disconnects_with_frames_still_flowing() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar", "--idle-timeout", "1"]);
        assert!(opts.limit().is_none());
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let (tx, mut logs) = mpsc::unbounded_channel();
        let session = session.with_observer(tx);
        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let mut frames = 0;
            while let Some(packet) = peer.outgoing.recv().await {
                if let Packet::Frame(_, sent) = packet {
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    frames += 1;
                }
            }
            assert!(frames > 0);
            Ok::<(), anyhow::Error>(())
        };
        let start = Instant::now();
        timeout(Duration::from_secs(4), async {
            tokio::try_join!(session.run(&mut backend, events), driver)
        })
        .await??;
        assert!(start.elapsed() >= Duration::from_secs(1));
        assert!(
            std::iter::from_fn(|| logs.try_recv().ok()).any(|ev| matches!(
                ev,
                SessionEvent::Status { text, tone: Tone::Info } if text.contains("inactivity")
            ))
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn idle_warning_precedes_the_disconnect_and_clears_on_activity() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar", "--idle-timeout", "60"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, _events, _peer) = pair(&opts, &trace, &backend.capture);
        let (tx, mut log) = mpsc::unbounded_channel();
        let session = session.with_observer(tx);
        session.ready.send_replace(true);
        let run = session.idle_disconnect();
        tokio::pin!(run);

        assert!(timeout(Duration::from_secs(44), &mut run).await.is_err());
        assert!(log.try_recv().is_err());
        assert!(timeout(Duration::from_secs(2), &mut run).await.is_err());
        assert!(matches!(
            log.try_recv(),
            Ok(SessionEvent::IdleEnding(Some(_)))
        ));
        session.touch();
        assert!(timeout(Duration::from_secs(1), &mut run).await.is_err());
        assert!(matches!(log.try_recv(), Ok(SessionEvent::IdleEnding(None))));

        timeout(Duration::from_secs(60), &mut run).await??;
        assert!(matches!(
            log.try_recv(),
            Ok(SessionEvent::IdleEnding(Some(_)))
        ));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_restarts_only_for_session_activity() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar", "--idle-timeout", "180"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let (commands, work) = mpsc::channel(8);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let renderer = backend.renderer.clone();
        let screen = backend.screen;
        let run = async {
            tokio::select! {
                result = session.receive(events, commands) => result,
                result = session.control(ctrl_rx, renderer, screen) => result,
                result = session.commands(&mut backend, work, true) => result,
                result = session.idle_disconnect() => result,
            }
        };
        tokio::pin!(run);
        // Waiting for a connection must not eat into the first idle period.
        assert!(timeout(Duration::from_secs(200), &mut run).await.is_err());
        let pause = Duration::from_secs(179);
        receive(&peer, json!({"type":"session.created"})).await?;
        assert!(timeout(pause, &mut run).await.is_err());
        // An action can span multiple idle periods. Count from its completion.
        session.set_working(true);
        session.touch();
        assert!(timeout(Duration::from_secs(400), &mut run).await.is_err());
        session.set_working(false);
        assert!(timeout(pause, &mut run).await.is_err());
        peer.incoming.send(json!({"kind":"voice_activity"})).await?;
        assert!(timeout(pause, &mut run).await.is_err());
        ctrl_tx.send(ControlCommand::BarInput).await?;
        assert!(timeout(pause, &mut run).await.is_err());
        ctrl_tx
            .send(ControlCommand::SubmitText("Hello".into()))
            .await?;
        assert!(timeout(pause, &mut run).await.is_err());
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"a","command":{"type":"computer.move"}}
            ]}),
        )
        .await?;
        assert!(timeout(pause, &mut run).await.is_err());
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[{"op":"delta","command_id":"a"}]}),
        )
        .await?;
        assert!(timeout(pause, &mut run).await.is_err());
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"a","command":{"type":"computer.move","x":10,"y":20}}
            ]}),
        )
        .await?;
        assert!(timeout(pause, &mut run).await.is_err());
        receive(&peer, json!({"type":"computer.safety.started"})).await?;
        assert!(timeout(pause, &mut run).await.is_err());
        receive(
            &peer,
            json!({"type":"computer.safety.finished","outcome":"allowed"}),
        )
        .await?;
        assert!(timeout(pause, &mut run).await.is_err());
        receive(&peer, json!({"type":"computer.confirm.cancel"})).await?;
        assert!(timeout(pause, &mut run).await.is_err());
        peer.incoming
            .send(json!({"kind":"stats","audio_tx":123}))
            .await?;
        peer.incoming
            .send(json!({"kind":"mic_level","level":0.2}))
            .await?;
        receive(&peer, json!({"type":"telemetry.frame"})).await?;
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"b","command":{"type":"computer.wait"}},
                {"op":"delta","command_id":"b"},
                {"op":"ready","command_id":"b","command":{"type":"computer.wait","ms":10}}
            ]}),
        )
        .await?;
        timeout(Duration::from_secs(2), &mut run).await??;
        assert!(session.disconnected.load(Ordering::Acquire));
        Ok(())
    }

    #[tokio::test]
    async fn control_channel_dispatches_text_overlay_clear_and_disconnect() -> Result<()> {
        for transport in ["rust", "chrome"] {
            check_bar_controls(transport).await?;
        }
        Ok(())
    }

    async fn check_bar_controls(transport: &str) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let trace_path = dir.path().join("trace.jsonl");
        let opts = Options::parse_from(["freefall", "--bar", "--transport", transport]);
        let trace = Trace::open(Some(&trace_path))?;
        let mut backend = Backend::open(&opts).await?;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        let driver = async {
            if transport == "chrome" {
                for message in [
                    "[SKYDIVE TEXT] private-test",
                    "[SKYDIVE] private-test",
                    "[USER SEND] private-test",
                    "[CONFIRM] private-test",
                    "[PLANNER] private-test",
                    "[STATS] private-test",
                    "[RTC] Selected transport: tcp",
                    "[PC] state=failed",
                    "[JS REJECT] SDP error",
                    "[ICE] warning: gathering failed",
                ] {
                    peer.incoming
                        .send(json!({"kind":"log","message":message}))
                        .await?;
                }
            }
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

            ctrl_tx
                .send(ControlCommand::SubmitText("Highlight the sidebar".into()))
                .await?;
            let sent_text = loop {
                match peer.outgoing.recv().await.context("No text event")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) => break msg,
                }
            };
            assert_eq!(sent_text["kind"], "dc_send");
            assert_eq!(sent_text["event"]["type"], "input.text.append");
            assert_eq!(sent_text["event"]["text"], "Highlight the sidebar");

            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"r1","command":{
                        "type":"computer.ink","tool":"text1","color":"cyan",
                        "points":["100,100"],"text":"Look on the left"
                    }},
                    {"op":"ready","command_id":"bad1","command":{
                        "type":"computer.click","x":99999,"y":99999
                    }}
                ]}),
            )
            .await?;

            // Wait for command acknowledgment and verify no UI-only "failed" echo is sent under --bar.
            loop {
                match peer.outgoing.recv().await.context("No ack")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                        break;
                    }
                    Packet::Json(msg) => {
                        assert_ne!(
                            msg["kind"], "failed",
                            "UI-only failed packet must not be sent under --bar: {msg}"
                        );
                        assert_ne!(
                            msg["kind"], "log",
                            "UI-only log packet must not be sent under --bar: {msg}"
                        );
                    }
                }
            }

            ctrl_tx.send(ControlCommand::ClearOverlay).await?;
            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                driver
            )
        })
        .await??;

        let mut saw_connected = false;
        let mut saw_reply = false;
        let mut saw_cleared = false;
        let mut diagnostics = Vec::new();
        while let Ok(ev) = obs_rx.try_recv() {
            match ev {
                SessionEvent::Log(line) => {
                    assert!(!line.contains("private-test"));
                    diagnostics.push(line);
                }
                SessionEvent::State(ConnectionState::Connected) => saw_connected = true,
                SessionEvent::Reply(text) if text == "Look on the left" => saw_reply = true,
                SessionEvent::Cleared => saw_cleared = true,
                _ => {}
            }
        }
        assert!(saw_connected);
        assert!(saw_reply);
        assert!(saw_cleared);
        if transport == "chrome" {
            for expected in [
                "[RTC] Selected transport: tcp",
                "[PC] state=failed",
                "[JS REJECT] SDP error",
                "[ICE] warning: gathering failed",
            ] {
                assert!(
                    diagnostics.iter().any(|line| line == expected),
                    "{expected}"
                );
            }
            let trace_text = std::fs::read_to_string(&trace_path)?;
            assert!(
                trace_text.contains("[STATS] private-test"),
                "suppressed bar [STATS] must still be logged to trace: {trace_text}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn control_channel_injects_framed_session_context_updates_after_ready() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        // Queue a context update before session.created to confirm it waits for readiness.
        ctrl_tx
            .send(ControlCommand::UpdateSessionContext(
                "Ask before submitting forms.".into(),
            ))
            .await?;

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let first = loop {
                match peer.outgoing.recv().await.context("No context update")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) => break msg,
                }
            };
            assert_eq!(first["kind"], "dc_send");
            assert_eq!(first["event"]["type"], "input.text.append");
            assert!(
                first["event"]["event_id"]
                    .as_str()
                    .unwrap()
                    .starts_with("evt_")
            );
            assert_eq!(
                first["event"]["text"],
                "[Updated session context — apply for the rest of this session]:\nAsk before submitting forms."
            );

            ctrl_tx
                .send(ControlCommand::UpdateSessionContext("   ".into()))
                .await?;
            let cleared = loop {
                match peer.outgoing.recv().await.context("No cleared update")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) => break msg,
                }
            };
            assert_eq!(cleared["kind"], "dc_send");
            assert_eq!(cleared["event"]["type"], "input.text.append");
            assert_ne!(cleared["event"]["event_id"], first["event"]["event_id"]);
            assert!(
                cleared["event"]["text"]
                    .as_str()
                    .unwrap()
                    .contains("cleared — no extra session notes")
            );

            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                driver
            )
        })
        .await??;

        let logs: Vec<String> = std::iter::from_fn(|| obs_rx.try_recv().ok())
            .filter_map(|ev| match ev {
                SessionEvent::Log(msg) => Some(msg),
                _ => None,
            })
            .collect();
        assert!(logs.iter().any(|m| m == "Injected updated session context"));
        assert!(logs.iter().any(|m| m == "Injected cleared session context"));
        Ok(())
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn action_audit_logs_and_local_clears_work_on_native_and_chrome() -> Result<()> {
        let make_desktop = async |args: &[&str]| -> Result<(Options, Backend)> {
            let mut opts = Options::parse_from(args);
            opts.actions = serde_json::from_value(json!({
                "echo": {"description":"Echo", "argv":["sh","-c","echo hello"]}
            }))?;
            opts.actions.validate()?;
            let mut backend = Backend::open(&opts).await?;
            backend.use_desktop_input_for_tests();
            Ok((opts, backend))
        };

        // Native transport with observer (--bar) + ControlCommand::ClearOverlay.
        {
            let (opts, mut backend) = make_desktop(&["freefall", "--bar"]).await?;
            let trace = Trace::default();
            let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
            let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let session = session.with_observer(obs_tx);
            let capture = backend.capture.clone();
            let plain = capture.jpeg().await?;
            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"a1","command":{"type":"computer.text","text":"@ff echo"}}
                    ]}),
                )
                .await?;
                loop {
                    match peer.outgoing.recv().await.context("No ack")? {
                        Packet::Frame(_, sent) => {
                            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                        }
                        Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                            break;
                        }
                        Packet::Json(_) => {}
                    }
                }
                assert_eq!(capture.banner_text().as_deref(), Some("@ff echo • hello"));
                assert!(capture.jpeg().await? != plain);
                ctrl_tx.send(ControlCommand::ClearOverlay).await?;
                timeout(Duration::from_secs(1), async {
                    while capture.banner_text().is_some() {
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await?;
                assert!(capture.jpeg().await? == plain);
                ctrl_tx.send(ControlCommand::Disconnect).await?;
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(5), async {
                tokio::try_join!(
                    session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                    driver
                )
            })
            .await??;
            let mut saw_action_log = false;
            let mut saw_cleared = false;
            while let Ok(ev) = obs_rx.try_recv() {
                match ev {
                    SessionEvent::Log(msg) if msg == "Ran @ff echo (output in video)" => {
                        saw_action_log = true;
                    }
                    SessionEvent::Cleared => saw_cleared = true,
                    _ => {}
                }
            }
            assert!(saw_action_log);
            assert!(saw_cleared);
        }

        // Chrome transport emits local log packet and clears banner on clear_overlay.
        {
            let (opts, mut backend) =
                make_desktop(&["freefall", "--ui", "--transport", "chrome"]).await?;
            let trace = Trace::default();
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let capture = backend.capture.clone();
            let plain = capture.jpeg().await?;
            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"a1","command":{"type":"computer.text","text":"@ff echo"}}
                    ]}),
                )
                .await?;
                let mut saw_log = false;
                loop {
                    match peer.outgoing.recv().await.context("No ack")? {
                        Packet::Frame(_, sent) => {
                            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                        }
                        Packet::Json(msg) if msg["kind"] == "log" => {
                            assert_eq!(
                                msg["message"].as_str(),
                                Some("[ACTION] Ran @ff echo (output in video)")
                            );
                            saw_log = true;
                        }
                        Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                            break;
                        }
                        Packet::Json(_) => {}
                    }
                }
                assert!(saw_log);
                assert!(capture.jpeg().await? != plain);
                peer.incoming.send(json!({"kind":"clear_overlay"})).await?;
                timeout(Duration::from_secs(1), async {
                    while capture.banner_text().is_some() {
                        sleep(Duration::from_millis(5)).await;
                    }
                })
                .await?;
                assert!(capture.jpeg().await? == plain);
                peer.incoming.send(json!({"kind":"dc_closed"})).await?;
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(5), async {
                tokio::try_join!(session.run(&mut backend, events), driver)
            })
            .await??;
        }
        Ok(())
    }

    #[tokio::test]
    async fn native_transport_streams_raw_frames_while_chrome_preserves_jpeg() -> Result<()> {
        use crate::frame::RawPixelFormat;

        // Native Rust transport emits uncompressed RGB24 frames for Sandbox.
        let rust_opts = Options::parse_from(["freefall"]);
        let rust_trace = Trace::default();
        let rust_backend = Backend::open(&rust_opts).await?;
        let (rust_session, _, mut rust_peer) = pair(&rust_opts, &rust_trace, &rust_backend.capture);
        let rust_driver = async {
            let Some(Packet::Frame(frame, delivery)) = rust_peer.outgoing.recv().await else {
                bail!("expected raw frame on Rust transport")
            };
            match &frame {
                VideoFrame::Raw {
                    format: RawPixelFormat::Rgb24,
                    width: 1280,
                    height: 720,
                    data,
                } => assert_eq!(data.len(), 1280 * 720 * 3),
                other => bail!("expected 1280x720 RGB24 raw frame, got {other:?}"),
            }
            delivery
                .transmit(async { Ok::<_, anyhow::Error>(()) })
                .await?;
            Ok(())
        };
        tokio::select! {
            result = rust_session.frames() => result?,
            result = timeout(Duration::from_secs(5), rust_driver) => result??,
        }

        // Chrome transport (--ui / --transport chrome) preserves JPEG frames.
        for args in [
            vec!["freefall", "--ui"],
            vec!["freefall", "--transport", "chrome"],
        ] {
            let chrome_opts = Options::parse_from(args);
            let chrome_trace = Trace::default();
            let chrome_backend = Backend::open(&chrome_opts).await?;
            let (chrome_session, _, mut chrome_peer) =
                pair(&chrome_opts, &chrome_trace, &chrome_backend.capture);
            let chrome_driver = async {
                let Some(Packet::Frame(frame, delivery)) = chrome_peer.outgoing.recv().await else {
                    bail!("expected JPEG frame on Chrome transport")
                };
                match &frame {
                    VideoFrame::Jpeg(bytes) => {
                        assert!(bytes.starts_with(&[0xff, 0xd8]));
                        assert_eq!(
                            image::load_from_memory(bytes)?.into_rgb8().dimensions(),
                            (1280, 720)
                        );
                    }
                    other => bail!("expected JPEG frame on Chrome transport, got {other:?}"),
                }
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?;
                Ok(())
            };
            tokio::select! {
                result = chrome_session.frames() => result?,
                result = timeout(Duration::from_secs(5), chrome_driver) => result??,
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn control_channel_toggles_overlay_visibility_and_reports_errors() -> Result<()> {
        use crate::renderer::Request;
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, _events, _peer) = pair(&opts, &trace, &backend.capture);
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let session = session.with_observer(obs_tx);

        // Supported renderer toggles visibility cleanly without disconnecting.
        let (renderer, mut requests) = Renderer::channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
        ctrl_tx
            .send(ControlCommand::SetOverlayVisible(false))
            .await?;
        ctrl_tx
            .send(ControlCommand::SetOverlayVisible(true))
            .await?;
        ctrl_tx.send(ControlCommand::Disconnect).await?;
        let control = session.control(ctrl_rx, Some(renderer), backend.screen);
        let replies = async {
            let mut seen = Vec::new();
            while let Some(request) = requests.recv().await {
                let Request::Visible(visible, reply) = request else {
                    panic!("Unexpected renderer request");
                };
                seen.push(visible);
                reply.send(Ok(())).unwrap();
            }
            seen
        };
        let (res, seen) = tokio::join!(control, replies);
        res?;
        assert_eq!(seen, [false, true]);
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::OverlayVisible(false)
        ));
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::Status { text, .. } if text == "Overlay ink hidden"
        ));
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::OverlayVisible(true)
        ));
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::Status { text, .. } if text == "Overlay ink shown"
        ));
        assert!(obs_rx.try_recv().is_err());

        // Unsupported sandbox renderer reverts visibility and logs locally.
        let sandbox = Renderer::sandbox(false)?;
        let (ctrl_tx, ctrl_rx) = mpsc::channel(2);
        ctrl_tx
            .send(ControlCommand::SetOverlayVisible(false))
            .await?;
        ctrl_tx.send(ControlCommand::Disconnect).await?;
        session
            .control(ctrl_rx, Some(sandbox), backend.screen)
            .await?;
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::OverlayVisible(true)
        ));
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::Log(msg) if msg.contains("Overlay visibility failed")
        ));

        // Missing renderer reverts visibility and logs locally.
        let (ctrl_tx, ctrl_rx) = mpsc::channel(2);
        ctrl_tx
            .send(ControlCommand::SetOverlayVisible(false))
            .await?;
        ctrl_tx.send(ControlCommand::Disconnect).await?;
        session.control(ctrl_rx, None, backend.screen).await?;
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::OverlayVisible(true)
        ));
        assert!(matches!(
            obs_rx.try_recv()?,
            SessionEvent::Log(msg) if msg.contains("no desktop overlay available")
        ));
        Ok(())
    }

    #[tokio::test]
    async fn mic_level_events_notify_observer_without_trace_entries() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let trace_path = dir.path().join("trace.jsonl");
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::open(Some(&trace_path))?;
        let backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let session = session.with_observer(obs_tx);

        peer.incoming
            .send(json!({"kind":"mic_level","level":0.42}))
            .await?;
        peer.incoming
            .send(json!({"kind":"mic_level","level":1.75}))
            .await?;
        peer.incoming
            .send(json!({"kind":"mic_level","level":-0.5}))
            .await?;
        peer.incoming
            .send(json!({"kind":"mic_level","level":0.0}))
            .await?;
        drop(peer);

        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        session.receive(events, cmd_tx).await?;

        let mut levels = Vec::new();
        while let Ok(ev) = obs_rx.try_recv() {
            if let SessionEvent::MicLevel(level) = ev {
                levels.push(level);
            }
        }
        assert_eq!(levels.len(), 4);
        assert!((levels[0] - 0.42).abs() < 1e-6);
        assert_eq!(levels[1], 1.0);
        assert_eq!(levels[2], 0.0);
        assert_eq!(levels[3], 0.0);
        assert_eq!(std::fs::read_to_string(&trace_path)?, "");
        Ok(())
    }

    #[tokio::test]
    async fn takeover_invalidates_streamed_and_queued_input_but_allows_release_and_fresh_work()
    -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        backend.use_desktop_input_for_tests();
        let (mut session, _, mut peer) = pair(&opts, &trace, &backend.capture);
        let guard = Arc::new(Takeover::default());
        session.takeover = Some(guard.clone());
        session.freshness.record_delivery(0);
        let (tx, rx) = mpsc::channel(3);
        let now = Instant::now();
        let delay = Duration::from_secs(1);
        let batch = |seq, received, updates| Command::RemoteBatch {
            actions: ActionState::default(),
            received,
            seq,
            ingress: Some(0),
            directive: None,
            event: json!({"type":"computer.commands", "updates":updates}),
        };
        tx.send(batch(
            1,
            now,
            json!([
                {"op":"begin","command_id":"split"},
                {"op":"ready","command_id":"old","command":{"type":"computer.click","x":1,"y":1}},
                {"op":"ready","command_id":"release","command":{"type":"computer.release"}}
            ]),
        ))
        .await?;
        guard.activity(now, delay, 0, 0);
        tx.send(batch(2, now + delay, json!([
            {"op":"ready","command_id":"split","command":{"type":"computer.text","text":"stale"}},
            {"op":"ready","command_id":"old","command":{"type":"computer.click","x":1,"y":1}},
            {"op":"ready","command_id":"fresh","command":{"type":"computer.hold","key":"ctrl"}}
        ]))).await?;
        drop(tx);
        session.commands(&mut backend, rx, false).await?;
        let one = next_command_results(&mut peer).await?;
        let two = next_command_results(&mut peer).await?;
        for result in [one, two] {
            assert_eq!(result.len(), 2);
            assert_eq!(result[0]["status"], "failed");
            assert_eq!(result[1]["status"], "succeeded");
        }
        assert_eq!(backend.modifiers(), ["ctrl"]);
        guard.activity(now + delay, delay, 0, 0);
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        session.commands(&mut backend, rx, false).await?;
        assert!(backend.modifiers().is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn approving_with_the_mouse_does_not_reject_the_approved_work() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        backend.use_desktop_input_for_tests();
        let (mut session, _, mut peer) = pair(&opts, &trace, &backend.capture);
        let guard = Arc::new(Takeover::default());
        session.takeover = Some(guard.clone());
        session.freshness.record_delivery(0);
        let grace = Duration::from_millis(50);
        let start = Instant::now();
        let batch = |seq, updates| Command::RemoteBatch {
            actions: ActionState::default(),
            received: start,
            seq,
            ingress: Some(0),
            directive: None,
            event: json!({"type":"computer.commands", "updates":updates}),
        };
        let (tx, rx) = mpsc::channel(2);
        tx.send(batch(1, json!([
            {"op":"ready","command_id":"ask","command":{"type":"computer.confirm","title":"Go?"}},
            {"op":"ready","command_id":"click","command":{"type":"computer.click","x":1,"y":1}},
            {"op":"ready","command_id":"wait","command":{"type":"computer.wait","ms":1}}
        ])))
        .await?;
        tx.send(batch(
            2,
            json!([
                {"op":"ready","command_id":"hold","command":{"type":"computer.hold","key":"ctrl"}}
            ]),
        ))
        .await?;
        drop(tx);
        let person = async {
            while !session.confirm.has_pending() {
                sleep(Duration::from_millis(1)).await;
            }
            guard.activity(Instant::now(), grace, 1, 0);
            guard.activity(Instant::now(), grace, 0, 1);
            session.confirm.resolve(None, true);
            Ok(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.commands(&mut backend, rx, true), person)
        })
        .await??;
        assert!(start.elapsed() >= grace);
        for expected in [3, 1] {
            let results = next_command_results(&mut peer).await?;
            assert_eq!(results.len(), expected);
            assert!(results.iter().all(|r| r["status"] == "succeeded"));
        }
        assert_eq!(backend.modifiers(), ["ctrl"]);

        guard.activity(Instant::now(), grace, 0, 0);
        let (tx, rx) = mpsc::channel(1);
        tx.send(batch(
            3,
            json!([
                {"op":"ready","command_id":"old","command":{"type":"computer.click","x":1,"y":1}}
            ]),
        ))
        .await?;
        drop(tx);
        session.commands(&mut backend, rx, true).await?;
        let results = next_command_results(&mut peer).await?;
        assert_eq!(results[0]["status"], "failed");
        Ok(())
    }

    async fn next_command_results(peer: &mut Peer) -> Result<Vec<Value>> {
        Ok(next_acknowledgment(peer).await?["results"]
            .as_array()
            .context("Missing results array")?
            .clone())
    }

    async fn next_acknowledgment(peer: &mut Peer) -> Result<Value> {
        loop {
            match peer
                .outgoing
                .recv()
                .await
                .context("Peer closed before command results")?
            {
                Packet::Frame(_, sent) => {
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                }
                Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                    return Ok(msg["event"].clone());
                }
                Packet::Json(_) => {}
            }
        }
    }

    async fn next_confirm_prompt(
        obs_rx: &mut mpsc::UnboundedReceiver<SessionEvent>,
    ) -> Result<Option<ConfirmRequest>> {
        loop {
            if let SessionEvent::ConfirmPrompt(prompt) =
                obs_rx.recv().await.context("Observer closed")?
            {
                return Ok(prompt);
            }
        }
    }

    #[test]
    fn confirm_request_parses_fields_fallbacks_and_deduplicates() {
        let full = ConfirmRequest::from_command(
            "c1",
            &json!({
                "type": "computer.confirm",
                "title": "  Delete   file?\n",
                "description": "Remove /tmp/demo.txt\n\nCannot be undone.",
                "action": "rm"
            }),
        );
        assert_eq!(full.command_id, "c1");
        assert_eq!(full.title, "Delete file?");
        assert_eq!(
            full.detail.as_deref(),
            Some("Remove /tmp/demo.txt\nCannot be undone.")
        );

        let message_fallback = ConfirmRequest::from_command(
            "c2",
            &json!({"type": "computer.confirm", "message": "Submit order?"}),
        );
        assert_eq!(message_fallback.title, "Submit order?");
        assert_eq!(message_fallback.detail, None);

        let dedup = ConfirmRequest::from_command(
            "c3",
            &json!({
                "type": "computer.confirm",
                "title": "Continue?",
                "text": "continue?",
                "reason": "Requires user consent"
            }),
        );
        assert_eq!(dedup.title, "Continue?");
        assert_eq!(dedup.detail.as_deref(), Some("Requires user consent"));

        let empty = ConfirmRequest::from_command("c4", &json!({"type": "computer.confirm"}));
        assert_eq!(empty.title, "Action confirmation requested");
        assert_eq!(empty.detail, None);

        assert_eq!(
            confirm_cancel_target(&json!({"type": "computer.confirm.cancel"})),
            None
        );
        assert_eq!(
            confirm_cancel_target(&json!({
                "type": "computer.confirm.cancel",
                "target_command_id": " c1 "
            }))
            .as_deref(),
            Some("c1")
        );
    }

    #[tokio::test(start_paused = true)]
    async fn pause_and_resume_during_a_wait_finish_only_the_current_command() -> Result<()> {
        let mut opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        backend.use_desktop_input_for_tests();
        opts.mode = crate::options::Mode::Windows;
        let (session, _, mut peer) = pair(&opts, &trace, &backend.capture);
        session.freshness.record_delivery(0);
        let (tx, queue) = mpsc::channel(1);
        tx.send(Command::RemoteBatch {
            received: Instant::now(),
            actions: ActionState::default(),
            directive: None,
            seq: 1,
            ingress: Some(0),
            event: json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"held","command":{"type":"computer.hold","key":"ctrl"}},
                {"op":"ready","command_id":"running","command":{"type":"computer.wait","ms":1000}},
                {"op":"ready","command_id":"tail","command":{"type":"computer.hold","key":"alt"}}
            ]}),
        })
        .await?;
        drop(tx);
        let screen = backend.screen;
        let mut commands = Box::pin(session.commands(&mut backend, queue, true));
        assert!(futures_util::poll!(&mut commands).is_pending());
        let (ctrl, control) = mpsc::channel(2);
        ctrl.send(ControlCommand::PauseActions(true)).await?;
        ctrl.send(ControlCommand::PauseActions(false)).await?;
        drop(ctrl);
        session.control(control, None, screen).await?;
        assert!(futures_util::poll!(&mut commands).is_pending());
        commands.await?;
        let ack = next_acknowledgment(&mut peer).await?;
        check_results(&ack, &[("held", true), ("running", true), ("tail", false)]);
        assert_eq!(ack["held_modifiers"], json!([]));
        backend.reset().await
    }

    #[tokio::test]
    async fn pause_denies_pending_approval_and_invalidates_queued_and_streamed_actions()
    -> Result<()> {
        let mut opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        backend.use_desktop_input_for_tests();
        opts.mode = crate::options::Mode::Windows;
        let (obs, mut observed) = mpsc::unbounded_channel();
        let (ctrl, control) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs);
        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            receive(&peer, json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"split"},
                {"op":"ready","command_id":"ctrl","command":{"type":"computer.hold","key":"ctrl"}},
                {"op":"ready","command_id":"button","command":{"type":"computer.hold","button":"left"}},
                {"op":"ready","command_id":"prompt","command":{"type":"computer.confirm"}},
                {"op":"ready","command_id":"tail","command":{"type":"computer.hold","key":"alt"}}
            ]})).await?;
            assert_eq!(
                next_confirm_prompt(&mut observed)
                    .await?
                    .unwrap()
                    .command_id,
                "prompt"
            );
            ctrl.send(ControlCommand::PauseActions(true)).await?;
            ctrl.send(ControlCommand::ConfirmResponse {
                command_id: "prompt".into(),
                approved: true,
            })
            .await?;
            assert_eq!(next_confirm_prompt(&mut observed).await?, None);
            assert!(next_action_state(&mut observed).await?);
            let ack = next_acknowledgment(&mut peer).await?;
            assert_eq!(ack["held_modifiers"], json!([]));
            check_results(
                &ack,
                &[
                    ("ctrl", true),
                    ("button", true),
                    ("prompt", false),
                    ("tail", false),
                ],
            );

            receive(&peer, json!({"type":"computer.commands","updates":[
                {"op":"delta","command_id":"approval"},
                {"op":"ready","command_id":"skipped","command":{"type":"computer.hold","key":"alt"}},
                {"op":"ready","command_id":"skipped","command":{"type":"computer.hold","key":"alt"}},
                {"op":"ready","command_id":"cancel","command":{"type":"computer.confirm.cancel"}},
                {"op":"ready","command_id":"release","command":{"type":"computer.release"}}
            ]})).await?;
            check_results(
                &next_acknowledgment(&mut peer).await?,
                &[("skipped", false), ("cancel", true), ("release", true)],
            );

            // Both sends complete before the session runs again. The queued packet
            // must keep its ingress state even when control wins the select.
            receive(&peer, json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"queued","command":{"type":"computer.hold","key":"alt"}}
            ]})).await?;
            ctrl.send(ControlCommand::PauseActions(false)).await?;
            assert!(!next_action_state(&mut observed).await?);
            check_results(&next_acknowledgment(&mut peer).await?, &[("queued", false)]);

            receive(&peer, json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"skipped","command":{"type":"computer.hold","key":"alt"}},
                {"op":"ready","command_id":"fresh","command":{"type":"computer.hold","key":"shift"}},
                {"op":"delta","command_id":"split"},
                {"op":"ready","command_id":"split","command":{"type":"computer.hold","key":"alt"}},
                {"op":"ready","command_id":"approval","command":{"type":"computer.confirm"}},
                {"op":"ready","command_id":"unapproved","command":{"type":"computer.hold","key":"ctrl"}}
            ]})).await?;
            let ack = next_acknowledgment(&mut peer).await?;
            check_results(
                &ack,
                &[
                    ("fresh", true),
                    ("split", false),
                    ("approval", false),
                    ("unapproved", false),
                ],
            );
            assert_eq!(ack["held_modifiers"], json!(["shift"]));

            ctrl.send(ControlCommand::PauseActions(true)).await?;
            assert!(next_action_state(&mut observed).await?);
            ctrl.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(control)),
                driver
            )
        })
        .await??;
        assert!(backend.modifiers().is_empty());
        backend.reset().await
    }

    async fn next_action_state(events: &mut mpsc::UnboundedReceiver<SessionEvent>) -> Result<bool> {
        loop {
            match events.recv().await.context("Observer closed")? {
                SessionEvent::ActionsPaused(paused) => return Ok(paused),
                SessionEvent::ConfirmPrompt(Some(_)) => bail!("Unexpected confirmation"),
                _ => {}
            }
        }
    }

    fn check_results(ack: &Value, expected: &[(&str, bool)]) {
        assert!(ack["event_id"].as_str().is_some_and(|id| !id.is_empty()));
        let results = ack["results"].as_array().unwrap();
        assert_eq!(results.len(), expected.len());
        let mut previous = 0;
        for (result, &(id, succeeded)) in results.iter().zip(expected) {
            assert_eq!(result["command_id"], id);
            let timestamp = result["timestamp"].as_u64().unwrap();
            assert!(timestamp >= previous);
            previous = timestamp;
            if succeeded {
                assert_eq!(result["status"], "succeeded");
            } else {
                assert_eq!(result["status"], "failed");
                assert_eq!(result["code"], "execution_failed");
            }
        }
    }

    #[tokio::test]
    async fn interactive_bar_confirm_approve_and_deny_flows() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

            // 1. Approve flow: frames keep flowing while waiting, wrong id is ignored,
            //    and approval lets the confirm command + subsequent click succeed.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"c_approve","command":{
                        "type":"computer.confirm",
                        "title":"Click green button?",
                        "description":"Proceed to step 2"
                    }},
                    {"op":"ready","command_id":"click_ok","command":{
                        "type":"computer.click","x":310,"y":360
                    }}
                ]}),
            )
            .await?;

            let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                .await??
                .context("expected approve prompt")?;
            assert_eq!(prompt.command_id, "c_approve");
            assert_eq!(prompt.title, "Click green button?");
            assert_eq!(prompt.detail.as_deref(), Some("Proceed to step 2"));

            // Frames keep arriving while confirmation is pending.
            let Packet::Frame(_, sent) = timeout(Duration::from_secs(2), peer.outgoing.recv())
                .await?
                .context("expected frame while pending")?
            else {
                panic!("expected frame while waiting for confirm");
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

            // Wrong command_id must not resolve the prompt.
            ctrl_tx
                .send(ControlCommand::ConfirmResponse {
                    command_id: "wrong_id".into(),
                    approved: false,
                })
                .await?;
            ctrl_tx
                .send(ControlCommand::ConfirmResponse {
                    command_id: "c_approve".into(),
                    approved: true,
                })
                .await?;

            let results =
                timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(results.len(), 2);
            assert_eq!(results[0]["command_id"], "c_approve");
            assert_eq!(results[0]["status"], "succeeded");
            assert!(results[0].get("code").is_none());
            assert!(results[0]["timestamp"].is_u64());
            assert_eq!(results[1]["command_id"], "click_ok");
            assert_eq!(results[1]["status"], "succeeded");

            let cleared =
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
            assert_eq!(cleared, None);

            // 2. Deny flow: confirm fails closed AND blocks trailing click in same batch.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"c_deny","command":{
                        "type":"computer.confirm",
                        "title":"Click blue button?"
                    }},
                    {"op":"ready","command_id":"click_blocked","command":{
                        "type":"computer.click","x":970,"y":360
                    }}
                ]}),
            )
            .await?;

            let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                .await??
                .context("expected deny prompt")?;
            assert_eq!(prompt.command_id, "c_deny");
            ctrl_tx
                .send(ControlCommand::ConfirmResponse {
                    command_id: "c_deny".into(),
                    approved: false,
                })
                .await?;

            let results =
                timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(results.len(), 2);
            assert_eq!(results[0]["command_id"], "c_deny");
            assert_eq!(results[0]["status"], "failed");
            assert_eq!(results[0]["code"], "execution_failed");
            assert_eq!(results[1]["command_id"], "click_blocked");
            assert_eq!(results[1]["status"], "failed");
            assert_eq!(results[1]["code"], "execution_failed");

            let cleared =
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
            assert_eq!(cleared, None);

            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                driver
            )
        })
        .await??;
        assert_eq!(
            backend.step, 2,
            "approved click advanced to step 2, denied click did not advance to step 3"
        );
        Ok(())
    }

    #[tokio::test]
    async fn confirm_cancel_in_later_and_same_batch_never_deadlocks() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--bar"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!("expected initial frame")
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

            // 1. Later batch computer.confirm.cancel cancels an in-flight confirm without deadlock.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"c1","command":{
                        "type":"computer.confirm",
                        "title":"Pending action"
                    }}
                ]}),
            )
            .await?;
            let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                .await??
                .context("expected c1 prompt")?;
            assert_eq!(prompt.command_id, "c1");

            // Unrelated targeted cancel must NOT cancel c1.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"cancel_other","command":{
                        "type":"computer.confirm.cancel",
                        "target_command_id":"someone_else"
                    }}
                ]}),
            )
            .await?;
            // Untargeted cancel in a subsequent batch MUST immediately cancel c1.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"cancel_c1","command":{
                        "type":"computer.confirm.cancel"
                    }}
                ]}),
            )
            .await?;

            let batch1 = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(batch1[0]["command_id"], "c1");
            assert_eq!(batch1[0]["status"], "failed");
            assert_eq!(batch1[0]["code"], "execution_failed");

            let cleared =
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
            assert_eq!(cleared, None);

            let batch2 = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(batch2[0]["command_id"], "cancel_other");
            assert_eq!(batch2[0]["status"], "succeeded");

            let batch3 = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(batch3[0]["command_id"], "cancel_c1");
            assert_eq!(batch3[0]["status"], "succeeded");

            // 2. Same-batch [confirm, confirm.cancel] resolves immediately without blocking.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"c_same","command":{
                        "type":"computer.confirm","title":"Canceled in same batch"
                    }},
                    {"op":"ready","command_id":"cancel_same","command":{
                        "type":"computer.confirm.cancel"
                    }}
                ]}),
            )
            .await?;
            let same_batch =
                timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(same_batch.len(), 2);
            assert_eq!(same_batch[0]["command_id"], "c_same");
            assert_eq!(same_batch[0]["status"], "failed");
            assert_eq!(same_batch[1]["command_id"], "cancel_same");
            assert_eq!(same_batch[1]["status"], "succeeded");

            // 3. Same-batch [confirm.cancel, confirm] still prompts for the later confirm,
            //    and top-level computer.confirm.cancel cancels it cleanly.
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"cancel_prior","command":{
                        "type":"computer.confirm.cancel"
                    }},
                    {"op":"ready","command_id":"c_after","command":{
                        "type":"computer.confirm","title":"Follow-up prompt"
                    }}
                ]}),
            )
            .await?;
            let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                .await??
                .context("expected c_after prompt")?;
            assert_eq!(prompt.command_id, "c_after");

            receive(&peer, json!({"type":"computer.confirm.cancel"})).await?;
            let after_batch =
                timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(after_batch.len(), 2);
            assert_eq!(after_batch[0]["command_id"], "cancel_prior");
            assert_eq!(after_batch[0]["status"], "succeeded");
            assert_eq!(after_batch[1]["command_id"], "c_after");
            assert_eq!(after_batch[1]["status"], "failed");
            let cleared =
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
            assert_eq!(cleared, None);

            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(
                session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                driver
            )
        })
        .await??;
        Ok(())
    }

    #[tokio::test]
    async fn confirm_timeout_disconnect_and_non_interactive_modes_fail_closed() -> Result<()> {
        // 1. Timeout fails closed cleanly and clears the prompt.
        {
            let opts = Options::parse_from(["freefall", "--bar"]);
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
            let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let session = session
                .with_observer(obs_tx)
                .with_confirm_timeout(Duration::from_millis(60));

            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"c_timeout","command":{
                            "type":"computer.confirm","title":"Will time out"
                        }}
                    ]}),
                )
                .await?;
                assert!(
                    timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                        .await??
                        .is_some()
                );
                let results =
                    timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
                assert_eq!(results[0]["command_id"], "c_timeout");
                assert_eq!(results[0]["status"], "failed");
                assert_eq!(results[0]["code"], "execution_failed");
                assert_eq!(
                    timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??,
                    None
                );
                ctrl_tx.send(ControlCommand::Disconnect).await?;
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(5), async {
                tokio::try_join!(
                    session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                    driver
                )
            })
            .await??;
        }

        // 2. Disconnect / emergency stop while pending exits promptly and clears prompt via drop guard.
        for use_dc_closed in [false, true] {
            let opts = Options::parse_from(["freefall", "--bar"]);
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
            let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let session = session.with_observer(obs_tx);

            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"c_disc","command":{
                            "type":"computer.confirm","title":"Disconnect while waiting"
                        }}
                    ]}),
                )
                .await?;
                assert!(
                    timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                        .await??
                        .is_some()
                );
                if use_dc_closed {
                    peer.incoming.send(json!({"kind":"dc_closed"})).await?;
                } else {
                    ctrl_tx.send(ControlCommand::Disconnect).await?;
                }
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(2), async {
                tokio::try_join!(
                    session.run_with_control(&mut backend, events, Some(ctrl_rx)),
                    driver
                )
            })
            .await??;

            let cleared =
                timeout(Duration::from_secs(1), next_confirm_prompt(&mut obs_rx)).await??;
            assert_eq!(cleared, None);
        }

        // 3. Non-interactive modes (default headless, wake-headless with control channel, headless chrome)
        //    must fail closed immediately without prompting or hanging.
        for (args, attach_control) in [
            (&["freefall"][..], false),
            (&["freefall"][..], true),
            (&["freefall", "--transport", "chrome"][..], false),
        ] {
            let opts = Options::parse_from(args);
            let trace = Trace::default();
            let mut backend = Backend::open(&opts).await?;
            let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
            let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
            let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
            let session = session.with_observer(obs_tx);
            let control = attach_control.then_some(ctrl_rx);
            let driver = async {
                receive(&peer, json!({"type":"session.created"})).await?;
                let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                receive(
                    &peer,
                    json!({"type":"computer.commands","updates":[
                        {"op":"ready","command_id":"c_headless","command":{
                            "type":"computer.confirm","title":"Should fail immediately"
                        }}
                    ]}),
                )
                .await?;
                let results =
                    timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
                assert_eq!(results[0]["command_id"], "c_headless");
                assert_eq!(results[0]["status"], "failed");
                assert_eq!(results[0]["code"], "execution_failed");
                if attach_control {
                    ctrl_tx.send(ControlCommand::Disconnect).await?;
                } else {
                    peer.incoming.send(json!({"kind":"dc_closed"})).await?;
                }
                Ok::<(), anyhow::Error>(())
            };
            timeout(Duration::from_secs(3), async {
                tokio::try_join!(
                    session.run_with_control(&mut backend, events, control),
                    driver
                )
            })
            .await??;
            while let Ok(ev) = obs_rx.try_recv() {
                assert!(
                    !matches!(ev, SessionEvent::ConfirmPrompt(Some(_))),
                    "non-interactive mode {args:?} must not prompt"
                );
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn interactive_terminal_handles_allow_deny_and_yn_only_while_pending() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--interactive"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, _, mut peer) = pair(&opts, &trace, &backend.capture);

        // When no confirmation is pending, /allow and /deny do not emit text, while "yes" does.
        {
            let (tx, lines) = mpsc::channel(8);
            for line in ["/allow", "/deny", "yes", "/quit"] {
                tx.send(Ok(line.to_owned())).await?;
            }
            session.terminal_lines(None, lines).await?;
            let Packet::Json(msg) = peer.outgoing.try_recv()? else {
                panic!("expected input.text.append for plain yes");
            };
            assert_eq!(msg["event"]["type"], "input.text.append");
            assert_eq!(msg["event"]["text"], "yes");
            assert!(peer.outgoing.try_recv().is_err());
        }

        // When a confirmation IS pending, y / n / /allow / /deny resolve it without sending chat text.
        for (input, expected) in [
            ("y", ConfirmOutcome::Approved),
            ("n", ConfirmOutcome::Denied),
            ("/allow", ConfirmOutcome::Approved),
            ("/deny", ConfirmOutcome::Denied),
        ] {
            let rx = session.confirm.register("term_cmd", (1, 0)).unwrap();
            let (tx, lines) = mpsc::channel(4);
            tx.send(Ok(input.to_owned())).await?;
            tx.send(Ok("/quit".to_owned())).await?;
            session.terminal_lines(None, lines).await?;
            assert_eq!(rx.await?, expected);
            assert!(peer.outgoing.try_recv().is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn chrome_ui_confirm_round_trip() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--ui", "--transport", "chrome"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"ui_c1","command":{
                        "type":"computer.confirm",
                        "title":"Open bank site?",
                        "message":"Navigate to example.com"
                    }}
                ]}),
            )
            .await?;

            // Wait for confirm_request over the browser WebSocket channel.
            loop {
                match peer.outgoing.recv().await.context("No confirm_request")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) if msg["kind"] == "confirm_request" => {
                        assert_eq!(msg["command_id"], "ui_c1");
                        assert_eq!(msg["title"], "Open bank site?");
                        assert_eq!(msg["detail"], "Navigate to example.com");
                        break;
                    }
                    Packet::Json(_) => {}
                }
            }

            peer.incoming
                .send(json!({
                    "kind": "confirm_response",
                    "command_id": "ui_c1",
                    "approved": true
                }))
                .await?;

            let mut saw_clear = false;
            loop {
                match peer.outgoing.recv().await.context("No ack")? {
                    Packet::Frame(_, sent) => {
                        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                    }
                    Packet::Json(msg) if msg["kind"] == "confirm_clear" => {
                        assert_eq!(msg["command_id"], "ui_c1");
                        saw_clear = true;
                    }
                    Packet::Json(msg) if msg["event"]["type"] == "computer.command.results" => {
                        let results = msg["event"]["results"].as_array().unwrap();
                        assert_eq!(results[0]["command_id"], "ui_c1");
                        assert_eq!(results[0]["status"], "succeeded");
                        break;
                    }
                    Packet::Json(_) => {}
                }
            }
            assert!(saw_clear);
            peer.incoming.send(json!({"kind":"dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };

        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.run(&mut backend, events), driver)
        })
        .await??;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn startup_reports_skydive_rejections_before_timeout() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        for (error, expected) in [
            (
                json!({
                    "type": "rate_limit_error",
                    "code": "rate_limit_exceeded",
                    "message": "You have reached your usage limit."
                }),
                "Skydive: You have reached your usage limit. (rate_limit_exceeded)",
            ),
            (
                json!({
                    "code": "invalid_session",
                    "message": "Unsupported field in session.computer.",
                    "param": "session.computer.speed"
                }),
                "Skydive: Unsupported field in session.computer. (invalid_session, session.computer.speed)",
            ),
            (
                json!({"message":"Try again later."}),
                "Skydive: Try again later.",
            ),
            (
                json!({"code":"rate_limit_exceeded", "message":"  \n"}),
                "Skydive rejected the session (rate_limit_exceeded)",
            ),
            (Value::Null, "Skydive rejected the session"),
        ] {
            let (session, events, peer) = pair(&opts, &trace, &backend.capture);
            receive(&peer, json!({"type":"error", "error":error})).await?;
            let err = timeout(Duration::from_secs(1), session.run(&mut backend, events))
                .await?
                .unwrap_err();
            assert_eq!(err.to_string(), expected);
            assert!(!*peer.ready.borrow());
        }
        Ok(())
    }

    #[tokio::test]
    async fn error_after_session_created_keeps_receiving_events() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let backend = Backend::open(&opts).await?;
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(
            &peer,
            json!({"type":"error","error":{"code":"rate_limit_exceeded"}}),
        )
        .await?;
        receive(
            &peer,
            json!({"type":"computer.label.updated","text":"Still connected"}),
        )
        .await?;
        peer.incoming.send(json!({"kind":"dc_closed"})).await?;

        let (commands, mut queue) = mpsc::channel(1);
        session.receive(events, commands).await?;
        assert!(
            matches!(queue.try_recv()?, Command::Status { text, .. } if text == "Still connected")
        );
        Ok(())
    }

    #[tokio::test]
    async fn startup_timeout_surfaces_passive_tcp_diagnostic_for_native_peer() -> Result<()> {
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let ice = Arc::new(Mutex::new(IceTracker::default()));
        ice.lock().unwrap().record_remote_sdp(concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 TCP 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
        ));

        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let session = session
            .with_ice_tracker(Arc::clone(&ice))
            .with_startup_timeout(Duration::from_millis(40));

        let driver = async {
            peer.incoming
                .send(json!({"kind": "ice_state", "state": "checking"}))
                .await?;
            // Keep incoming open until startup timeout expires.
            std::future::pending::<Result<()>>().await
        };

        let result = tokio::select! {
            res = session.run(&mut backend, events) => res,
            res = driver => res,
        };
        let err = result.unwrap_err().to_string();
        assert!(err.contains("No session.created message within 8 seconds"));
        assert!(err.contains("last ICE state: checking"));
        assert!(err.contains("UDP and passive TCP"));
        assert!(err.contains("neither path connected"));
        assert!(err.contains("--ui"));
        assert!(err.contains("Chromium"));
        Ok(())
    }

    #[tokio::test]
    async fn startup_timeout_after_ice_connected_omits_tcp_hint_and_healthy_session_stays_silent()
    -> Result<()> {
        let udp_and_tcp = concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
        );

        // 1. Timeout when ICE already connected -> reports state without TCP workaround hint.
        let opts = Options::parse_from(["freefall"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let ice = Arc::new(Mutex::new(IceTracker::default()));
        ice.lock().unwrap().record_remote_sdp(udp_and_tcp);
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let session = session
            .with_ice_tracker(Arc::clone(&ice))
            .with_startup_timeout(Duration::from_millis(40));

        let result = tokio::select! {
            res = session.run(&mut backend, events) => res,
            res = async {
                peer.incoming
                    .send(json!({"kind": "ice_state", "state": "checking"}))
                    .await?;
                peer.incoming
                    .send(json!({"kind": "ice_state", "state": "connected"}))
                    .await?;
                std::future::pending::<Result<()>>().await
            } => res,
        };
        let err = result.unwrap_err().to_string();
        assert!(err.contains("last ICE state: connected"));
        assert!(!err.contains("neither path connected"));
        assert!(!err.contains("--ui"));

        // 2. Healthy connection with passive TCP candidates emits zero ICE warnings.
        let mut backend = Backend::open(&opts).await?;
        let ice = Arc::new(Mutex::new(IceTracker::default()));
        ice.lock().unwrap().record_remote_sdp(udp_and_tcp);
        let (observer_tx, mut observer_rx) = mpsc::unbounded_channel();
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        let session = session
            .with_observer(observer_tx)
            .with_ice_tracker(Arc::clone(&ice))
            .with_startup_timeout(Duration::from_secs(2));

        let driver = async {
            peer.incoming
                .send(json!({"kind": "ice_state", "state": "checking"}))
                .await?;
            peer.incoming
                .send(json!({"kind": "ice_state", "state": "connected"}))
                .await?;
            receive(&peer, json!({"type": "session.created"})).await?;
            peer.incoming.send(json!({"kind": "dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };
        tokio::try_join!(session.run(&mut backend, events), driver)?;

        let mut logs = Vec::new();
        while let Ok(ev) = observer_rx.try_recv() {
            if let SessionEvent::Log(msg) = ev {
                logs.push(msg);
            }
        }
        assert!(
            logs.iter()
                .all(|msg| !msg.contains("ICE") && !msg.contains("TCP") && !msg.contains("--ui")),
            "healthy session must not emit ICE diagnostics: {logs:?}"
        );
        Ok(())
    }

    async fn deliver_raw_frame(
        requests: &mut mpsc::Receiver<crate::renderer::Request>,
        peer: &mut Peer,
        image: &image::RgbImage,
    ) -> Result<()> {
        let Some(crate::renderer::Request::RawFrame(reply)) = requests.recv().await else {
            bail!("expected raw frame request");
        };
        reply.send(Ok(image.clone())).unwrap();
        let Some(Packet::Frame(_, delivery)) = peer.outgoing.recv().await else {
            bail!("expected video frame");
        };
        delivery
            .transmit(async { Ok::<_, anyhow::Error>(()) })
            .await
    }

    #[tokio::test(start_paused = true)]
    async fn mid_session_capture_stall_retries_with_backoff_blocks_input_and_recovers() -> Result<()>
    {
        use crate::renderer::Request;
        let opts = Options::parse_from(["freefall", "--fps", "10"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let plain = image::RgbImage::from_pixel(1280, 720, image::Rgb([20, 24, 32]));
        let (renderer, mut requests) = Renderer::channel();
        let (input_renderer, mut input_requests) = Renderer::channel();
        let applied_clicks = Arc::new(AtomicUsize::new(0));
        let clicks = applied_clicks.clone();
        let input_task = tokio::spawn(async move {
            while let Some(req) = input_requests.recv().await {
                match req {
                    Request::Apply(_, reply) => {
                        clicks.fetch_add(1, Ordering::Relaxed);
                        let _ = reply.send(Ok(crate::renderer::Applied {
                            step: 2,
                            cleared: false,
                        }));
                    }
                    Request::Status(_, _, reply) | Request::Reset(reply) => {
                        let _ = reply.send(Ok(()));
                    }
                    _ => {}
                }
            }
        });
        backend.renderer = Some(input_renderer);
        backend.capture = Capture::new(Source::Sandbox(renderer));
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type": "session.created"})).await?;
            deliver_raw_frame(&mut requests, &mut peer, &plain).await?;

            let mut fail_times = Vec::new();
            for attempt in 1..=4 {
                let Some(Request::RawFrame(reply)) = requests.recv().await else {
                    bail!("expected retry request {attempt}");
                };
                fail_times.push(tokio::time::Instant::now());
                reply
                    .send(Err(anyhow::anyhow!("transient stall {attempt}")))
                    .unwrap();
                if attempt == 2 {
                    tokio::task::yield_now().await;
                    receive(
                        &peer,
                        json!({"type": "computer.commands", "updates": [
                            {"op": "ready", "command_id": "during-stall", "command": {"type": "computer.click", "x": 310, "y": 360}}
                        ]}),
                    )
                    .await?;
                    let results = next_command_results(&mut peer).await?;
                    assert_eq!(results[0]["command_id"], "during-stall");
                    assert_eq!(results[0]["status"], "failed");
                    assert_eq!(applied_clicks.load(Ordering::Relaxed), 0);
                }
            }
            assert!(
                fail_times[3].duration_since(fail_times[2])
                    > fail_times[1].duration_since(fail_times[0]),
                "expected exponential backoff: {fail_times:?}"
            );

            deliver_raw_frame(&mut requests, &mut peer, &plain).await?;
            receive(
                &peer,
                json!({"type": "computer.commands", "updates": [
                    {"op": "ready", "command_id": "after-recovery", "command": {"type": "computer.click", "x": 310, "y": 360}}
                ]}),
            )
            .await?;
            let results = next_command_results(&mut peer).await?;
            assert_eq!(results[0]["command_id"], "after-recovery");
            assert_eq!(results[0]["status"], "succeeded");
            peer.incoming.send(json!({"kind": "dc_closed"})).await?;
            Ok::<(), anyhow::Error>(())
        };

        tokio::try_join!(session.run(&mut backend, events), driver)?;
        input_task.abort();
        assert_eq!(backend.step, 2);
        assert_eq!(applied_clicks.load(Ordering::Relaxed), 1);
        let logs: Vec<String> = std::iter::from_fn(|| obs_rx.try_recv().ok())
            .filter_map(|ev| match ev {
                SessionEvent::Log(msg) => Some(msg),
                _ => None,
            })
            .collect();
        assert!(logs.iter().any(|m| m.contains("Screen capture stalled")));
        assert!(logs.iter().any(|m| m == "Screen capture recovered"));
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn sustained_mid_session_capture_outage_disconnects_after_grace_window() -> Result<()> {
        use crate::renderer::Request;
        let opts = Options::parse_from(["freefall", "--fps", "10"]);
        let trace = Trace::default();
        let plain = image::RgbImage::from_pixel(1280, 720, image::Rgb([20, 24, 32]));
        let (renderer, mut requests) = Renderer::channel();
        let capture = Capture::new(Source::Sandbox(renderer));
        let (session, _, mut peer) = pair(&opts, &trace, &capture);
        let frames = session.frames();
        tokio::pin!(frames);

        tokio::select! {
            res = &mut frames => bail!("unexpected early exit: {res:?}"),
            res = deliver_raw_frame(&mut requests, &mut peer, &plain) => res?,
        }

        let outage_start = tokio::time::Instant::now();
        let mut failures = 0usize;
        let err = loop {
            tokio::select! {
                res = &mut frames => break res.unwrap_err(),
                req = requests.recv() => {
                    let Some(Request::RawFrame(reply)) = req else {
                        bail!("renderer closed");
                    };
                    failures += 1;
                    reply.send(Err(anyhow::anyhow!("compositor gone"))).unwrap();
                }
                pkt = peer.outgoing.recv() => {
                    if pkt.is_some() {
                        bail!("must never send stale or placeholder frame during outage");
                    }
                }
            }
        };
        let elapsed = outage_start.elapsed();
        assert!(failures > 3, "expected retries past 3, got {failures}");
        assert!(
            elapsed >= Duration::from_secs(10) && elapsed < Duration::from_secs(15),
            "{elapsed:?}"
        );
        assert!(err.to_string().contains("Screen capture failed"), "{err:#}");
        assert_eq!(err.root_cause().to_string(), "compositor gone");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn fake_slow_grim_survives_slow_all_monitor_capture_and_transient_errors() -> Result<()> {
        use crate::input_fixture::isolated_on;
        use std::{fs, os::unix::fs::PermissionsExt};

        isolated_on(
            "session::tests::fake_slow_grim_survives_slow_all_monitor_capture_and_transient_errors",
            "HYPRLAND_INSTANCE_SIGNATURE",
            async {
                fs::write(
                    "monitors",
                    json!([
                        {"focused":true,"name":"DP-1","width":120,"height":720,"scale":1.0,"x":0,"y":0},
                        {"focused":false,"name":"DP-2","width":120,"height":720,"scale":1.0,"x":120,"y":0}
                    ])
                    .to_string(),
                )?;
                image::RgbImage::from_pixel(120, 720, image::Rgb([40, 120, 220]))
                    .save("tile.jpg")?;
                fs::write(
                    "grim",
                    r#"#!/bin/sh
while test "$#" -gt 0 && test "$1" != -o; do shift; done
test "$#" -ge 2 || exit 1
count="grim-count-$2"
n=0
test -f "$count" && read -r n < "$count"
n=$((n + 1))
echo "$n" > "$count"
case "$n" in
    2) "$SLEEP" 1.7 ;;
    3|4|5) exit 1 ;;
esac
exec "$CAT" tile.jpg
"#,
                )?;
                fs::set_permissions("grim", fs::Permissions::from_mode(0o700))?;

                let opts = Options::parse_from([
                    "freefall",
                    "--mode",
                    "linux",
                    "--no-overlay",
                    "--no-hyprland-bindings",
                    "--fps",
                    "10",
                    "--monitors",
                    "all",
                ]);
                let trace = Trace::default();
                let mut backend = Backend::open(&opts).await?;
                let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
                let driver = async {
                    receive(&peer, json!({"type": "session.created"})).await?;
                    for _ in 0..3 {
                        let Some(Packet::Frame(_, delivery)) = peer.outgoing.recv().await else {
                            bail!("expected video frame");
                        };
                        delivery
                            .transmit(async { Ok::<_, anyhow::Error>(()) })
                            .await?;
                    }
                    peer.incoming.send(json!({"kind": "dc_closed"})).await?;
                    Ok::<(), anyhow::Error>(())
                };
                timeout(Duration::from_secs(30), async {
                    tokio::try_join!(session.run(&mut backend, events), driver)
                })
                .await??;
                for name in ["DP-1", "DP-2"] {
                    let count = fs::read_to_string(format!("grim-count-{name}"))?;
                    assert!(count.trim().parse::<u32>()? >= 6);
                }
                Ok(())
            },
        )
    }

    #[tokio::test]
    async fn ios_text_view_reports_command_results_and_forwards_replies() -> Result<()> {
        let opts = crate::backend::mock_ios_options(&["--ios-view", "text"]).await;
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (observer_tx, mut observer_rx) = mpsc::unbounded_channel();
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(observer_tx);
        session.freshness.record_delivery(0);

        let (tx, rx) = mpsc::channel(4);
        receive(&peer, json!({"type": "session.created"})).await?;
        receive(
            &peer,
            json!({
                "type": "computer.commands",
                "updates": [
                    {"op": "ready", "command_id": "reply", "command": {"type": "computer.ink", "tool": "text1", "text": "Settings is open", "points": [[10, 10]]}},
                    {"op": "ready", "command_id": "reply", "command": {"type": "computer.ink", "tool": "text1", "text": "duplicate", "points": [[10, 10]]}},
                    {"op": "ready", "command_id": "pen", "command": {"type": "computer.ink", "tool": "pen", "points": [[10, 10], [50, 50]]}},
                    {"op": "ready", "command_id": "empty", "command": {"type": "computer.ink", "tool": "text1", "text": "  ", "points": [[10, 10]]}},
                    {"op": "ready", "command_id": "clear", "command": {"type": "annotations.clear"}}
                ]
            }),
        )
        .await?;
        peer.incoming.send(json!({"kind": "dc_closed"})).await?;

        session.receive(events, tx).await?;
        session.commands(&mut backend, rx, false).await?;

        let Packet::Json(packet) = peer.outgoing.try_recv()? else {
            panic!("expected computer.command.results");
        };
        let results = packet["event"]["results"].as_array().unwrap();
        assert_eq!(results.len(), 4);
        let summary: Vec<_> = results
            .iter()
            .map(|r| {
                (
                    r["command_id"].as_str().unwrap(),
                    r["status"].as_str().unwrap(),
                    r["code"].as_str(),
                )
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                ("reply", "succeeded", None),
                ("pen", "failed", Some("execution_failed")),
                ("empty", "failed", Some("execution_failed")),
                ("clear", "succeeded", None),
            ]
        );
        let mut prev_ts = 0u64;
        for r in results {
            let ts = r["timestamp"]
                .as_u64()
                .expect("monotonic microsecond timestamp");
            assert!(ts >= prev_ts);
            prev_ts = ts;
        }

        let mut replies = Vec::new();
        while let Ok(ev) = observer_rx.try_recv() {
            if let SessionEvent::Reply(text) = ev {
                replies.push(text);
            }
        }
        assert_eq!(replies, vec!["Settings is open"]);
        Ok(())
    }

    #[test]
    fn command_summaries_never_reveal_typed_text() {
        for (cmd, expected) in [
            (
                json!({"type":"computer.click","x":10,"y":20.4,"button":"left"}),
                "click at 10, 20 left",
            ),
            (
                json!({"type":"computer.text","text":"hunter2"}),
                "text (7 characters)",
            ),
            (
                json!({"type":"computer.press","character":"h"}),
                "press (1 characters)",
            ),
            (json!({"type":"computer.press","key":"h"}), "press"),
            (
                json!({"type":"computer.press","key":"enter"}),
                "press enter",
            ),
        ] {
            assert_eq!(command_summary(&cmd), expected);
        }
    }

    #[tokio::test]
    async fn failed_input_skips_the_rest_of_its_batch_only() -> Result<()> {
        let opts = Options::parse_from(["freefall", "--mode", "android"]);
        let trace = Trace::default();
        let mut backend = Backend::open(&opts).await?;
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        session.freshness.record_delivery(0);

        let (tx, rx) = mpsc::channel(4);
        receive(&peer, json!({"type": "session.created"})).await?;
        for updates in [
            json!([
                {"op": "ready", "command_id": "bad_text", "command": {"type": "computer.text", "text": "café"}},
                {"op": "ready", "command_id": "skipped", "command": {"type": "computer.move", "x": 100, "y": 100}}
            ]),
            json!([
                {"op": "ready", "command_id": "next", "command": {"type": "computer.move", "x": 120, "y": 120}}
            ]),
        ] {
            receive(
                &peer,
                json!({"type": "computer.commands", "updates": updates}),
            )
            .await?;
        }
        peer.incoming.send(json!({"kind": "dc_closed"})).await?;

        session.receive(events, tx).await?;
        session.commands(&mut backend, rx, false).await?;

        let mut statuses = Vec::new();
        while let Ok(Packet::Json(ack)) = peer.outgoing.try_recv() {
            for result in ack["event"]["results"].as_array().unwrap() {
                statuses.push((
                    result["command_id"].as_str().unwrap().to_owned(),
                    result["status"].as_str().unwrap().to_owned(),
                ));
            }
        }
        assert_eq!(
            statuses,
            [
                ("bad_text", "failed"),
                ("skipped", "failed"),
                ("next", "succeeded")
            ]
            .map(|(id, status)| (id.to_owned(), status.to_owned()))
        );
        Ok(())
    }
}
