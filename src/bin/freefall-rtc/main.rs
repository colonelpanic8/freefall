//! Credential-free WebRTC worker. Stdin carries length-prefixed JSON, JPEG,
//! raw RGB24/I420 frames, or repeat-frame markers; stdout emits one JSON event
//! per line. The parent owns signaling and input.

mod audio;
mod http_proxy;
mod peer;

use std::io::{self, Read, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use freefall::frame::{
    IncomingPacket, MAX_MEDIA_PACKET_SIZE, RawFrameRef, RawPixelFormat, classify_packet,
};
use jpeg_decoder::{Decoder, PixelFormat};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile};
use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSlices, YUVSource};
use rtc::rtp_transceiver::RTCRtpTransceiverDirection;
use serde_json::{Value, json};
use tokio::time;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::peer_connection::{RTCSessionDescription, SettingEngine};

use peer::{Events, Peer, SampleTrack};

fn send(value: Value) {
    let _ = writeln!(io::stdout().lock(), "{value}");
}

fn log(message: impl AsRef<str>) {
    send(json!({"kind":"log", "message":message.as_ref()}));
}

fn read_message(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..])?;
    let len = u32::from_be_bytes(header) as usize;
    ensure!(
        (1..=MAX_MEDIA_PACKET_SIZE).contains(&len),
        "invalid input size"
    );
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

fn encoder() -> Result<Encoder> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(3_000_000))
        .max_frame_rate(FrameRate::from_hz(15.0))
        .profile(Profile::Baseline)
        .intra_frame_period(IntraFramePeriod::from_num_frames(20))
        .skip_frames(true);
    Ok(Encoder::with_api_config(
        OpenH264API::from_source(),
        config,
    )?)
}

fn write_rgb_into_yuv(slot: &mut Option<YUVBuffer>, rgb: &[u8], dims: (usize, usize)) {
    let source = RgbSliceU8::new(rgb, dims);
    match slot.as_mut() {
        Some(yuv) if yuv.dimensions() == dims => yuv.read_rgb8(source),
        _ => *slot = Some(YUVBuffer::from_rgb8_source(source)),
    }
}

fn decode_jpeg_rgb(jpeg: &[u8]) -> Result<(Vec<u8>, (usize, usize))> {
    let mut decoder = Decoder::new(jpeg);
    decoder.set_max_decoding_buffer_size(32 * 1024 * 1024);
    let rgb = decoder.decode()?;
    let info = decoder.info().context("missing JPEG dimensions")?;
    let dims = (usize::from(info.width), usize::from(info.height));
    ensure!(
        info.pixel_format == PixelFormat::RGB24
            && dims.0.is_multiple_of(2)
            && dims.1.is_multiple_of(2),
        "expected even RGB frame"
    );
    Ok((rgb, dims))
}

struct FrameEncoder {
    encoder: Encoder,
    /// Last ingested full video packet (JPEG or Raw), retained for duplicate
    /// detection, repeat-frame handling, zero-copy I420 slicing, and deferred
    /// conversion if a frame arrives before WebRTC reaches `Connected`.
    last_packet: Vec<u8>,
    /// Reusable YUV420 buffer populated for JPEG and RGB24 inputs.
    cached_yuv: Option<YUVBuffer>,
    /// True once `last_packet` has already been decoded/converted (or prepared
    /// for direct I420 encoding) at least once.
    prepared: bool,
    #[cfg(test)]
    conversions: u64,
    #[cfg(test)]
    cache_hits: u64,
}

impl FrameEncoder {
    fn new() -> Result<Self> {
        Ok(Self {
            encoder: encoder()?,
            last_packet: Vec::new(),
            cached_yuv: None,
            prepared: false,
            #[cfg(test)]
            conversions: 0,
            #[cfg(test)]
            cache_hits: 0,
        })
    }

    fn ingest(&mut self, packet: Vec<u8>) -> Result<()> {
        match classify_packet(&packet)? {
            IncomingPacket::Repeat => {
                ensure!(
                    !self.last_packet.is_empty(),
                    "received repeat frame before any full frame"
                );
            }
            IncomingPacket::Jpeg(_) | IncomingPacket::Raw(_) => {
                if packet != self.last_packet {
                    self.last_packet = packet;
                    self.prepared = false;
                }
            }
            IncomingPacket::Json(_) => bail!("expected video frame packet"),
        }
        Ok(())
    }

    fn encode_current(&mut self) -> Result<Bytes> {
        ensure!(!self.last_packet.is_empty(), "no video frame ingested");
        match classify_packet(&self.last_packet)? {
            IncomingPacket::Raw(RawFrameRef {
                format: RawPixelFormat::I420,
                width,
                height,
                data,
            }) => {
                if self.prepared {
                    #[cfg(test)]
                    {
                        self.cache_hits += 1;
                    }
                } else {
                    self.prepared = true;
                }
                let (w, h) = (width as usize, height as usize);
                let y_len = w * h;
                let uv_len = y_len / 4;
                let y = &data[..y_len];
                let u = &data[y_len..y_len + uv_len];
                let v = &data[y_len + uv_len..];
                let slices = YUVSlices::new((y, u, v), (w, h), (w, w / 2, w / 2));
                Ok(self.encoder.encode(&slices)?.to_vec().into())
            }
            IncomingPacket::Raw(RawFrameRef {
                format: RawPixelFormat::Rgb24,
                width,
                height,
                data,
            }) => {
                if self.prepared {
                    #[cfg(test)]
                    {
                        self.cache_hits += 1;
                    }
                } else {
                    write_rgb_into_yuv(
                        &mut self.cached_yuv,
                        data,
                        (width as usize, height as usize),
                    );
                    #[cfg(test)]
                    {
                        self.conversions += 1;
                    }
                    self.prepared = true;
                }
                let yuv = self.cached_yuv.as_ref().context("missing cached YUV")?;
                Ok(self.encoder.encode(yuv)?.to_vec().into())
            }
            IncomingPacket::Jpeg(jpeg) => {
                if self.prepared {
                    #[cfg(test)]
                    {
                        self.cache_hits += 1;
                    }
                } else {
                    let decoded = decode_jpeg_rgb(jpeg);
                    let (rgb, dims) = match decoded {
                        Ok(ok) => ok,
                        Err(err) => {
                            self.last_packet.clear();
                            self.prepared = false;
                            return Err(err);
                        }
                    };
                    write_rgb_into_yuv(&mut self.cached_yuv, &rgb, dims);
                    #[cfg(test)]
                    {
                        self.conversions += 1;
                    }
                    self.prepared = true;
                }
                let yuv = self.cached_yuv.as_ref().context("missing cached YUV")?;
                Ok(self.encoder.encode(yuv)?.to_vec().into())
            }
            IncomingPacket::Repeat | IncomingPacket::Json(_) => {
                bail!("unexpected cached packet type")
            }
        }
    }

    #[cfg(test)]
    fn encode_packet(&mut self, packet: Vec<u8>) -> Result<Bytes> {
        self.ingest(packet)?;
        self.encode_current()
    }
}

/// Forward command channel events to the parent as JSON lines.
fn forward_channel(dc: Arc<dyn DataChannel>, emit: impl Fn(Value) + Send + 'static) {
    let note = |message: &str| json!({"kind":"log", "message":message});
    tokio::spawn(async move {
        while let Some(event) = dc.poll().await {
            match event {
                DataChannelEvent::OnOpen => emit(json!({"kind":"dc_open"})),
                DataChannelEvent::OnClose => emit(json!({"kind":"dc_closed"})),
                DataChannelEvent::OnMessage(msg) => emit(match std::str::from_utf8(&msg.data) {
                    Ok(raw) => json!({"kind":"dc_recv","raw":raw}),
                    Err(_) => note("[RTC] Ignored non-UTF8 data channel message"),
                }),
                DataChannelEvent::OnError => emit(note("[RTC] Channel error")),
                _ => {}
            }
        }
    });
}

const MIN_BINARY_HISTORY_FRAME: usize = 24;
const MAX_BINARY_HISTORY_FRAME: usize = 24 + 32 * 1024;
const MAX_BINARY_HISTORY_BASE64: usize = MAX_BINARY_HISTORY_FRAME.div_ceil(3) * 4;

fn decode_binary_frame(msg: &Value) -> Result<Vec<u8>> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let encoded = msg["data"].as_str().context("Missing history data")?;
    ensure!(
        encoded.len() <= MAX_BINARY_HISTORY_BASE64,
        "Invalid history frame size"
    );
    let data = STANDARD.decode(encoded)?;
    ensure!(
        (MIN_BINARY_HISTORY_FRAME..=MAX_BINARY_HISTORY_FRAME).contains(&data.len()),
        "Invalid history frame size"
    );
    Ok(data)
}

async fn run(
    pc: &Peer,
    events: &Events,
    sound: &mut audio::Audio,
    proxy: Option<std::net::SocketAddrV4>,
) -> Result<()> {
    let audio = sound.add_tracks(pc).await?;
    let video = SampleTrack::add(
        pc,
        peer::h264(),
        "screen",
        RTCRtpTransceiverDirection::Sendonly,
    )
    .await?;
    let dc = pc
        .create_data_channel("", Some(peer::command_channel()))
        .await?;
    forward_channel(Arc::clone(&dc), send);

    pc.set_local_description(pc.create_offer(None).await?)
        .await?;
    time::timeout(Duration::from_secs(5), events.gathered()).await?;
    let offer = pc
        .local_description()
        .await
        .context("missing local offer")?;
    let (wire_offer, tunnel) = if let Some(proxy) = proxy {
        let (wire, port) = http_proxy::active_offer(&offer.sdp)?;
        (wire, Some((proxy, port)))
    } else {
        (offer.sdp, None)
    };
    send(json!({"kind":"offer","sdp":wire_offer}));
    events.mark_offer_sent();
    let mut reader = io::stdin().lock();
    let answer: Value =
        serde_json::from_slice(&read_message(&mut reader)?.context("missing answer")?)?;
    let sdp = answer["sdp"].as_str().context("expected SDP answer")?;
    events.record_remote_sdp(sdp);
    let (sdp, _relay) = if let Some((proxy, port)) = tunnel {
        match http_proxy::start(proxy, port, sdp).await {
            Ok((local_sdp, job)) => (local_sdp, Some(job)),
            Err(e) => {
                send(json!({"kind":"fatal","message":format!("RTC proxy: {e:#}")}));
                return Ok(());
            }
        }
    } else {
        (sdp.to_owned(), None)
    };
    let answer = RTCSessionDescription::answer(sdp)?;
    #[cfg(any(target_os = "linux", windows))]
    let audio = match sound.negotiate(audio, &answer) {
        Ok(tracks) => tracks,
        Err(e) => {
            send(json!({"kind":"fatal","message":format!("Audio negotiation failed: {e:#}")}));
            return Ok(());
        }
    };
    pc.set_remote_description(answer).await?;

    let mut encoder = FrameEncoder::new()?;
    let mut previous = Instant::now();
    let mut last_report = previous;
    let mut frames = 0u64;
    sound.start(audio, Arc::clone(&dc));
    while let Some(packet) = read_message(&mut reader)? {
        match classify_packet(&packet)? {
            IncomingPacket::Jpeg(_) | IncomingPacket::Raw(_) | IncomingPacket::Repeat => {
                encoder.ingest(packet)?;
                // RTP can start as soon as DTLS is ready, independently of the SCTP handshake.
                if !events.connected() {
                    continue;
                }
                if matches!(
                    dc.ready_state().await,
                    Ok(rtc::data_channel::RTCDataChannelState::Connecting)
                ) && last_report.elapsed() > Duration::from_secs(1)
                {
                    last_report = Instant::now();
                    let sctp = match pc.sctp().await {
                        Some(sctp) => sctp
                            .state()
                            .await
                            .map_or_else(|e| e.to_string(), |state| state.to_string()),
                        None => "unavailable".to_owned(),
                    };
                    log(format!("[RTC] Waiting for data channel, SCTP {sctp}"));
                }
                let data = encoder.encode_current()?;
                let now = Instant::now();
                let duration =
                    (now - previous).clamp(Duration::from_millis(1), Duration::from_millis(250));
                previous = now;
                if !data.is_empty() {
                    video.write(data, duration).await?;
                    frames += 1;
                    if frames == 1 || frames.is_multiple_of(50) {
                        log(format!("[RTC] Sent {frames} H.264 frames"));
                    }
                }
            }
            IncomingPacket::Json(json) => {
                let msg: Value = serde_json::from_slice(json)?;
                match msg["kind"].as_str() {
                    Some("dc_binary") => {
                        let data = decode_binary_frame(&msg)?;
                        dc.send(bytes::BytesMut::from(data.as_slice())).await?;
                    }
                    Some("dc_send") => {
                        dc.send_text(&msg["event"].to_string()).await?;
                    }
                    Some("mic") => sound.set_mic(msg["enabled"].as_bool().context("mic.enabled")?),
                    _ => bail!("unknown parent message"),
                }
            }
        }
    }
    Ok(())
}

#[tokio::main(worker_threads = 3)]
async fn main() -> Result<()> {
    let config = read_message(&mut io::stdin().lock())?.context("missing config")?;
    let mut config: Value = serde_json::from_slice(&config)?;
    let proxy_config = config
        .as_object_mut()
        .context("expected config object")?
        .remove("http_proxy");
    let options: audio::Options = serde_json::from_value(config)?;
    let mut sound = audio::Audio::open(&options)?;
    let proxy = http_proxy::configure(proxy_config)?;
    let (events, tracks) = Events::new(send);
    let pc = if proxy.is_some() {
        events.set_http_proxy();
        peer::build(
            http_proxy::settings(),
            events.clone(),
            &http_proxy::UDP_ADDRS,
            &[],
        )
        .await?
    } else {
        peer::build(
            SettingEngine::default(),
            events.clone(),
            &peer::ANY_ADDRS,
            &peer::ANY_ADDRS,
        )
        .await?
    };
    sound.receive(tracks);
    let result = run(&pc, &events, &mut sound, proxy).await;
    sound.finish().await?;
    pc.close().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall::frame::{REPEAT_FRAME_MAGIC, VideoFrame};
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};

    use freefall::ice::{IceState, IceTracker};
    use peer::{ice_state_events, map_ice_state};
    use std::sync::Mutex;
    use webrtc::peer_connection::{PeerConnectionBuilder, RTCIceConnectionState};

    const SESSION_CREATED: &str = r#"{"type":"session.created"}"#;

    /// Sans-IO peers exchanging datagrams in memory. Each turn a peer reads everything that
    /// reached it before polling events, which is how the async driver drains bursts: the
    /// service's first message can arrive in the same sweep as the end of the SCTP handshake.
    mod sansio {
        use anyhow::Result;
        use rtc::data_channel::RTCDataChannelInit;
        use rtc::peer_connection::configuration::RTCConfigurationBuilder;
        use rtc::peer_connection::configuration::setting_engine::SettingEngineBuilder;
        use rtc::peer_connection::event::{RTCDataChannelEvent, RTCPeerConnectionEvent};
        use rtc::peer_connection::message::RTCMessage;
        use rtc::peer_connection::transport::{
            CandidateConfig, CandidateHostConfig, RTCDtlsRole, RTCIceCandidate,
        };
        use rtc::peer_connection::{RTCPeerConnection, RTCPeerConnectionBuilder};
        use rtc::sansio::Protocol;
        use rtc::shared::{TaggedBytesMut, TransportContext, TransportProtocol};
        use std::net::SocketAddr;
        use std::time::Instant;

        pub struct Peer {
            pub pc: RTCPeerConnection,
            pub addr: SocketAddr,
            inbox: Vec<TaggedBytesMut>,
            pub opened: bool,
            first: Option<&'static str>,
            pub received: Vec<String>,
        }

        impl Peer {
            pub fn new(
                addr: &str,
                answering_dtls_role: RTCDtlsRole,
                label: &str,
                init: RTCDataChannelInit,
                first: Option<&'static str>,
                now: Instant,
            ) -> Result<Self> {
                let addr: SocketAddr = addr.parse()?;
                let mut pc = RTCPeerConnectionBuilder::new()
                    .with_configuration(RTCConfigurationBuilder::new().build())
                    .with_setting_engine(
                        SettingEngineBuilder::new()
                            .with_answering_dtls_role(answering_dtls_role)
                            .build(),
                    )
                    .build(now)?;
                let host = CandidateHostConfig {
                    base_config: CandidateConfig {
                        network: "udp".to_owned(),
                        address: addr.ip().to_string(),
                        port: addr.port(),
                        component: 1,
                        ..Default::default()
                    },
                    ..Default::default()
                }
                .new_candidate_host()?;
                pc.add_local_candidate(RTCIceCandidate::from(&host).to_json()?)?;
                pc.create_data_channel(label, Some(init))?;
                Ok(Self {
                    pc,
                    addr,
                    inbox: Vec::new(),
                    opened: false,
                    first,
                    received: Vec::new(),
                })
            }

            pub fn idle(&self) -> bool {
                self.inbox.is_empty()
            }

            pub fn turn(&mut self, now: Instant) -> Result<Vec<TaggedBytesMut>> {
                for datagram in self.inbox.drain(..) {
                    self.pc.handle_read(datagram)?;
                }
                while let Some(event) = self.pc.poll_event() {
                    if let RTCPeerConnectionEvent::OnDataChannel(RTCDataChannelEvent::OnOpen(id)) =
                        event
                    {
                        self.opened = true;
                        if let Some(first) = self.first {
                            self.pc
                                .data_channel(id)
                                .expect("open channel")
                                .send_text(now, first)?;
                        }
                    }
                }
                while let Some(read) = self.pc.poll_read() {
                    if let RTCMessage::DataChannelMessage(_, message) = read.message {
                        self.received
                            .push(String::from_utf8_lossy(&message.data).into_owned());
                    }
                }
                let mut written = Vec::new();
                while let Some(datagram) = self.pc.poll_write() {
                    written.push(datagram);
                }
                Ok(written)
            }

            pub fn deliver(
                &mut self,
                from: SocketAddr,
                datagrams: Vec<TaggedBytesMut>,
                now: Instant,
            ) {
                for datagram in datagrams {
                    self.inbox.push(TaggedBytesMut {
                        now,
                        transport: TransportContext {
                            local_addr: self.addr,
                            peer_addr: from,
                            ecn: None,
                            transport_protocol: TransportProtocol::UDP,
                        },
                        message: datagram.message,
                    });
                }
            }
        }
    }

    /// Retained across dependency updates: freefall must not lose `session.created` when the
    /// service sends it the moment its side of the pre-negotiated channel opens, whichever
    /// side ends up as the SCTP client.
    #[test]
    fn session_created_sent_with_the_sctp_handshake_reaches_the_command_channel() -> Result<()> {
        use rtc::peer_connection::transport::RTCDtlsRole;
        use rtc::sansio::Protocol;
        for service_role in [RTCDtlsRole::Client, RTCDtlsRole::Server] {
            let start = Instant::now();
            let mut now = start;
            let mut client = sansio::Peer::new(
                "127.0.0.1:50000",
                RTCDtlsRole::Server,
                "",
                peer::command_channel(),
                None,
                now,
            )?;
            let mut service = sansio::Peer::new(
                "127.0.0.1:50001",
                service_role,
                "",
                peer::command_channel(),
                Some(SESSION_CREATED),
                now,
            )?;
            let offer = client.pc.create_offer(None)?;
            client.pc.set_local_description(now, offer.clone())?;
            service.pc.set_remote_description(now, offer)?;
            let answer = service.pc.create_answer(None)?;
            service.pc.set_local_description(now, answer.clone())?;
            client.pc.set_remote_description(now, answer)?;

            for _ in 0..10_000 {
                if !client.received.is_empty() || now - start > Duration::from_secs(30) {
                    break;
                }
                let written = client.turn(now)?;
                service.deliver(client.addr, written, now);
                let written = service.turn(now)?;
                client.deliver(service.addr, written, now);
                if client.idle() && service.idle() {
                    let Some(next) = [client.pc.poll_timeout(), service.pc.poll_timeout()]
                        .into_iter()
                        .flatten()
                        .min()
                    else {
                        break;
                    };
                    now = now.max(next);
                    client.pc.handle_timeout(now)?;
                    service.pc.handle_timeout(now)?;
                }
            }
            assert!(client.opened && service.opened, "{service_role:?}");
            assert_eq!(client.received, [SESSION_CREATED], "{service_role:?}");
            client.pc.close()?;
            service.pc.close()?;
        }
        Ok(())
    }

    #[test]
    fn binary_history_frame_decoder_enforces_size_bounds() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        for valid in [MIN_BINARY_HISTORY_FRAME, MAX_BINARY_HISTORY_FRAME] {
            let raw = vec![0xAB; valid];
            let msg = json!({"kind": "dc_binary", "data": STANDARD.encode(&raw)});
            assert_eq!(decode_binary_frame(&msg)?, raw);
        }
        for invalid in [
            0,
            MIN_BINARY_HISTORY_FRAME - 1,
            MAX_BINARY_HISTORY_FRAME + 1,
        ] {
            let msg = json!({"kind": "dc_binary", "data": STANDARD.encode(vec![0u8; invalid])});
            assert!(decode_binary_frame(&msg).is_err(), "size {invalid}");
        }
        assert!(decode_binary_frame(&json!({"kind": "dc_binary", "data": "!!!"})).is_err());
        assert!(decode_binary_frame(&json!({"kind": "dc_binary"})).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn binary_history_frame_travels_as_binary_on_channel_zero() -> Result<()> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        use webrtc::peer_connection::{PeerConnection, SettingEngineBuilder};
        let (events, _tracks) = Events::new(|_| {});
        let local = peer::build(
            SettingEngineBuilder::new()
                .with_include_loopback_candidate(true)
                .build(),
            events.clone(),
            &["127.0.0.1:0"],
            &[],
        )
        .await?;
        let dc = local
            .create_data_channel("", Some(peer::command_channel()))
            .await?;
        local
            .set_local_description(local.create_offer(None).await?)
            .await?;
        time::timeout(Duration::from_secs(5), events.gathered()).await?;
        let offer = local.local_description().await.context("offer")?;

        let (gathered, done) = tokio::sync::oneshot::channel();
        let remote = PeerConnectionBuilder::new()
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_include_loopback_candidate(true)
                    .build(),
            )
            .with_handler(Arc::new(Remote {
                gathering: Mutex::new(Some(gathered)),
            }))
            .with_udp_addrs(vec!["127.0.0.1:0".to_owned()])
            .with_tcp_addrs(Vec::<String>::new())
            .build()
            .await?;
        let service = remote
            .create_data_channel("", Some(peer::command_channel()))
            .await?;
        remote.set_remote_description(offer).await?;
        remote
            .set_local_description(remote.create_answer(None).await?)
            .await?;
        time::timeout(Duration::from_secs(5), done).await??;
        let answer = remote.local_description().await.context("answer")?;
        local.set_remote_description(answer).await?;

        time::timeout(Duration::from_secs(10), async {
            while !matches!(
                dc.poll().await.context("local channel closed")?,
                DataChannelEvent::OnOpen
            ) {}
            while !matches!(
                service.poll().await.context("service channel closed")?,
                DataChannelEvent::OnOpen
            ) {}
            Ok::<_, anyhow::Error>(())
        })
        .await??;

        let mut frame = Vec::with_capacity(28);
        frame.extend(2u64.to_be_bytes());
        frame.extend(0u64.to_be_bytes());
        frame.extend(0u32.to_be_bytes());
        frame.extend(1u32.to_be_bytes());
        frame.extend([0x1f, 0x8b, 0x08, 0x00]);
        let decoded =
            decode_binary_frame(&json!({"kind": "dc_binary", "data": STANDARD.encode(&frame)}))?;
        dc.send(bytes::BytesMut::from(decoded.as_slice())).await?;

        let received = time::timeout(Duration::from_secs(5), async {
            loop {
                match service.poll().await.context("service channel closed")? {
                    DataChannelEvent::OnMessage(msg) => break Ok::<_, anyhow::Error>(msg),
                    _ => continue,
                }
            }
        })
        .await??;
        assert!(!received.is_string);
        assert_eq!(received.data.as_ref(), frame.as_slice());

        local.close().await?;
        remote.close().await?;
        Ok(())
    }

    #[derive(Default)]
    struct Remote {
        gathering: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    }

    #[async_trait::async_trait]
    impl webrtc::peer_connection::PeerConnectionEventHandler for Remote {
        async fn on_ice_gathering_state_change(
            &self,
            state: webrtc::peer_connection::RTCIceGatheringState,
        ) {
            if state == webrtc::peer_connection::RTCIceGatheringState::Complete
                && let Some(done) = self.gathering.lock().unwrap().take()
            {
                let _ = done.send(());
            }
        }
    }

    fn without_candidates(sdp: &str) -> String {
        sdp.split_inclusive('\n')
            .filter(|line| !line.starts_with("a=candidate:"))
            .collect()
    }

    /// Issue #63: the service may only be reachable through its passive ICE-TCP candidates,
    /// listed in a non-trickle answer. The native peer has to dial them itself.
    #[tokio::test]
    async fn native_peer_dials_passive_tcp_candidates_from_the_answer() -> Result<()> {
        use rtc::ice::network_type::NetworkType;
        use webrtc::peer_connection::{PeerConnection, SettingEngineBuilder};
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let (events, _tracks) = Events::new(|_| {});
        let local = peer::build(
            SettingEngineBuilder::new()
                .with_include_loopback_candidate(true)
                .build(),
            events.clone(),
            &["127.0.0.1:0"],
            &["127.0.0.1:0"],
        )
        .await?;
        let dc = local
            .create_data_channel("", Some(peer::command_channel()))
            .await?;
        forward_channel(dc, move |v| sink.lock().unwrap().push(v));
        local
            .set_local_description(local.create_offer(None).await?)
            .await?;
        time::timeout(Duration::from_secs(5), events.gathered()).await?;
        let offer = local.local_description().await.context("offer")?;
        // The service cannot reach the client's host candidates.
        let offer = RTCSessionDescription::offer(without_candidates(&offer.sdp))?;

        let (gathered, done) = tokio::sync::oneshot::channel();
        let handler = Arc::new(Remote {
            gathering: Mutex::new(Some(gathered)),
        });
        let remote = PeerConnectionBuilder::new()
            .with_setting_engine(
                SettingEngineBuilder::new()
                    .with_include_loopback_candidate(true)
                    .with_network_types(vec![NetworkType::Tcp4])
                    .build(),
            )
            .with_handler(handler)
            .with_udp_addrs(Vec::<String>::new())
            .with_tcp_addrs(vec!["127.0.0.1:0".to_owned()])
            .build()
            .await?;
        let service = remote
            .create_data_channel("", Some(peer::command_channel()))
            .await?;
        remote.set_remote_description(offer).await?;
        remote
            .set_local_description(remote.create_answer(None).await?)
            .await?;
        time::timeout(Duration::from_secs(5), done).await??;
        let answer = remote.local_description().await.context("answer")?;
        let candidates: Vec<_> = answer
            .sdp
            .lines()
            .filter(|line| line.starts_with("a=candidate:"))
            .collect();
        assert!(
            candidates.iter().all(|c| c.contains(" tcp "))
                && candidates.iter().any(|c| c.contains("tcptype passive")),
            "{candidates:?}"
        );
        local.set_remote_description(answer).await?;

        time::timeout(Duration::from_secs(10), async {
            while !matches!(
                service.poll().await.context("service channel closed")?,
                DataChannelEvent::OnOpen
            ) {}
            service.send_text(SESSION_CREATED).await?;
            while !emitted
                .lock()
                .unwrap()
                .contains(&json!({"kind":"dc_recv","raw":SESSION_CREATED}))
            {
                time::sleep(Duration::from_millis(10)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        assert!(events.connected());
        local.close().await?;
        remote.close().await?;
        Ok(())
    }

    fn framed(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(4 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn make_solid_jpeg(width: u32, height: u32, rgb: [u8; 3]) -> Result<Vec<u8>> {
        let mut pixels = Vec::with_capacity((width * height * 3) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&rgb);
        }
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 85).encode(
            &pixels,
            width,
            height,
            ExtendedColorType::Rgb8,
        )?;
        Ok(jpeg)
    }

    #[test]
    fn framed_messages_survive_back_to_back_video_and_json() -> Result<()> {
        let rgb_wire = VideoFrame::rgb24(4, 2, vec![7u8; 4 * 2 * 3])?.to_wire_bytes()?;
        let i420_wire = VideoFrame::i420(4, 2, vec![128u8; 4 * 2 * 3 / 2])?.to_wire_bytes()?;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&framed(&[0xff, 0xd8, 0x01]));
        bytes.extend_from_slice(&framed(&rgb_wire));
        bytes.extend_from_slice(&framed(&REPEAT_FRAME_MAGIC));
        bytes.extend_from_slice(&framed(&i420_wire));
        bytes.extend_from_slice(&framed(b"{}"));

        let mut stream = bytes.as_slice();
        let m1 = read_message(&mut stream)?.unwrap();
        assert!(matches!(
            classify_packet(&m1)?,
            IncomingPacket::Jpeg([255, 216, 1])
        ));
        let m2 = read_message(&mut stream)?.unwrap();
        assert!(matches!(
            classify_packet(&m2)?,
            IncomingPacket::Raw(RawFrameRef {
                format: RawPixelFormat::Rgb24,
                width: 4,
                height: 2,
                ..
            })
        ));
        let m3 = read_message(&mut stream)?.unwrap();
        assert_eq!(classify_packet(&m3)?, IncomingPacket::Repeat);
        let m4 = read_message(&mut stream)?.unwrap();
        assert!(matches!(
            classify_packet(&m4)?,
            IncomingPacket::Raw(RawFrameRef {
                format: RawPixelFormat::I420,
                width: 4,
                height: 2,
                ..
            })
        ));
        let m5 = read_message(&mut stream)?.unwrap();
        assert_eq!(classify_packet(&m5)?, IncomingPacket::Json(b"{}"));
        assert!(read_message(&mut stream)?.is_none());

        for mut invalid in [
            &b"\x00"[..],
            b"\0\0\0\0",
            b"\xff\xff\xff\xff",
            b"\0\0\0\x03ab",
        ] {
            assert!(read_message(&mut invalid).is_err());
        }
        Ok(())
    }

    #[test]
    fn wide_desktop_jpeg_encodes_and_decodes_on_one_track() -> Result<()> {
        use image::{Rgb, RgbImage, codecs::jpeg::JpegEncoder};
        let source = RgbImage::from_fn(1846, 720, |x, y| {
            if x < 405 || ((78..483).contains(&y) && x < 1126) {
                Rgb([225u8; 3])
            } else {
                Rgb([0; 3])
            }
        });
        let mut jpeg = Vec::new();
        JpegEncoder::new_with_quality(&mut jpeg, 80).encode_image(&source)?;
        let bytes = FrameEncoder::new()?.encode_packet(jpeg)?;
        let mut decoder = openh264::decoder::Decoder::new()?;
        let picture = decoder.decode(&bytes)?.context("wide IDR frame missing")?;
        assert_eq!(picture.dimensions(), (1846, 720));
        let stride = picture.strides().0;
        assert!(picture.y()[560 * stride + 120] > 180);
        assert!(picture.y()[560 * stride + 1500] < 30);
        Ok(())
    }

    #[test]
    fn kde_portal_raw_sizes_encode_and_decode_on_one_track() -> Result<()> {
        for (width, height) in [(1846, 720), (2460, 960), (2768, 1080)] {
            let source = image::RgbImage::from_fn(width, height, |x, y| {
                let vertical = x >= width * 3 / 4;
                let landscape = (height / 4..height * 3 / 4).contains(&y);
                image::Rgb([if vertical || landscape { 220 } else { 24 }; 3])
            });
            let packet = VideoFrame::from_rgb_image(source)?.to_wire_bytes()?;
            let bytes = FrameEncoder::new()?.encode_packet(packet)?;
            let mut decoder = openh264::decoder::Decoder::new()?;
            let picture = decoder.decode(&bytes)?.context("KDE IDR frame missing")?;
            assert_eq!(picture.dimensions(), (width as usize, height as usize));
            let stride = picture.strides().0;
            assert!(picture.y()[stride * (height as usize / 8) + width as usize / 8] < 50);
            assert!(picture.y()[stride * (height as usize / 8) + width as usize * 7 / 8] > 180);
        }
        Ok(())
    }

    #[test]
    fn first_h264_frame_decodes_without_prior_state() -> Result<()> {
        let mut codec = FrameEncoder::new()?;
        let rgb_packet = VideoFrame::rgb24(128, 64, vec![128u8; 128 * 64 * 3])?.to_wire_bytes()?;
        let encoded = codec.encode_packet(rgb_packet)?;
        let mut decoder = openh264::decoder::Decoder::new()?;
        let picture = decoder.decode(&encoded)?.context("missing key frame")?;
        assert_eq!(picture.dimensions(), (128, 64));
        assert!(picture.y().iter().all(|luma| (110..=145).contains(luma)));
        assert!(codec.encode_packet(b"not a JPEG".to_vec()).is_err());
        assert!(codec.encode_packet(vec![0xff, 0xd8, 0x00, 0x01]).is_err());
        // Failed JPEG decode must not leave a stale frame latched for Repeat.
        assert!(codec.encode_packet(REPEAT_FRAME_MAGIC.to_vec()).is_err());
        Ok(())
    }

    #[test]
    fn raw_rgb24_and_i420_frames_encode_with_color_fidelity() -> Result<()> {
        let mut codec = FrameEncoder::new()?;
        let mut decoder = openh264::decoder::Decoder::new()?;

        // RGB24 solid red frame: BT.601 luma ~81, U ~90, V ~239.
        let mut red_rgb = Vec::with_capacity(128 * 64 * 3);
        for _ in 0..(128 * 64) {
            red_rgb.extend_from_slice(&[255, 0, 0]);
        }
        let rgb_wire = VideoFrame::rgb24(128, 64, red_rgb)?.to_wire_bytes()?;
        let h264_rgb = codec.encode_packet(rgb_wire)?;
        let pic_rgb = decoder.decode(&h264_rgb)?.context("missing RGB picture")?;
        assert_eq!(pic_rgb.dimensions(), (128, 64));
        assert!(pic_rgb.y().iter().all(|&y| (65..=100).contains(&y)));
        assert!(pic_rgb.u().iter().all(|&u| (75..=108).contains(&u)));
        assert!(pic_rgb.v().iter().all(|&v| (220..=250).contains(&v)));
        assert_eq!(codec.conversions, 1);

        // I420 direct frame (bright green-ish Y=180, U=70, V=80): zero RGB->YUV conversion!
        let y_len = 128 * 64;
        let uv_len = y_len / 4;
        let mut i420 = Vec::with_capacity(y_len + 2 * uv_len);
        i420.resize(y_len, 180);
        i420.resize(y_len + uv_len, 70);
        i420.resize(y_len + 2 * uv_len, 80);
        let i420_wire = VideoFrame::i420(128, 64, i420)?.to_wire_bytes()?;
        let h264_i420 = codec.encode_packet(i420_wire)?;
        let pic_i420 = decoder
            .decode(&h264_i420)?
            .context("missing I420 picture")?;
        assert_eq!(pic_i420.dimensions(), (128, 64));
        assert!(pic_i420.y().iter().all(|&y| (165..=195).contains(&y)));
        assert!(pic_i420.u().iter().all(|&u| (55..=85).contains(&u)));
        assert!(pic_i420.v().iter().all(|&v| (65..=95).contains(&v)));
        assert_eq!(codec.conversions, 1);

        // Repeat of I420 frame hits cache without conversion.
        let h264_repeat = codec.encode_packet(REPEAT_FRAME_MAGIC.to_vec())?;
        assert!(!h264_repeat.is_empty());
        assert_eq!(codec.conversions, 1);
        assert_eq!(codec.cache_hits, 1);
        Ok(())
    }

    #[test]
    fn unchanged_frames_reuse_cached_yuv_and_preserve_keyframe_cadence() -> Result<()> {
        let mut codec = FrameEncoder::new()?;
        let mut decoder = openh264::decoder::Decoder::new()?;

        // Repeat before any full frame must fail.
        assert!(codec.ingest(REPEAT_FRAME_MAGIC.to_vec()).is_err());

        // Pre-connect ingest followed by Repeat after connecting converts lazily once.
        let dark_rgb = VideoFrame::rgb24(128, 64, vec![40u8; 128 * 64 * 3])?.to_wire_bytes()?;
        codec.ingest(dark_rgb.clone())?;
        assert_eq!(codec.conversions, 0);
        codec.ingest(REPEAT_FRAME_MAGIC.to_vec())?;
        let first = codec.encode_current()?;
        let pic = decoder.decode(&first)?.context("missing initial frame")?;
        assert!(pic.y().iter().all(|&y| (30..=65).contains(&y)));
        assert_eq!(codec.conversions, 1);
        assert_eq!(codec.cache_hits, 0);

        // Identical full RGB24 packet reuses cached YUV without reconverting.
        let dup_rgb = codec.encode_packet(dark_rgb)?;
        assert!(!dup_rgb.is_empty());
        let _ = decoder.decode(&dup_rgb)?;
        assert_eq!(codec.conversions, 1);
        assert_eq!(codec.cache_hits, 1);

        // 24 Repeat frames span intra_frame_period(20) and stay decodable (including a fresh decoder on a periodic IDR).
        let mut fresh_decoded = false;
        for _ in 0..24 {
            let encoded = codec.encode_packet(REPEAT_FRAME_MAGIC.to_vec())?;
            if !encoded.is_empty() {
                let _ = decoder.decode(&encoded)?;
                let mut late_joiner = openh264::decoder::Decoder::new()?;
                if let Ok(Some(idr)) = late_joiner.decode(&encoded) {
                    assert_eq!(idr.dimensions(), (128, 64));
                    fresh_decoded = true;
                }
            }
        }
        assert!(
            fresh_decoded,
            "expected a periodic IDR keyframe during static repeat cadence"
        );
        assert_eq!(codec.conversions, 1);
        assert_eq!(codec.cache_hits, 25);

        // Changing pixel content invalidates cache and encodes the new brightness.
        let bright_rgb = VideoFrame::rgb24(128, 64, vec![230u8; 128 * 64 * 3])?.to_wire_bytes()?;
        let changed = codec.encode_packet(bright_rgb)?;
        let pic = decoder.decode(&changed)?.context("missing changed frame")?;
        assert!(pic.y().iter().all(|&y| (195..=240).contains(&y)));
        assert_eq!(codec.conversions, 2);

        // Identical JPEG pass-through frames also reuse cached YUV without re-decoding JPEG.
        let jpeg = make_solid_jpeg(128, 64, [30, 200, 30])?;
        let h264_jpeg_1 = codec.encode_packet(jpeg.clone())?;
        assert!(!h264_jpeg_1.is_empty());
        assert_eq!(codec.conversions, 3);
        let h264_jpeg_2 = codec.encode_packet(jpeg)?;
        assert!(!h264_jpeg_2.is_empty());
        assert_eq!(codec.conversions, 3);
        assert_eq!(codec.cache_hits, 26);
        Ok(())
    }

    #[test]
    fn ice_state_events_stay_silent_on_healthy_and_log_on_failure() {
        let mut tracker = IceTracker::default();
        tracker.record_remote_sdp(concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 TCP 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
        ));

        for state in [
            RTCIceConnectionState::New,
            RTCIceConnectionState::Checking,
            RTCIceConnectionState::Connected,
            RTCIceConnectionState::Completed,
            RTCIceConnectionState::Closed,
        ] {
            let mapped = map_ice_state(state).unwrap();
            let events = ice_state_events(&mut tracker, mapped);
            assert_eq!(
                events,
                vec![json!({"kind": "ice_state", "state": mapped.as_str()})],
                "healthy state {state} must emit only silent ice_state"
            );
        }
        assert_eq!(map_ice_state(RTCIceConnectionState::Unspecified), None);

        // Failure after a prior Connected state logs concisely without a passive-TCP hint.
        let post_connect_fail = ice_state_events(&mut tracker, IceState::Failed);
        assert_eq!(
            post_connect_fail,
            vec![
                json!({"kind": "ice_state", "state": "failed"}),
                json!({"kind": "log", "message": "[RTC] ICE failed"}),
            ]
        );

        // Failure before ever connecting logs the passive-TCP / --ui workaround hint.
        let mut failing = IceTracker::default();
        failing.record_remote_sdp(concat!(
            "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
            "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
        ));
        assert_eq!(
            ice_state_events(&mut failing, IceState::Checking),
            vec![json!({"kind": "ice_state", "state": "checking"})]
        );
        let failed = ice_state_events(&mut failing, IceState::Failed);
        assert_eq!(failed.len(), 2);
        assert_eq!(failed[0], json!({"kind": "ice_state", "state": "failed"}));
        assert_eq!(failed[1]["kind"], "log");
        let msg = failed[1]["message"].as_str().unwrap();
        assert!(msg.starts_with("[RTC] ICE failed"));
        assert!(msg.contains("neither path connected"));
        assert!(msg.contains("--ui"));
        assert!(msg.contains("Chromium"));
    }

    #[tokio::test]
    async fn offer_first_framing_suppresses_callbacks_until_offer_is_emitted() -> Result<()> {
        use webrtc::peer_connection::{PeerConnectionEventHandler, RTCPeerConnectionState};
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = Arc::clone(&emitted);
        let (events, _tracks) = Events::new(move |v| sink.lock().unwrap().push(v));
        let pc = peer::build(
            SettingEngine::default(),
            events.clone(),
            &["127.0.0.1:0"],
            &[],
        )
        .await?;
        let _video = SampleTrack::add(
            &pc,
            peer::h264(),
            "screen",
            RTCRtpTransceiverDirection::Sendonly,
        )
        .await?;

        events
            .on_connection_state_change(RTCPeerConnectionState::Connecting)
            .await;
        events
            .on_ice_connection_state_change(RTCIceConnectionState::Checking)
            .await;
        pc.set_local_description(pc.create_offer(None).await?)
            .await?;
        time::timeout(Duration::from_secs(5), events.gathered()).await?;
        assert!(pc.local_description().await.is_some());
        assert!(emitted.lock().unwrap().is_empty());

        events.mark_offer_sent();
        events
            .on_ice_connection_state_change(RTCIceConnectionState::Checking)
            .await;
        pc.close().await?;

        let lines = emitted.lock().unwrap();
        assert_eq!(lines[0], json!({"kind": "ice_state", "state": "checking"}));
        assert!(!lines.iter().any(|v| v["message"] == "[RTC] connecting"));
        Ok(())
    }
}
