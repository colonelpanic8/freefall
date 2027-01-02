//! The WebRTC child sees audio settings, SDP, frames and events only.
use std::{
    io::IsTerminal,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    frame::{
        FrameEncoding, MAX_MEDIA_PACKET_SIZE, RAW_FRAME_HEADER_LEN, REPEAT_FRAME_MAGIC, VideoFrame,
        encode_raw_header,
    },
    ice::{IceState, IceTracker},
    options::{Mode, Options},
    process::Worker,
    protocol::{self, Trace},
    session::{self, ConnectionState, ControlCommand, Packet, SessionEvent},
};

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> Result<()> {
    ensure!(
        (1..=MAX_MEDIA_PACKET_SIZE).contains(&bytes.len()),
        "Invalid media packet size"
    );
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(bytes).await?;
    Ok(())
}

async fn send_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &VideoFrame) -> Result<()> {
    match frame {
        VideoFrame::Jpeg(bytes) => send(writer, bytes).await,
        VideoFrame::Raw {
            format,
            width,
            height,
            data,
        } => {
            let expected = format.payload_len(*width, *height)?;
            ensure!(
                data.len() == expected,
                "Invalid raw frame payload size: got {}, expected {expected}",
                data.len()
            );
            let total = RAW_FRAME_HEADER_LEN + data.len();
            ensure!(
                (1..=MAX_MEDIA_PACKET_SIZE).contains(&total),
                "Invalid media packet size"
            );
            let header = encode_raw_header(*format, *width, *height);
            writer.write_u32(total as u32).await?;
            writer.write_all(&header).await?;
            writer.write_all(data).await?;
            Ok(())
        }
    }
}

async fn send_repeat<W: AsyncWrite + Unpin>(writer: &mut W) -> Result<()> {
    send(writer, &REPEAT_FRAME_MAGIC).await
}

async fn write<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut packets: mpsc::Receiver<Packet>,
) -> Result<()> {
    let mut last_sent: Option<VideoFrame> = None;
    while let Some(packet) = packets.recv().await {
        match packet {
            Packet::Json(event) => send(&mut writer, &serde_json::to_vec(&event)?).await?,
            Packet::Frame(frame, delivered) => {
                let repeat = last_sent
                    .as_ref()
                    .is_some_and(|prev| prev.same_content(&frame));
                let mut transmitted = false;
                delivered
                    .transmit(async {
                        if repeat {
                            send_repeat(&mut writer).await?;
                        } else {
                            send_frame(&mut writer, &frame).await?;
                        }
                        transmitted = true;
                        Ok::<_, anyhow::Error>(())
                    })
                    .await?;
                if transmitted && !repeat {
                    last_sent = Some(frame);
                }
            }
        }
    }
    Ok(())
}

async fn read(
    reader: &mut tokio::io::Lines<impl tokio::io::AsyncBufRead + Unpin>,
    incoming: session::Incoming,
    ice: &Arc<Mutex<IceTracker>>,
) -> Result<()> {
    while let Some(line) = reader.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        // EOF can win the session's select before a queued fatal event is read.
        if event["kind"] == "fatal" {
            bail!("{}", event["message"].as_str().unwrap_or("Media error"));
        }
        if event["kind"] == "ice_state" {
            if let Some(state) = event["state"].as_str().and_then(IceState::parse) {
                ice.lock().unwrap().record_state(state);
            }
            continue;
        }
        incoming.send(event).await?;
    }
    bail!("Media worker closed unexpectedly")
}

async fn handshake(
    opts: &Options,
    backend: &Backend,
    worker: &mut Worker,
    trace: &Trace,
    planner: Option<protocol::PlannerClient>,
    memory: Option<crate::task_memory::Link>,
    ice: &Arc<Mutex<IceTracker>>,
) -> Result<()> {
    let mut config = json!({"mic":opts.mic(),"play":opts.play_audio(),"input":opts.audio_input,"output":opts.audio_output});
    if opts.idle_timeout().is_some() {
        config["report_voice"] = json!(true);
    }
    if opts.system_audio() {
        config["system_audio"] = json!(true);
    }
    if let Some(mic_device) = opts.mic_device() {
        config["mic_device"] = json!(mic_device);
    }
    if let Some(speaker_device) = opts.speaker_device() {
        config["speaker_device"] = json!(speaker_device);
    }
    if let Some(proxy) = opts.rtc_http_proxy()? {
        config["http_proxy"] = json!(proxy.to_string());
        ice.lock().unwrap().set_http_proxy();
    }
    send(worker.stdin()?, &serde_json::to_vec(&config)?).await?;
    let line = worker
        .reader
        .next_line()
        .await?
        .context("freefall-rtc exited before signaling")?;
    let offer: Value = serde_json::from_str(&line)?;
    ensure!(offer["kind"] == "offer", "Expected a WebRTC offer");
    let sdp = offer["sdp"].as_str().context("Missing offer SDP")?;
    let (status, answer) = protocol::signal_with_planner(
        opts,
        backend.screen,
        &backend.capture,
        trace,
        sdp,
        planner,
        memory,
    )
    .await?;
    ensure!(status.is_success(), "{answer}");
    ice.lock().unwrap().record_remote_sdp(&answer);
    send(
        worker.stdin()?,
        &serde_json::to_vec(&json!({"kind":"answer","sdp":answer}))?,
    )
    .await
}

async fn drain(worker: &mut Worker, trace: &Trace) -> Result<()> {
    drop(worker.writer.take());
    while let Some(line) = worker.reader.next_line().await? {
        let event: Value = serde_json::from_str(&line)?;
        if event["kind"] == "stats" {
            session::stats(trace, &event);
        }
    }
    let status = worker.child.wait().await?;
    ensure!(status.success(), "freefall-rtc exited with {status}");
    Ok(())
}

pub async fn run(opts: &Options, mut backend: Backend, trace: Trace) -> Result<()> {
    let limit = opts.limit().context("Missing session timeout")?;
    let capture_deadline = tokio::time::Instant::now() + limit;
    if opts.mode != Mode::Sandbox {
        tokio::select! {
            signal = crate::interrupt() => return signal,
            frame = tokio::time::timeout_at(capture_deadline, backend.capture.frame(FrameEncoding::NativeRaw)) => {
                frame.context("Timed out checking screen capture")?
                    .context("Cannot capture the screen before connecting")?;
            }
        }
    }
    let interactive_tty = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    crate::auth::ensure_cli_auth(&opts.accounts, interactive_tty).await?;
    let deadline = tokio::time::Instant::now() + limit;
    let mut worker = Worker::start("freefall-rtc", [])?;
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let (session, events, peer) = session::pair(opts, &trace, &backend.capture);
    let session = session.with_ice_tracker(Arc::clone(&ice));
    let ready = peer.ready;
    let mut writer = None;
    let mut interrupted = false;
    let result = {
        let exchange = async {
            handshake(
                opts,
                &backend,
                &mut worker,
                &trace,
                session.planner_client(),
                session.memory.clone(),
                &ice,
            )
            .await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            // Finish writing any in-flight packet before closing the pipe.
            writer = Some(tokio::spawn(write(stdin, peer.outgoing)));
            tokio::select! {
                result = session.run(&mut backend,events) => result?,
                result = read(&mut worker.reader, peer.incoming, &ice) => result?,
            }
            ensure!(
                *ready.borrow(),
                "{}",
                ice.lock()
                    .unwrap()
                    .format_startup_error("Connection closed before the session started")
            );
            Ok(())
        };
        tokio::select! {
            result = exchange => result,
            signal = crate::interrupt() => {interrupted=true;signal}
            _ = tokio::time::sleep_until(deadline) => {
                if *ready.borrow() {
                    println!("[TIMEOUT] Reached {}s",limit.as_secs_f64());
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(
                        "{}",
                        ice.lock()
                            .unwrap()
                            .format_startup_error("Timed out before the session started")
                    ))
                }
            }
        }
    };
    trace.record("end", &json!({"transport":"rust"}));
    let close = async {
        let drained = timeout(Duration::from_secs(3), drain(&mut worker, &trace)).await;
        if drained.is_err() {
            let _ = worker.child.kill().await;
        }
        if let Some(writer) = writer {
            writer.await??;
        }
        drained.context("Timed out stopping freefall-rtc")?
    };
    let (closed, reset) = tokio::join!(close, backend.reset());
    if *ready.borrow() {
        session::clear_speech(opts.transport());
    }
    if let Err(e) = &result
        && reset.is_err()
    {
        eprintln!("[SESSION] {e:#}");
    }
    reset?;
    result?;
    if !interrupted {
        closed?;
    }
    Ok(())
}

/// Run the native Rust WebRTC session under external UI control.
/// Cancellation immediately stops signaling or in-flight actions, terminates
/// `freefall-rtc`, releases any held input, and clears the overlay.
pub async fn run_controlled(
    opts: &Options,
    mut backend: Backend,
    trace: Trace,
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let _ = observer.send(SessionEvent::State(ConnectionState::Connecting));
    let limit = opts.limit();
    let deadline = limit.map(|d| tokio::time::Instant::now() + d);

    if opts.mode != Mode::Sandbox {
        const STARTUP_CAPTURE_TIMEOUT: Duration = Duration::from_secs(10);
        let capture_deadline = match deadline {
            Some(dl) => dl.min(tokio::time::Instant::now() + STARTUP_CAPTURE_TIMEOUT),
            None => tokio::time::Instant::now() + STARTUP_CAPTURE_TIMEOUT,
        };
        let capture_check = async {
            tokio::time::timeout_at(
                capture_deadline,
                backend.capture.frame(FrameEncoding::NativeRaw),
            )
            .await
            .context("Timed out checking screen capture")?
            .context("Cannot capture the screen before connecting")
        };
        let checked = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                let reset = backend.reset().await;
                if let Err(e) = &reset {
                    let _ = observer.send(SessionEvent::Log(format!("Reset error: {e:#}")));
                }
                let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
                return reset;
            }
            frame = capture_check => frame,
        };
        if let Err(e) = checked {
            let reset = backend.reset().await;
            let _ = observer.send(SessionEvent::Log(format!("Capture error: {e:#}")));
            if let Err(reset_err) = &reset {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
            let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
            reset?;
            return Err(e);
        }
    }

    let mut worker = match Worker::start("freefall-rtc", []) {
        Ok(worker) => worker,
        Err(e) => {
            let reset = backend.reset().await;
            let _ = observer.send(SessionEvent::Log(format!("Media worker error: {e:#}")));
            if let Err(reset_err) = &reset {
                let _ = observer.send(SessionEvent::Log(format!("Reset error: {reset_err:#}")));
            }
            let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));
            reset?;
            return Err(e);
        }
    };

    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let (session, events, peer) = session::pair(opts, &trace, &backend.capture);
    let session = session
        .with_observer(observer.clone())
        .with_ice_tracker(Arc::clone(&ice));
    let ready = peer.ready;
    let mut writer = None;
    let mut cancelled = false;

    let limit_wait = async {
        match deadline {
            Some(dl) => tokio::time::sleep_until(dl).await,
            None => std::future::pending().await,
        }
    };

    let result = {
        let exchange = async {
            handshake(
                opts,
                &backend,
                &mut worker,
                &trace,
                session.planner_client(),
                session.memory.clone(),
                &ice,
            )
            .await?;
            let stdin = worker.writer.take().context("Media input closed")?;
            writer = Some(tokio::spawn(write(stdin, peer.outgoing)));
            tokio::select! {
                result = session.run_with_control(&mut backend, events, Some(control)) => result?,
                result = read(&mut worker.reader, peer.incoming, &ice) => result?,
            }
            ensure!(
                *ready.borrow(),
                "{}",
                ice.lock()
                    .unwrap()
                    .format_startup_error("Connection closed before the session started")
            );
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                cancelled = true;
                Ok(())
            }
            result = exchange => result,
            _ = limit_wait => {
                if *ready.borrow() {
                    if let Some(limit) = limit {
                        let msg = format!("Reached {}s session limit", limit.as_secs_f64());
                        println!("[TIMEOUT] {msg}");
                        let _ = observer.send(SessionEvent::Log(msg));
                    }
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(
                        "{}",
                        ice.lock()
                            .unwrap()
                            .format_startup_error("Timed out before the session started")
                    ))
                }
            }
        }
    };

    trace.record("end", &json!({"transport":"rust"}));
    let close = async {
        let drained = timeout(Duration::from_secs(3), drain(&mut worker, &trace)).await;
        if drained.is_err() {
            let _ = worker.child.kill().await;
        }
        if let Some(writer) = writer {
            let _ = writer.await;
        }
        drained.context("Timed out stopping freefall-rtc")?
    };
    let (closed, reset) = tokio::join!(close, backend.reset());
    if *ready.borrow() {
        session::clear_speech(opts.transport());
    }

    if let Err(e) = &result {
        let _ = observer.send(SessionEvent::Log(format!("Session error: {e:#}")));
    }
    if let Err(e) = &reset {
        let _ = observer.send(SessionEvent::Log(format!("Reset error: {e:#}")));
    }
    let _ = observer.send(SessionEvent::State(ConnectionState::Disconnected));

    reset?;
    result?;
    if !cancelled {
        closed?;
    }
    Ok(())
}

#[tokio::test]
async fn worker_exit_preserves_the_fatal_diagnostic() {
    use clap::Parser;
    use tokio::io::AsyncBufReadExt;
    let output = b"{\"kind\":\"fatal\",\"message\":\"Audio negotiation failed\"}\n";
    let opts = Options::parse_from(["freefall"]);
    let capture = crate::backend::Capture::new(crate::backend::capture::Source::Unavailable(
        Default::default(),
    ));
    let (_, _rx, peer) = session::pair(&opts, &Trace::default(), &capture);
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let error = read(&mut output.as_slice().lines(), peer.incoming, &ice)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Audio negotiation failed");
}

#[tokio::test]
async fn writer_frames_raw_jpeg_json_repeats_identical_and_ignores_dropped_obsolete() -> Result<()>
{
    use crate::frame::{IncomingPacket, RawFrameRef, RawPixelFormat, classify_packet};
    use clap::Parser;

    let opts = Options::parse_from(["freefall"]);
    let trace = Trace::default();
    let backend = Backend::open(&opts).await?;
    let capture = backend.capture.clone();
    let (session, _events, peer) = session::pair(&opts, &trace, &capture);

    let (tx, rx) = mpsc::channel(8);
    let mut wire = Vec::new();

    let frame_a = VideoFrame::rgb24(4, 2, vec![11u8; 4 * 2 * 3])?;
    let frame_b = VideoFrame::rgb24(4, 2, vec![99u8; 4 * 2 * 3])?;
    let frame_jpeg = VideoFrame::jpeg(vec![0xff, 0xd8, 0xaa, 0xbb, 0xff, 0xd9]);

    // 1. JSON control event
    tx.send(Packet::Json(json!({"kind":"mic","enabled":false})))
        .await?;
    // 2. First raw RGB24 frame -> full header + pixels
    let (d1, w1) = session.test_delivery(0, capture.banner_revision());
    tx.send(Packet::Frame(frame_a.clone(), d1)).await?;
    // 3. Identical consecutive raw frame -> compact 4-byte Repeat packet
    let (d2, w2) = session.test_delivery(0, capture.banner_revision());
    tx.send(Packet::Frame(frame_a.clone(), d2)).await?;
    // 4. Obsolete changed frame (stale banner revision) -> skipped without updating last_sent
    let (d3, w3) = session.test_delivery(0, capture.banner_revision() + 99);
    tx.send(Packet::Frame(frame_b.clone(), d3)).await?;
    // 5. Same as frame_a again -> STILL Repeat because frame_b was never written!
    let (d4, w4) = session.test_delivery(0, capture.banner_revision());
    tx.send(Packet::Frame(frame_a, d4)).await?;
    // 6. Real changed frame -> full header + new pixels
    let (d5, w5) = session.test_delivery(0, capture.banner_revision());
    tx.send(Packet::Frame(frame_b, d5)).await?;
    // 7. JPEG pass-through frame -> raw JPEG bytes, followed by Repeat
    let (d6, w6) = session.test_delivery(0, capture.banner_revision());
    tx.send(Packet::Frame(frame_jpeg.clone(), d6)).await?;
    let (d7, w7) = session.test_delivery(0, capture.banner_revision());
    tx.send(Packet::Frame(frame_jpeg, d7)).await?;
    drop(tx);
    drop(peer);

    write(&mut wire, rx).await?;
    for wait in [w1, w2, w3, w4, w5, w6, w7] {
        wait.await?;
    }

    // Parse all length-prefixed packets back out of `wire`.
    let mut cursor = wire.as_slice();
    let mut packets = Vec::new();
    while !cursor.is_empty() {
        let len = u32::from_be_bytes(cursor[..4].try_into().unwrap()) as usize;
        cursor = &cursor[4..];
        packets.push(&cursor[..len]);
        cursor = &cursor[len..];
    }
    assert_eq!(packets.len(), 7);
    assert!(matches!(
        classify_packet(packets[0])?,
        IncomingPacket::Json(_)
    ));
    assert_eq!(
        classify_packet(packets[1])?,
        IncomingPacket::Raw(RawFrameRef {
            format: RawPixelFormat::Rgb24,
            width: 4,
            height: 2,
            data: &[11u8; 24],
        })
    );
    assert_eq!(classify_packet(packets[2])?, IncomingPacket::Repeat);
    assert_eq!(classify_packet(packets[3])?, IncomingPacket::Repeat);
    assert_eq!(
        classify_packet(packets[4])?,
        IncomingPacket::Raw(RawFrameRef {
            format: RawPixelFormat::Rgb24,
            width: 4,
            height: 2,
            data: &[99u8; 24],
        })
    );
    assert_eq!(
        classify_packet(packets[5])?,
        IncomingPacket::Jpeg(&[0xff, 0xd8, 0xaa, 0xbb, 0xff, 0xd9])
    );
    assert_eq!(classify_packet(packets[6])?, IncomingPacket::Repeat);
    Ok(())
}

#[tokio::test]
async fn worker_ice_state_updates_tracker_silently_without_forwarding_logs() {
    use clap::Parser;
    use tokio::io::AsyncBufReadExt;

    let output = concat!(
        "{\"kind\":\"ice_state\",\"state\":\"checking\"}\n",
        "{\"kind\":\"ice_state\",\"state\":\"connected\"}\n",
    );
    let opts = Options::parse_from(["freefall"]);
    let capture = crate::backend::Capture::new(crate::backend::capture::Source::Unavailable(
        Default::default(),
    ));
    let (_, mut rx, peer) = session::pair(&opts, &Trace::default(), &capture);
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    ice.lock().unwrap().record_remote_sdp(concat!(
        "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
        "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
    ));

    let err = read(&mut output.as_bytes().lines(), peer.incoming, &ice)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Media worker closed unexpectedly");
    assert_eq!(ice.lock().unwrap().state(), IceState::Connected);
    assert!(ice.lock().unwrap().ever_connected());
    assert!(
        rx.try_recv().is_err(),
        "ice_state must not forward noise events to session"
    );
}
