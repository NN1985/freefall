//! ICE-TCP active peer for a local HTTP CONNECT proxy. webrtc-rs uses UDP on
//! loopback. The TCP side carries the same ICE, DTLS and SRTP packets with
//! RFC 4571 length framing. The proxy never terminates WebRTC encryption.
use std::fmt::Write;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use rtc::ice::network_type::NetworkType;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::timeout;
use tokio_util::task::AbortOnDropHandle;
use webrtc::peer_connection::{SettingEngine, SettingEngineBuilder};

const LOCAL: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The only socket the peer binds, so every candidate is on loopback. Without TCP
/// listeners it never dials the service directly.
pub(super) const UDP_ADDRS: [&str; 1] = ["127.0.0.1:0"];

pub(super) fn settings() -> SettingEngine {
    SettingEngineBuilder::new()
        .with_network_types(vec![NetworkType::Udp4])
        .with_include_loopback_candidate(true)
        .build()
}

pub(super) fn configure(config: Option<Value>) -> Result<Option<SocketAddrV4>> {
    let Some(config) = config else {
        return Ok(None);
    };
    let proxy: SocketAddrV4 =
        serde_json::from_value(config).context("Expected local proxy as 127.0.0.1:port")?;
    ensure!(
        proxy.ip().is_loopback() && proxy.port() != 0,
        "The RTC proxy must be local"
    );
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

/// Returns `Ok` when the peer or proxy closes the tunnel between frames.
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
            let mut length = [0; 2];
            if rx.read(&mut length[..1]).await? == 0 {
                return Ok(());
            }
            rx.read_exact(&mut length[1..]).await?;
            let size = u16::from_be_bytes(length) as usize;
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
        match relay(socket, stream).await {
            Ok(()) => {
                super::log("[RTC] ICE-TCP tunnel closed by the proxy or Skydive");
                super::send(json!({"kind":"dc_closed"}));
            }
            Err(e) => super::send(
                json!({"kind":"fatal","message":format!("RTC proxy tunnel failed: {e:#}")}),
            ),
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

    #[test]
    fn configure_accepts_only_a_loopback_proxy() -> Result<()> {
        assert_eq!(configure(None)?, None);
        assert_eq!(
            configure(Some(json!("127.0.0.1:8080")))?,
            Some("127.0.0.1:8080".parse()?)
        );
        for invalid in [json!("10.0.0.1:8080"), json!("127.0.0.1:0"), json!(8080)] {
            assert!(configure(Some(invalid)).is_err());
        }
        Ok(())
    }

    #[test]
    fn bundled_answer_maps_every_section_to_one_target() -> Result<()> {
        let candidates = "a=candidate:1 1 udp 2 93.184.216.34 3478 typ host\r\n\
            a=candidate:2 1 tcp 1 93.184.216.34 443 typ srflx raddr 10.0.0.1 rport 443 tcptype passive\r\n\
            a=candidate:3 1 tcp 1 93.184.216.35 443 typ host tcptype passive\r\n";
        let answer = format!(
            "v=0\r\na=group:BUNDLE 0 1 2\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\n{candidates}\
             m=video 9 UDP/TLS/RTP/SAVPF 102\r\n{candidates}\
             m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n{candidates}"
        );
        let (sdp, target) = local_answer(&answer, 47000)?;
        assert_eq!(target, "93.184.216.34:443".parse::<SocketAddrV4>()?);
        for section in sdp.split("m=").skip(1) {
            assert_eq!(section.matches("a=candidate:").count(), 1, "{section}");
            assert!(section.contains("127.0.0.1 47000 typ host\r\n"));
        }
        assert!(!sdp.contains("93.184.216.3"));
        Ok(())
    }

    #[tokio::test]
    async fn refused_or_malformed_connect_is_an_error() -> Result<()> {
        for reply in [
            &b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n"[..],
            b"SSH-2.0-OpenSSH\r\n\r\n",
        ] {
            let listener = TcpListener::bind((LOCAL, 0)).await?;
            let proxy = SocketAddrV4::new(LOCAL, listener.local_addr()?.port());
            let server = async {
                let (mut client, _) = listener.accept().await?;
                let mut request = [0; 4];
                client.read_exact(&mut request).await?;
                client.write_all(reply).await?;
                Ok::<_, anyhow::Error>(client)
            };
            let (result, _client) =
                tokio::join!(connect(proxy, "93.184.216.34:443".parse()?), server);
            let error = result.expect_err("non-2xx CONNECT must fail").to_string();
            assert!(error.contains("HTTP 407") || error.contains("Invalid HTTP proxy response"));
        }
        Ok(())
    }

    #[tokio::test]
    async fn tunnel_close_between_frames_is_clean_but_mid_frame_is_not() -> Result<()> {
        for (bytes, clean) in [
            (&b"\x00\x01x"[..], true),
            (b"\x00\x05ab", false),
            (b"\x00", false),
        ] {
            let listener = TcpListener::bind((LOCAL, 0)).await?;
            let stream = TcpStream::connect(listener.local_addr()?).await?;
            let (mut remote, _) = listener.accept().await?;
            let browser = UdpSocket::bind((LOCAL, 0)).await?;
            let socket = UdpSocket::bind((LOCAL, 0)).await?;
            socket.connect(browser.local_addr()?).await?;
            remote.write_all(bytes).await?;
            drop(remote);
            let result = timeout(Duration::from_secs(2), relay(socket, stream)).await?;
            assert_eq!(result.is_ok(), clean, "{bytes:?}");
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

    /// The whole proxy path on the real peer: the rewritten offer, CONNECT, RFC 4571 framing
    /// and the loopback relay. The fake proxy forwards the service's public 443 target to a
    /// TCP-only peer on loopback.
    #[tokio::test]
    async fn proxied_peer_reaches_a_tcp_only_service() -> Result<()> {
        use crate::peer::{self, Events};
        use rtc::ice::network_type::NetworkType;
        use std::sync::{Arc, Mutex};
        use webrtc::data_channel::DataChannelEvent;
        use webrtc::peer_connection::{
            PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler,
            RTCIceGatheringState, RTCSessionDescription,
        };

        struct Gathered(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);
        #[async_trait::async_trait]
        impl PeerConnectionEventHandler for Gathered {
            async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
                if state == RTCIceGatheringState::Complete
                    && let Some(done) = self.0.lock().unwrap().take()
                {
                    let _ = done.send(());
                }
            }
        }

        const FIRST: &str = r#"{"type":"session.created"}"#;
        timeout(Duration::from_secs(15), async {
            let (events, _tracks) = Events::new(|_| {});
            events.set_http_proxy();
            let local = peer::build(settings(), events.clone(), &UDP_ADDRS, &[]).await?;
            let dc = local
                .create_data_channel("", Some(peer::command_channel()))
                .await?;
            local
                .set_local_description(local.create_offer(None).await?)
                .await?;
            timeout(Duration::from_secs(5), events.gathered()).await?;
            let offer = local.local_description().await.context("offer")?;
            let (wire, port) = active_offer(&offer.sdp)?;
            assert!(!wire.contains("udp") && !wire.contains("UDP 1"), "{wire}");

            let (gathered, done) = tokio::sync::oneshot::channel();
            let service = PeerConnectionBuilder::new()
                .with_setting_engine(
                    SettingEngineBuilder::new()
                        .with_include_loopback_candidate(true)
                        .with_network_types(vec![NetworkType::Tcp4])
                        .build(),
                )
                .with_handler(Arc::new(Gathered(Mutex::new(Some(gathered)))))
                .with_udp_addrs(Vec::<String>::new())
                .with_tcp_addrs(vec!["127.0.0.1:0".to_owned()])
                .build()
                .await?;
            let channel = service
                .create_data_channel("", Some(peer::command_channel()))
                .await?;
            service
                .set_remote_description(RTCSessionDescription::offer(wire)?)
                .await?;
            service
                .set_local_description(service.create_answer(None).await?)
                .await?;
            timeout(Duration::from_secs(5), done).await??;
            let answer = service.local_description().await.context("answer")?.sdp;
            let passive = answer
                .lines()
                .find(|line| line.starts_with("a=candidate:") && line.contains("tcptype passive"))
                .context("service has no passive candidate")?;
            let backend = passive
                .split_ascii_whitespace()
                .nth(5)
                .context("port")?
                .to_owned();
            let public = answer.replace(&format!("127.0.0.1 {backend} "), "93.184.216.34 443 ");

            let listener = TcpListener::bind((LOCAL, 0)).await?;
            let proxy = SocketAddrV4::new(LOCAL, listener.local_addr()?.port());
            let forwarder = tokio::spawn(async move {
                let (mut client, _) = listener.accept().await?;
                let mut header = Vec::new();
                while !header.ends_with(b"\r\n\r\n") {
                    header.push(client.read_u8().await?);
                }
                assert!(header.starts_with(b"CONNECT 93.184.216.34:443 HTTP/1.1\r\n"));
                let mut upstream = TcpStream::connect(format!("127.0.0.1:{backend}")).await?;
                client.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?;
                tokio::io::copy_bidirectional(&mut client, &mut upstream).await?;
                anyhow::Ok(())
            });

            let (local_sdp, _relay) = start(proxy, port, &public).await?;
            local
                .set_remote_description(RTCSessionDescription::answer(local_sdp)?)
                .await?;
            while !matches!(
                channel.poll().await.context("closed")?,
                DataChannelEvent::OnOpen
            ) {}
            channel.send_text(FIRST).await?;
            loop {
                if let DataChannelEvent::OnMessage(message) = dc.poll().await.context("closed")? {
                    assert_eq!(message.data.as_ref(), FIRST.as_bytes());
                    break;
                }
            }
            assert!(events.connected());
            local.close().await?;
            service.close().await?;
            forwarder.abort();
            anyhow::Ok(())
        })
        .await?
    }
}
