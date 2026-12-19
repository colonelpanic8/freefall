//! Credential-free WebRTC worker. Stdin carries length-prefixed JSON, JPEG,
//! raw RGB24/I420 frames, or repeat-frame markers; stdout emits one JSON event
//! per line. The parent owns signaling and input.

mod audio;
mod http_proxy;

use std::io::{self, Read, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use bytes::Bytes;
use freefall::frame::{
    IncomingPacket, MAX_MEDIA_PACKET_SIZE, RawFrameRef, RawPixelFormat, classify_packet,
};
use freefall::ice::{IceState, IceTracker};
use jpeg_decoder::{Decoder, PixelFormat};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, Profile};
use openh264::formats::{RgbSliceU8, YUVBuffer, YUVSlices, YUVSource};
use serde_json::{Value, json};
use tokio::time;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::{API, APIBuilder, setting_engine::SettingEngine};
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

fn send(value: Value) {
    let _ = writeln!(io::stdout().lock(), "{value}");
}

fn log(message: impl AsRef<str>) {
    send(json!({"kind":"log", "message":message.as_ref()}));
}

fn emit_after_offer_with(offer_sent: &AtomicBool, event: Value, emit: impl FnOnce(Value)) {
    if offer_sent.load(Ordering::Acquire) {
        emit(event);
    }
}

fn emit_after_offer(offer_sent: &AtomicBool, event: Value) {
    emit_after_offer_with(offer_sent, event, send);
}

fn map_ice_state(state: RTCIceConnectionState) -> Option<IceState> {
    match state {
        RTCIceConnectionState::New => Some(IceState::New),
        RTCIceConnectionState::Checking => Some(IceState::Checking),
        RTCIceConnectionState::Connected => Some(IceState::Connected),
        RTCIceConnectionState::Completed => Some(IceState::Completed),
        RTCIceConnectionState::Disconnected => Some(IceState::Disconnected),
        RTCIceConnectionState::Failed => Some(IceState::Failed),
        RTCIceConnectionState::Closed => Some(IceState::Closed),
        RTCIceConnectionState::Unspecified => None,
    }
}

fn ice_state_events(tracker: &mut IceTracker, state: IceState) -> Vec<Value> {
    let mut events = vec![json!({"kind":"ice_state", "state":state.as_str()})];
    if let Some(diagnostic) = tracker.update_state(state) {
        events.push(json!({"kind":"log", "message":diagnostic}));
    }
    events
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

async fn add_track(
    pc: &RTCPeerConnection,
    codec: RTCRtpCodecCapability,
    id: &str,
    direction: RTCRtpTransceiverDirection,
) -> Result<Arc<TrackLocalStaticSample>> {
    let track = Arc::new(TrackLocalStaticSample::new(
        codec,
        id.to_owned(),
        if id == "system-audio" {
            "freefall-system"
        } else {
            "freefall"
        }
        .into(),
    ));
    let tx = pc
        .add_transceiver_from_track(
            track.clone(),
            Some(RTCRtpTransceiverInit {
                direction,
                send_encodings: vec![],
            }),
        )
        .await?;
    let sender = tx.sender().await;
    tokio::spawn(async move { while sender.read_rtcp().await.is_ok() {} });
    Ok(track)
}

async fn run(
    pc: &RTCPeerConnection,
    opus: RTCRtpCodecCapability,
    h264: RTCRtpCodecCapability,
    sound: &mut audio::Audio,
    proxy: Option<std::net::SocketAddrV4>,
) -> Result<()> {
    let audio = sound.add_tracks(pc, opus).await?;
    let video = add_track(pc, h264, "screen", RTCRtpTransceiverDirection::Sendonly).await?;
    let dc = pc
        .create_data_channel(
            "",
            Some(RTCDataChannelInit {
                negotiated: Some(0),
                ordered: Some(true),
                ..Default::default()
            }),
        )
        .await?;
    dc.on_open(Box::new(|| {
        Box::pin(async {
            send(json!({"kind":"dc_open"}));
        })
    }));
    dc.on_close(Box::new(|| {
        Box::pin(async {
            send(json!({"kind":"dc_closed"}));
        })
    }));
    dc.on_message(Box::new(|msg| {
        Box::pin(async move {
            match std::str::from_utf8(&msg.data) {
                Ok(raw) => send(json!({"kind":"dc_recv","raw":raw})),
                Err(_) => log("[RTC] Ignored non-UTF8 data channel message"),
            }
        })
    }));
    dc.on_error(Box::new(|err| {
        Box::pin(async move {
            log(format!("[RTC] Channel error: {err}"));
        })
    }));
    let offer_sent = Arc::new(AtomicBool::new(false));
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let offer_sent_for_pc = Arc::clone(&offer_sent);
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let offer_sent = Arc::clone(&offer_sent_for_pc);
        Box::pin(async move {
            emit_after_offer(
                &offer_sent,
                json!({"kind":"log", "message":format!("[RTC] {state}")}),
            );
            if state == RTCPeerConnectionState::Failed {
                emit_after_offer(&offer_sent, json!({"kind":"dc_closed"}));
            }
        })
    }));

    let mut gathering = pc.gathering_complete_promise().await;
    pc.set_local_description(pc.create_offer(None).await?)
        .await?;
    time::timeout(Duration::from_secs(5), gathering.recv()).await?;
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
    offer_sent.store(true, Ordering::Release);
    let mut reader = io::stdin().lock();
    let answer: Value =
        serde_json::from_slice(&read_message(&mut reader)?.context("missing answer")?)?;
    let sdp = answer["sdp"].as_str().context("expected SDP answer")?;
    ice.lock().unwrap().record_remote_sdp(sdp);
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
    let ice_for_cb = Arc::clone(&ice);
    let offer_sent_for_ice = Arc::clone(&offer_sent);
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let ice = Arc::clone(&ice_for_cb);
        let offer_sent = Arc::clone(&offer_sent_for_ice);
        Box::pin(async move {
            if let Some(ice_state) = map_ice_state(state) {
                let events = ice_state_events(&mut ice.lock().unwrap(), ice_state);
                for event in events {
                    emit_after_offer(&offer_sent, event);
                }
            }
        })
    }));
    pc.set_remote_description(answer).await?;

    let mut encoder = FrameEncoder::new()?;
    let mut previous = Instant::now();
    let mut last_report = previous;
    let mut frames = 0u64;
    sound.start(audio, dc.clone());
    while let Some(packet) = read_message(&mut reader)? {
        match classify_packet(&packet)? {
            IncomingPacket::Jpeg(_) | IncomingPacket::Raw(_) | IncomingPacket::Repeat => {
                encoder.ingest(packet)?;
                // RTP can start as soon as DTLS is ready, independently of the SCTP handshake.
                if pc.connection_state() != RTCPeerConnectionState::Connected {
                    continue;
                }
                if dc.ready_state() == RTCDataChannelState::Connecting
                    && last_report.elapsed() > Duration::from_secs(1)
                {
                    last_report = Instant::now();
                    log(format!(
                        "[RTC] Waiting for data channel, SCTP {}",
                        pc.sctp().state()
                    ));
                }
                let data = encoder.encode_current()?;
                let now = Instant::now();
                let duration =
                    (now - previous).clamp(Duration::from_millis(1), Duration::from_millis(250));
                previous = now;
                if !data.is_empty() {
                    video
                        .write_sample(&Sample {
                            data,
                            duration,
                            ..Default::default()
                        })
                        .await?;
                    frames += 1;
                    if frames == 1 || frames.is_multiple_of(50) {
                        log(format!("[RTC] Sent {frames} H.264 frames"));
                    }
                }
            }
            IncomingPacket::Json(json) => {
                let msg: Value = serde_json::from_slice(json)?;
                match msg["kind"].as_str() {
                    Some("dc_send") => {
                        dc.send_text(msg["event"].to_string()).await?;
                    }
                    Some("mic") => sound.set_mic(msg["enabled"].as_bool().context("mic.enabled")?),
                    _ => bail!("unknown parent message"),
                }
            }
        }
    }
    Ok(())
}

fn rtc_api(settings: SettingEngine) -> Result<(API, RTCRtpCodecCapability, RTCRtpCodecCapability)> {
    let mut media = MediaEngine::default();
    let opus = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        ..Default::default()
    };
    let h264 = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.into(),
        clock_rate: 90_000,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        ..Default::default()
    };
    for (kind, payload_type, capability) in [
        (RTPCodecType::Audio, 111, opus.clone()),
        (RTPCodecType::Video, 102, h264.clone()),
    ] {
        media.register_codec(
            RTCRtpCodecParameters {
                capability,
                payload_type,
                ..Default::default()
            },
            kind,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_setting_engine(settings)
        .with_interceptor_registry(registry)
        .build();
    Ok((api, opus, h264))
}

#[tokio::main(worker_threads = 3)]
async fn main() -> Result<()> {
    let config = read_message(&mut io::stdin().lock())?.context("missing config")?;
    let options: audio::Options = serde_json::from_slice(&config)?;
    let mut sound = audio::Audio::open(&options)?;
    let mut settings = SettingEngine::default();
    let proxy = http_proxy::configure(&mut settings)?;
    let (api, opus, h264) = rtc_api(settings)?;
    let pc = api.new_peer_connection(Default::default()).await?;
    sound.receive(&pc);
    let result = run(&pc, opus, h264, &mut sound, proxy).await;
    sound.finish().await?;
    pc.close().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall::frame::{REPEAT_FRAME_MAGIC, VideoFrame};
    use image::{ExtendedColorType, codecs::jpeg::JpegEncoder};

    #[tokio::test]
    async fn session_created_can_arrive_before_the_local_channel_opens() -> Result<()> {
        use webrtc::data::data_channel::{Config as ChannelConfig, DataChannel};
        use webrtc::sctp::association::{Association, Config};
        use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
        use webrtc::util::conn::conn_pipe::pipe;

        let config = |net_conn| Config {
            net_conn,
            max_receive_buffer_size: 0,
            max_message_size: 65536,
            mtu: 0,
            name: String::new(),
            local_port: 5000,
            remote_port: 5000,
        };
        time::timeout(Duration::from_secs(3), async {
            let (a, b) = pipe();
            let (local, remote) = tokio::try_join!(
                Association::client(config(Arc::new(a))),
                Association::server(config(Arc::new(b))),
            )?;
            let local = Arc::new(local);
            let stream = remote
                .open_stream(0, PayloadProtocolIdentifier::String)
                .await?;
            let first = Bytes::from_static(br#"{"type":"session.created"}"#);
            stream.write(&first).await?;
            // Leave the local channel unopened until the peer's first message has been acknowledged.
            while stream.buffered_amount() > 0 {
                time::sleep(Duration::from_millis(5)).await;
            }
            let cfg = ChannelConfig {
                negotiated: true,
                ..Default::default()
            };
            let dc = DataChannel::dial(&local, 0, cfg).await?;
            let mut buf = [0u8; 128];
            let (n, text) = dc.read_message(&mut buf).await?.context("early EOF")?;
            assert!(text);
            assert_eq!(&buf[..n], first.as_ref());
            assert!(
                local
                    .open_stream(0, PayloadProtocolIdentifier::Binary)
                    .await
                    .is_err()
            );
            remote.close().await?;
            local.close().await?;
            Ok(())
        })
        .await?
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
        assert!(msg.contains("UDP only"));
        assert!(msg.contains("--ui"));
        assert!(msg.contains("Chromium"));
    }

    #[tokio::test]
    async fn offer_first_framing_suppresses_callbacks_until_offer_is_emitted() -> Result<()> {
        let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let offer_sent = Arc::new(AtomicBool::new(false));
        let (api, _, h264) = rtc_api(SettingEngine::default())?;
        let pc = api.new_peer_connection(Default::default()).await?;
        let _video = add_track(&pc, h264, "screen", RTCRtpTransceiverDirection::Sendonly).await?;

        let emitted_cb = Arc::clone(&emitted);
        let offer_sent_cb = Arc::clone(&offer_sent);
        pc.on_peer_connection_state_change(Box::new(move |state| {
            let emitted = Arc::clone(&emitted_cb);
            let offer_sent = Arc::clone(&offer_sent_cb);
            Box::pin(async move {
                emit_after_offer_with(
                    &offer_sent,
                    json!({"kind": "log", "message": format!("[RTC] {state}")}),
                    |v| emitted.lock().unwrap().push(v),
                );
            })
        }));

        // Even if a pre-offer callback fires before offer is sent, nothing is emitted.
        emit_after_offer_with(
            &offer_sent,
            json!({"kind": "log", "message": "[RTC] early"}),
            |v| emitted.lock().unwrap().push(v),
        );
        assert!(emitted.lock().unwrap().is_empty());

        let mut gathering = pc.gathering_complete_promise().await;
        pc.set_local_description(pc.create_offer(None).await?)
            .await?;
        let _ = time::timeout(Duration::from_secs(5), gathering.recv()).await;
        let offer = pc
            .local_description()
            .await
            .context("missing local offer")?;

        emitted
            .lock()
            .unwrap()
            .push(json!({"kind": "offer", "sdp": offer.sdp}));
        offer_sent.store(true, Ordering::Release);

        // Post-offer ICE state events are allowed through after the offer line.
        let mut tracker = IceTracker::default();
        for event in ice_state_events(&mut tracker, IceState::Checking) {
            emit_after_offer_with(&offer_sent, event, |v| emitted.lock().unwrap().push(v));
        }

        pc.close().await?;

        let lines = emitted.lock().unwrap();
        assert_eq!(lines[0]["kind"], "offer");
        assert!(lines[1..].iter().any(|v| v["kind"] == "ice_state"));
        Ok(())
    }
}
