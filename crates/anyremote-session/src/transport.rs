//! Authenticated QUIC with distinct control, input, and bounded media streams.
//!
//! Cancelling a control/input read or write retires that channel: a partially
//! consumed JSON frame cannot be resumed with a fresh call. Each media frame
//! uses a disposable stream; cancellation resets/stops only that stream.

mod congestion;
mod media_io;
pub(crate) mod tls;
pub use media_io::{
    AudioSender, MediaPacket, MediaReceiver, MediaSender, VideoStreamAckReader,
    VideoStreamAckWriter, VideoStreamFrameReader, VideoStreamReceiver, VideoStreamSender,
    VideoStreamWriter,
};
pub use tls::{Identity, fingerprint, generate_identity_pair};

use crate::pairing::{PAIRING_ALPN, ServerTrust, serve_pairing_connection};
use anyhow::{Context, Result, ensure};
use quinn::{Connection, Endpoint, EndpointConfig, RecvStream, SendStream, TransportConfig};
use serde::{Serialize, de::DeserializeOwned};
use socket2::{Domain, Protocol, Socket, Type};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    sync::Semaphore,
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ABANDONED: u32 = 1;
const UNAUTHORIZED: u32 = 2;
const VIDEO_STREAMS: usize = 16;
const MEDIA_STREAMS: usize = VIDEO_STREAMS + AudioSender::CAPACITY;
// Raise Windows Winsock AFD buffers well above the 64 KiB default so bursty
// 60 fps video frames + 100 Hz Opus audio datagrams do not drop at the local
// UDP socket and trigger spurious CUBIC congestion events.
const UDP_RECV_BUFFER_BYTES: usize = 4 * 1024 * 1024;
const UDP_SEND_BUFFER_BYTES: usize = 2 * 1024 * 1024;

const _: () = assert!(VIDEO_STREAMS > crate::media::MAX_ACTIVE_VIDEO_IN_FLIGHT as usize);
pub const MAX_MESSAGE_BYTES: usize = 512 * 1024;

/// Format compact, lock-free QUIC transport statistics for freeze/stall forensics.
pub fn format_connection_stats(conn: &Connection) -> String {
    let s = conn.stats();
    format!(
        "rtt={}ms cwnd={} mtu={} sent={} lost={} cong={} bh={} udp={}/{} blk=d:{}/s:{}/u:{} rst={}/{}",
        s.path.rtt.as_millis(),
        s.path.cwnd,
        s.path.current_mtu,
        s.path.sent_packets,
        s.path.lost_packets,
        s.path.congestion_events,
        s.path.black_holes_detected,
        s.udp_tx.datagrams,
        s.udp_rx.datagrams,
        s.frame_tx.data_blocked,
        s.frame_tx.stream_data_blocked,
        s.frame_tx.streams_blocked_uni,
        s.frame_tx.reset_stream,
        s.frame_rx.reset_stream,
    )
}

pub(crate) fn transport_config() -> Arc<TransportConfig> {
    let mut cc = congestion::RealtimeMediaControllerConfig::default();
    // 192 KiB initial window delivers a high-DPI IDR cleanly while our
    // BDP-proportional delay-gradient controller keeps cwnd tight to true
    // wireless BDP (<= 384 KiB on LAN/Wi-Fi, draining to 32 KiB on 5 ms
    // airtime-capped links instead of building 96 ms standing queues).
    cc.initial_window(192 * 1024);
    let mut ack_freq = quinn::AckFrequencyConfig::default();
    // Cap peer delayed-ACK holdoff to 5 ms (down from RFC 9000's 25 ms default)
    // so video stream credit acks and interactive input acks return promptly.
    ack_freq
        .ack_eliciting_threshold(2u32.into())
        .max_ack_delay(Some(Duration::from_millis(5)));
    let mut mtu_discovery = quinn::MtuDiscoveryConfig::default();
    // Cap PMTUD at 1232 bytes (fits inside WireGuard/Tailscale 1280 MTU minus
    // IPv6+UDP headers) with a 2-minute black-hole cooldown so 5G/cellular
    // paths never oscillate 1230 <-> 1200 or probe 1452 into black holes.
    mtu_discovery
        .upper_bound(1232)
        .interval(Duration::from_secs(600))
        .black_hole_cooldown(Duration::from_secs(120));
    let mut config = TransportConfig::default();
    config
        .ack_frequency_config(Some(ack_freq))
        .mtu_discovery_config(Some(mtu_discovery))
        // Control and input remain open, plus persistent ARV2 per-attachment
        // video streams, WebAuthn dynamic channels, and clipboard exchanges.
        .max_concurrent_bidi_streams(64u32.into())
        .max_concurrent_uni_streams((MEDIA_STREAMS as u32).into())
        // Keep flow-control windows generously above 5 pipelined 2880x1824
        // frames (2 MiB stream / 4 MiB connection) so STREAM_DATA_BLOCKED
        // never stalls persistent ARV2 writes; actual wire in-flight bytes are
        // bounded tightly by RealtimeMediaController's BDP-scaled cwnd.
        .send_window(2 * 1024 * 1024)
        .stream_receive_window((2u32 * 1024 * 1024).into())
        .receive_window((4u32 * 1024 * 1024).into())
        // Tolerate minor Wi-Fi / WireGuard packet reordering without triggering
        // spurious RFC 9002 packet-threshold loss events.
        .packet_threshold(6)
        .time_threshold(1.25)
        .initial_rtt(Duration::from_millis(30))
        .congestion_controller_factory(Arc::new(cc))
        // RFC 9221 unreliable datagrams carry 10 ms Opus audio packets without
        // per-packet uni-stream open/FIN/RESET_STREAM churn or stale retries.
        .datagram_receive_buffer_size(Some(256 * 1024))
        .datagram_send_buffer_size(64 * 1024)
        // Peer liveness only; these timers never batch input or media.
        .max_idle_timeout(Some(
            Duration::from_secs(30).try_into().expect("valid timeout"),
        ))
        .keep_alive_interval(Some(Duration::from_secs(5)));
    Arc::new(config)
}

fn bind_udp_socket(address: SocketAddr) -> Result<std::net::UdpSocket> {
    let socket = Socket::new(
        Domain::for_address(address),
        Type::DGRAM,
        Some(Protocol::UDP),
    )
    .context("create QUIC UDP socket")?;
    // Best-effort OS buffer sizing: honored directly by Windows Winsock AFD,
    // and gracefully clamped on systems with lower kernel socket ceilings.
    let _ = socket.set_recv_buffer_size(UDP_RECV_BUFFER_BYTES);
    let _ = socket.set_send_buffer_size(UDP_SEND_BUFFER_BYTES);
    socket
        .bind(&address.into())
        .with_context(|| format!("bind QUIC UDP socket on {address}"))?;
    Ok(socket.into())
}

/// Terminal error returned by [`Server::accept`] only when the underlying QUIC
/// endpoint has actually closed (as opposed to a per-client handshake timeout
/// or authentication error).
#[derive(Debug)]
pub struct EndpointClosed;

impl std::fmt::Display for EndpointClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("server endpoint closed")
    }
}

impl std::error::Error for EndpointClosed {}

pub struct Server {
    endpoint: Endpoint,
    trust: Arc<ServerTrust>,
}

impl Server {
    pub fn bind(address: SocketAddr, identity: &Identity) -> Result<Self> {
        Self::bind_with_trust(address, ServerTrust::legacy_identity(identity.clone()))
    }

    pub fn bind_with_trust(address: SocketAddr, trust: Arc<ServerTrust>) -> Result<Self> {
        let socket = bind_udp_socket(address)?;
        let runtime =
            quinn::default_runtime().context("missing async runtime for QUIC server endpoint")?;
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(tls::server_config_with_trust(trust.clone())?),
            socket,
            runtime,
        )?;
        Ok(Self { endpoint, trust })
    }

    pub fn trust(&self) -> &Arc<ServerTrust> {
        &self.trust
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.endpoint.local_addr()?)
    }

    pub fn close(&self) {
        self.endpoint.close(0u32.into(), b"server stopped");
    }

    pub async fn accept(&self) -> Result<Link> {
        loop {
            let incoming = self
                .endpoint
                .accept()
                .await
                .ok_or_else(|| anyhow::Error::new(EndpointClosed))?;
            let link = tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
                let connection = incoming.await.context("authenticate QUIC client")?;
                let alpn = tls::negotiated_alpn(&connection);
                if alpn.as_deref() == Some(PAIRING_ALPN) && self.trust.allows_pairing_protocol() {
                    tokio::spawn(serve_pairing_connection(connection, self.trust.clone()));
                    return Ok::<Option<Link>, anyhow::Error>(None);
                }
                let mut guard = ConnectionGuard(Some(connection.clone()));
                ensure!(
                    alpn.as_deref() == Some(tls::session_alpn().as_slice()),
                    "unsupported session ALPN protocol"
                );
                let paired_client = match self.trust.confirm_session_client(&connection) {
                    Ok(paired) => paired,
                    Err(error) => {
                        connection.close(UNAUTHORIZED.into(), b"unauthorized client");
                        guard.0 = None;
                        return Err(error);
                    }
                };
                let peer_id = tls::peer_identity(&connection)?;
                let mut channels = [None, None];
                for _ in 0..2 {
                    let (send, mut recv) = connection.accept_bi().await?;
                    let mut tag = [0; 4];
                    recv.read_exact(&mut tag).await?;
                    ensure!(
                        tag[..3] == [b'A', b'R', 1] && tag[3] < 2,
                        "unsupported channel/version"
                    );
                    let slot = &mut channels[usize::from(tag[3])];
                    ensure!(slot.is_none(), "duplicate session channel");
                    *slot = Some(Channel { send, recv });
                }
                guard.0 = None;
                Ok(Some(Link {
                    connection,
                    control: channels[0].take().expect("validated control"),
                    input: channels[1].take().expect("validated input"),
                    peer_id,
                    paired_client,
                    media_credit: Arc::new(Semaphore::new(VIDEO_STREAMS)),
                    video_priorities: Arc::new(media_io::VideoPriorities::new()),
                    audio_credit: Arc::new(Semaphore::new(AudioSender::CAPACITY)),
                    _endpoint: self.endpoint.clone(),
                }))
            })
            .await
            .context("session handshake deadline expired")??;
            if let Some(link) = link {
                return Ok(link);
            }
        }
    }
}

pub struct Channel {
    pub send: SendStream,
    pub recv: RecvStream,
}

pub struct Link {
    pub connection: Connection,
    pub control: Channel,
    pub input: Channel,
    pub peer_id: String,
    pub paired_client: bool,
    media_credit: Arc<Semaphore>,
    video_priorities: Arc<media_io::VideoPriorities>,
    audio_credit: Arc<Semaphore>,
    _endpoint: Endpoint,
}

impl Link {
    pub fn media_sender(&self) -> MediaSender {
        MediaSender {
            connection: self.connection.clone(),
            credit: self.media_credit.clone(),
            priorities: self.video_priorities.clone(),
        }
    }

    pub fn media_receiver(&self) -> MediaReceiver {
        MediaReceiver::new(self.connection.clone())
    }

    pub fn audio_sender(&self) -> AudioSender {
        AudioSender::new(self.connection.clone(), self.audio_credit.clone())
    }
}

pub(crate) fn is_alpn_protocol_mismatch(error: &quinn::ConnectionError) -> bool {
    let text = error.to_string().to_ascii_lowercase();
    text.contains("no application protocol")
        || text.contains("unsupported application protocol")
        || text.contains("peer doesn't support any known protocol")
        || text.contains("error 120")
}

pub async fn connect(address: SocketAddr, identity: &Identity) -> Result<Link> {
    let bind: SocketAddr = if address.is_ipv6() {
        "[::]:0"
    } else {
        "0.0.0.0:0"
    }
    .parse()?;
    let socket = bind_udp_socket(bind)?;
    let runtime =
        quinn::default_runtime().context("missing async runtime for QUIC client endpoint")?;
    let mut endpoint = Endpoint::new(EndpointConfig::default(), None, socket, runtime)?;
    endpoint.set_default_client_config(tls::client_config(identity)?);
    tokio::time::timeout(HANDSHAKE_TIMEOUT, async {
        let connection = endpoint.connect(address, tls::NAME)?.await.map_err(|err| {
            if is_alpn_protocol_mismatch(&err) {
                anyhow::anyhow!(
                    "protocol version mismatch (client protocol v{}): {err}",
                    crate::PROTOCOL_VERSION
                )
            } else {
                anyhow::Error::new(err).context("authenticate QUIC server")
            }
        })?;
        let mut guard = ConnectionGuard(Some(connection.clone()));
        let peer_id = tls::peer_identity(&connection)?;
        let (mut send, recv) = connection.open_bi().await?;
        send.write_all(&[b'A', b'R', 1, 0]).await?;
        let control = Channel { send, recv };
        let (mut send, recv) = connection.open_bi().await?;
        send.write_all(&[b'A', b'R', 1, 1]).await?;
        guard.0 = None;
        Ok(Link {
            connection,
            control,
            input: Channel { send, recv },
            peer_id,
            paired_client: false,
            media_credit: Arc::new(Semaphore::new(VIDEO_STREAMS)),
            video_priorities: Arc::new(media_io::VideoPriorities::new()),
            audio_credit: Arc::new(Semaphore::new(AudioSender::CAPACITY)),
            _endpoint: endpoint,
        })
    })
    .await
    .context("connect deadline expired")?
}

struct ConnectionGuard(Option<Connection>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Some(connection) = &self.0 {
            connection.close(ABANDONED.into(), b"incomplete handshake");
        }
    }
}

pub async fn write_message<W: AsyncWrite + Unpin, T: Serialize>(
    writer: &mut W,
    message: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(message)?;
    ensure!(
        bytes.len() <= MAX_MESSAGE_BYTES,
        "session message exceeds limit"
    );
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(&bytes).await?;
    Ok(())
}

pub async fn read_message<R: AsyncRead + Unpin, T: DeserializeOwned>(reader: &mut R) -> Result<T> {
    read_message_with_timeout(reader, Duration::from_secs(10)).await
}

/// Idle is allowed; after the first framing byte arrives the rest must complete
/// within the deadline. On failure retire the channel, since framing is partial.
pub async fn read_message_with_timeout<R: AsyncRead + Unpin, T: DeserializeOwned>(
    reader: &mut R,
    message_timeout: Duration,
) -> Result<T> {
    ensure!(
        !message_timeout.is_zero(),
        "message timeout must be positive"
    );
    let first = reader.read_u8().await?;
    tokio::time::timeout(message_timeout, async {
        let mut prefix = [first, 0, 0, 0];
        reader.read_exact(&mut prefix[1..]).await?;
        let count = u32::from_be_bytes(prefix) as usize;
        ensure!(
            count > 0 && count <= MAX_MESSAGE_BYTES,
            "invalid session message length"
        );
        let mut bytes = vec![0; count];
        reader.read_exact(&mut bytes).await?;
        serde_json::from_slice(&bytes).context("decode session message")
    })
    .await
    .context("session message receive deadline expired")?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bind_udp_socket_raises_os_buffers() {
        let sock = bind_udp_socket("127.0.0.1:0".parse().unwrap()).unwrap();
        let sock_ref = socket2::SockRef::from(&sock);
        let recv = sock_ref.recv_buffer_size().unwrap();
        let send = sock_ref.send_buffer_size().unwrap();
        #[cfg(windows)]
        {
            assert!(
                recv >= UDP_RECV_BUFFER_BYTES,
                "expected recv buffer >= {UDP_RECV_BUFFER_BYTES}, got {recv}"
            );
            assert!(
                send >= UDP_SEND_BUFFER_BYTES,
                "expected send buffer >= {UDP_SEND_BUFFER_BYTES}, got {send}"
            );
        }
        #[cfg(not(windows))]
        {
            assert!(recv > 0 && send > 0);
        }
    }
}
