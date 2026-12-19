//! ICE-TCP active peer for a local HTTP CONNECT proxy. webrtc-rs uses UDP on
//! loopback. The TCP side carries the same ICE, DTLS and SRTP packets with
//! RFC 4571 length framing. The proxy never terminates WebRTC encryption.
use std::fmt::Write;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use webrtc::api::setting_engine::SettingEngine;
use webrtc::ice::network_type::NetworkType;

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

pub(super) fn configure(settings: &mut SettingEngine) -> Result<Option<SocketAddrV4>> {
    let Some(value) = std::env::var_os("FREEFALL_RTC_HTTP_PROXY") else {
        return Ok(None);
    };
    let proxy: SocketAddrV4 = value
        .to_string_lossy()
        .parse()
        .context("Expected local proxy as 127.0.0.1:port")?;
    ensure!(
        proxy.ip().is_loopback() && proxy.port() != 0,
        "The RTC proxy must be local"
    );
    settings.set_network_types(vec![NetworkType::Udp4]);
    settings.set_include_loopback_candidate(true);
    settings.set_ip_filter(Box::new(|ip| ip == LOCAL));
    Ok(Some(proxy))
}

// This client uses one BUNDLE transport. Publish the TCP active candidate
// with the discard port, retaining the local UDP port only inside the peer.
pub(super) fn active_offer(offer: &str) -> Result<(String, u16)> {
    let mut wire = String::new();
    let mut port = None;
    for line in offer.lines() {
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            let parts: Vec<_> = candidate.split_ascii_whitespace().collect();
            if parts.len() < 8
                || parts[1] != "1"
                || !parts[2].eq_ignore_ascii_case("udp")
                || parts[4] != "127.0.0.1"
            {
                continue;
            }
            let local = parts[5].parse::<u16>()?;
            ensure!(
                local != 0 && port.is_none_or(|p| p == local),
                "Expected a single BUNDLE transport"
            );
            port = Some(local);
            wire.push_str("a=candidate:1 1 tcp 1518280447 127.0.0.1 9 typ host tcptype active\r\n");
        } else {
            wire.push_str(line);
            wire.push_str("\r\n");
        }
    }
    Ok((wire, port.context("No local ICE socket for proxy")?))
}

// Only the public, passive TCP/443 candidate in the service answer can be
// used as a CONNECT target. Never fall back to a direct outbound route.
fn local_answer(answer: &str, relay_port: u16) -> Result<(String, SocketAddrV4)> {
    let mut sdp = String::new();
    let mut target = None;
    let mut inserted = false;
    for line in answer.lines() {
        if let Some(candidate) = line.strip_prefix("a=candidate:") {
            let parts: Vec<_> = candidate.split_ascii_whitespace().collect();
            if inserted
                || parts.len() < 10
                || parts[1] != "1"
                || !parts[2].eq_ignore_ascii_case("tcp")
                || parts[5] != "443"
                || !parts[8..]
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .any(|p| p[0] == "tcptype" && p[1] == "passive")
            {
                continue;
            }
            let Ok(ip) = parts[4].parse::<Ipv4Addr>() else {
                continue;
            };
            if ip.is_private()
                || ip.is_loopback()
                || ip.is_multicast()
                || ip.is_link_local()
                || ip.is_documentation()
                || ip.octets()[0] == 0
                || ip.octets()[0] >= 224
                || matches!(
                    ip.octets(),
                    [100, 64..=127, _, _] | [198, 18..=19, _, _] | [192, 0, 0, _]
                )
            {
                continue;
            }
            let addr = SocketAddrV4::new(ip, 443);
            if target.is_some_and(|existing| existing != addr) {
                continue;
            }
            target = Some(addr);
            inserted = true;
            write!(
                sdp,
                "a=candidate:1 1 udp 2130706431 127.0.0.1 {relay_port} typ host\r\n"
            )?;
        } else {
            if line.starts_with("m=") {
                inserted = false;
            }
            sdp.push_str(line);
            sdp.push_str("\r\n");
        }
    }
    Ok((
        sdp,
        target
            .context("Skydive did not offer a public ICE-TCP/443 candidate. No direct fallback.")?,
    ))
}

async fn connect(proxy: SocketAddrV4, target: SocketAddrV4) -> Result<TcpStream> {
    let mut socket = TcpStream::connect(proxy)
        .await
        .context("Connecting to local RTC proxy")?;
    socket.set_nodelay(true)?;
    socket
        .write_all(format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").as_bytes())
        .await?;
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        ensure!(header.len() < 16384, "Oversized proxy response");
        header.push(socket.read_u8().await?);
    }
    let line = header
        .split(|byte| *byte == b'\n')
        .next()
        .unwrap_or_default();
    let mut fields = std::str::from_utf8(line)?.split_ascii_whitespace();
    ensure!(
        matches!(fields.next(), Some("HTTP/1.0" | "HTTP/1.1")),
        "Invalid HTTP proxy response"
    );
    let code = fields
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .context("Invalid HTTP proxy response")?;
    ensure!(
        (200..300).contains(&code),
        "Local proxy refused RTC CONNECT (HTTP {code})"
    );
    Ok(socket)
}

async fn relay(local: UdpSocket, stream: TcpStream) -> Result<()> {
    let (mut rx, mut tx) = stream.into_split();
    let outgoing = async {
        let mut frame = vec![0; u16::MAX as usize + 2];
        loop {
            let size = local.recv(&mut frame[2..]).await?;
            frame[..2].copy_from_slice(&(size as u16).to_be_bytes());
            tx.write_all(&frame[..size + 2]).await?;
        }
    };
    let incoming = async {
        let mut frame = vec![0; u16::MAX as usize];
        loop {
            let size = rx.read_u16().await? as usize;
            if size == 0 {
                continue;
            }
            rx.read_exact(&mut frame[..size]).await?;
            local.send(&frame[..size]).await?;
        }
    };
    tokio::select! {
        result = outgoing => result,
        result = incoming => result,
    }
}

pub(super) async fn start(
    proxy: SocketAddrV4,
    port: u16,
    answer: &str,
) -> Result<(String, AbortOnDropHandle<()>)> {
    let socket = UdpSocket::bind((LOCAL, 0)).await?;
    socket.connect((LOCAL, port)).await?;
    let (sdp, target) = local_answer(answer, socket.local_addr()?.port())?;
    let stream = timeout(Duration::from_secs(7), connect(proxy, target))
        .await
        .context("RTC proxy CONNECT timed out")??;
    super::log("[RTC] ICE-TCP connected via HTTP CONNECT");
    let task = tokio::spawn(async move {
        if let Err(e) = relay(socket, stream).await {
            super::send(json!({"kind":"fatal","message":format!("RTC proxy tunnel closed: {e}")}));
        }
    });
    Ok((sdp, AbortOnDropHandle::new(task)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn offer_keeps_the_bundle_port_local() -> Result<()> {
        let offer = "v=0\r\na=group:BUNDLE 0 1\r\na=candidate:7 1 UDP 1 127.0.0.1 34567 typ host\r\na=end-of-candidates\r\n";
        let (wire, port) = active_offer(offer)?;
        assert_eq!(port, 34567);
        assert!(wire.contains("127.0.0.1 9 typ host tcptype active\r\n"));
        assert!(!wire.contains("34567"));
        assert!(wire.contains("a=group:BUNDLE 0 1\r\n"));
        assert!(active_offer(&offer.replace("127.0.0.1", "192.168.1.2")).is_err());
        assert!(active_offer(&format!("{offer}{}", offer.replace("34567", "34568"))).is_err());
        Ok(())
    }

    #[test]
    fn answer_only_exposes_the_loopback_relay_to_ice() -> Result<()> {
        let answer = "v=0\r\na=ice-lite\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=candidate:1 1 udp 2 93.184.216.34 3478 typ host\r\na=candidate:2 1 TCP 1 93.184.216.34 443 typ host tcptype passive\r\na=end-of-candidates\r\n";
        let (sdp, target) = local_answer(answer, 47000)?;
        assert_eq!(target, "93.184.216.34:443".parse::<SocketAddrV4>()?);
        assert!(!sdp.contains("93.184.216.34"));
        assert!(sdp.contains("a=ice-lite\r\n"));
        assert!(sdp.contains("127.0.0.1 47000 typ host\r\n"));
        assert_eq!(sdp.matches("a=candidate:").count(), 1);
        for invalid in [
            "127.0.0.1",
            "10.0.0.3",
            "169.254.169.254",
            "::1",
            "example.org",
        ] {
            assert!(local_answer(&answer.replace("93.184.216.34", invalid), 47000).is_err());
        }
        for invalid in [
            answer.replace("passive", "active"),
            answer.replace("TCP", "udp"),
            answer.replace("443", "8080"),
        ] {
            assert!(local_answer(&invalid, 47000).is_err());
        }
        Ok(())
    }

    #[tokio::test]
    async fn connect_and_frame_packets_through_a_loopback_proxy() -> Result<()> {
        timeout(Duration::from_secs(4), async {
            let listener = TcpListener::bind((LOCAL, 0)).await?;
            let proxy = SocketAddrV4::new(LOCAL, listener.local_addr()?.port());
            let target = "192.0.2.1:443".parse()?;
            let browser = UdpSocket::bind((LOCAL, 0)).await?;
            let socket = UdpSocket::bind((LOCAL, 0)).await?;
            socket.connect(browser.local_addr()?).await?;
            browser.connect(socket.local_addr()?).await?;
            let peer = async {
                let (mut client, _) = listener.accept().await?;
                let expected = b"CONNECT 192.0.2.1:443 HTTP/1.1\r\nHost: 192.0.2.1:443\r\n\r\n";
                let mut header = vec![0; expected.len()];
                client.read_exact(&mut header).await?;
                assert_eq!(header, expected);
                client
                    .write_all(b"HTTP/1.1 200 OK\r\n\r\n\x00\x00\x00\x03one\x00")
                    .await?;
                client.write_all(b"\x03two").await?;
                let mut packet = [0; 6];
                client.read_exact(&mut packet).await?;
                assert_eq!(&packet, b"\x00\x04pong");
                Ok::<_, anyhow::Error>(())
            };
            let worker = async {
                let stream = connect(proxy, target).await?;
                let guard = AbortOnDropHandle::new(tokio::spawn(relay(socket, stream)));
                let mut packet = [0; 16];
                for expected in [b"one", b"two"] {
                    let length = browser.recv(&mut packet).await?;
                    assert_eq!(&packet[..length], expected);
                }
                browser.send(b"pong").await?;
                Ok::<_, anyhow::Error>(guard)
            };
            let ((), _guard) = tokio::try_join!(peer, worker)?;
            Ok::<_, anyhow::Error>(())
        })
        .await?
    }
}
