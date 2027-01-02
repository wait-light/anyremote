use super::{ABANDONED, Connection, RecvStream, SendStream};
use crate::{
    audio::{self, AudioPacket, PcmFrame},
    media::{self, VideoFrame},
};
use anyhow::{Context, Result, ensure};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
};

// Strictly decreasing per-tier QUIC stream priorities preserve FIFO completion
// order among concurrent video frames (avoiding Quinn's equal-priority round-
// robin splitting a frame across 8 streams) while keeping `send_fairness(true)`
// so higher-priority control/input (`0`) and audio/drag feedback (`-1`) always
// preempt in-flight video on the very next packet.
const ACTIVE_VIDEO_PRIORITY_TOP: i32 = -10;
const ACTIVE_VIDEO_PRIORITY_FLOOR: i32 = -1_000_000_000;
const BACKGROUND_VIDEO_PRIORITY_TOP: i32 = -1_000_000_010;
const BACKGROUND_VIDEO_PRIORITY_FLOOR: i32 = i32::MIN + 1;

pub(super) struct VideoPriorities {
    next: Mutex<(i32, i32)>,
}

impl VideoPriorities {
    pub(super) fn new() -> Self {
        Self {
            next: Mutex::new((ACTIVE_VIDEO_PRIORITY_TOP, BACKGROUND_VIDEO_PRIORITY_TOP)),
        }
    }

    fn allocate(&self, high_priority: bool, idle: bool) -> i32 {
        let mut guard = self.next.lock().unwrap_or_else(|e| e.into_inner());
        if idle {
            *guard = (ACTIVE_VIDEO_PRIORITY_TOP, BACKGROUND_VIDEO_PRIORITY_TOP);
        }
        let slot = if high_priority {
            &mut guard.0
        } else {
            &mut guard.1
        };
        let floor = if high_priority {
            ACTIVE_VIDEO_PRIORITY_FLOOR
        } else {
            BACKGROUND_VIDEO_PRIORITY_FLOOR
        };
        let top = if high_priority {
            ACTIVE_VIDEO_PRIORITY_TOP
        } else {
            BACKGROUND_VIDEO_PRIORITY_TOP
        };
        let assigned = *slot;
        *slot = if assigned <= floor { top } else { assigned - 1 };
        assigned
    }
}

/// One complete, validated frame from a server-initiated unidirectional stream.
#[derive(Debug)]
pub enum MediaPacket {
    Video(VideoFrame),
    Audio(AudioPacket),
    DragFeedback(crate::drag_feedback::Packet),
}

enum Payload<'a> {
    Video {
        frame: &'a VideoFrame,
        priority: i32,
    },
    DragFeedback(&'a crate::drag_feedback::Packet),
    Audio(&'a PcmFrame),
    AppAudio(&'a AudioPacket),
}

#[derive(Clone)]
pub struct MediaSender {
    pub(super) connection: Connection,
    pub(super) credit: Arc<Semaphore>,
    pub(super) priorities: Arc<VideoPriorities>,
}

impl MediaSender {
    /// Maximum concurrent video streams to pipeline while keeping one media
    /// credit permit immediately available for low-latency drag feedback.
    pub fn video_capacity(&self) -> usize {
        super::VIDEO_STREAMS.saturating_sub(1).max(1)
    }

    pub async fn send_feedback(
        &self,
        packet: &crate::drag_feedback::Packet,
        deadline: Instant,
    ) -> Result<()> {
        start(
            &self.connection,
            &self.credit,
            Payload::DragFeedback(packet),
            deadline,
        )
        .await?
        .acknowledged()
        .await
    }
    /// Queue a complete video frame onto its own unidirectional QUIC stream and
    /// return the future awaiting transport acknowledgement. Dropping the
    /// returned future resets the stream; its credit and deadline remain in force
    /// until acknowledgement or cancellation.
    pub async fn start(
        &mut self,
        frame: &VideoFrame,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        self.start_with_priority(frame, true, deadline).await
    }

    /// Queue a video frame with explicit focus priority (`true` for the active
    /// view or full desktop, `false` for parked background views that must yield
    /// QUIC pacing and bandwidth to control, input, audio, and active video).
    pub async fn start_with_priority(
        &mut self,
        frame: &VideoFrame,
        high_priority: bool,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        let idle = self.credit.available_permits() == super::VIDEO_STREAMS;
        let priority = self.priorities.allocate(high_priority, idle);
        let transfer = start(
            &self.connection,
            &self.credit,
            Payload::Video { frame, priority },
            deadline,
        )
        .await?;
        Ok(transfer.acknowledged())
    }

    /// Open and prioritize a unidirectional QUIC stream in caller order, then
    /// return a self-contained future that writes the full video frame, finishes
    /// the stream, and awaits transport acknowledgement.
    ///
    /// Opening and prioritizing inline preserves strict FIFO frame scheduling
    /// while moving `send_window` backpressure off the caller's select loop.
    pub async fn start_video_owned(
        &mut self,
        frame: VideoFrame,
        high_priority: bool,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        let (permit, mut guard) = tokio::time::timeout_at(deadline.into(), async {
            let permit = self.credit.clone().acquire_owned().await?;
            ensure!(
                Instant::now() < deadline,
                "media transmission deadline expired"
            );
            let idle = self.credit.available_permits() + 1 == super::VIDEO_STREAMS;
            let priority = self.priorities.allocate(high_priority, idle);
            let guard = SendGuard {
                stream: self.connection.open_uni().await?,
                complete: false,
            };
            guard.stream.set_priority(priority)?;
            Ok::<_, anyhow::Error>((permit, guard))
        })
        .await
        .context("media transmission deadline expired")??;

        Ok(async move {
            let _credit = permit;
            tokio::time::timeout_at(deadline.into(), async {
                media::write_frame_quinn(&mut guard.stream, frame, true).await?;
                guard.stream.finish()?;
                let stopped = guard.stream.stopped().await?;
                ensure!(stopped.is_none(), "receiver cancelled media frame");
                guard.complete = true;
                Ok(())
            })
            .await
            .context("media transmission deadline expired")?
        })
    }

    /// Wait for transport acknowledgement for a single video frame.
    pub async fn send(&mut self, frame: &VideoFrame, deadline: Instant) -> Result<()> {
        self.start(frame, deadline).await?.await
    }
}

struct SentOpus {
    header: audio::PcmHeader,
    payload: Vec<u8>,
}

#[derive(Default)]
struct AudioRedundancyHistory {
    streams: HashMap<(u64, u64), VecDeque<SentOpus>>,
}

impl AudioRedundancyHistory {
    fn encode_with_redundancy(&mut self, frame: &AudioPacket, max_size: usize) -> Result<Vec<u8>> {
        let AudioPacket::Opus { header, payload } = frame else {
            anyhow::bail!("audio datagram requires an Opus10 packet");
        };
        let key = (header.attachment, header.generation);
        // Bound tracked stream keys in case generations rotate rapidly.
        if self.streams.len() > 16 && !self.streams.contains_key(&key) {
            self.streams.clear();
        }
        let history = self.streams.entry(key).or_default();
        if header.discontinuity {
            history.clear();
        }
        // Pick up to 2 prior copies (`N-3` and `N-1`) from the same contiguous
        // device-position timeline so 1-to-3 packet Wi-Fi bursts recover
        // bit-exactly in a single QUIC datagram with zero retransmission RTT.
        let mut copies = Vec::with_capacity(2);
        for delta in [3u8, 1u8] {
            let target_seq = header.sequence.saturating_sub(u64::from(delta));
            if target_seq == 0 {
                continue;
            }
            if let Some(prev) = history.iter().find(|p| p.header.sequence == target_seq) {
                // Windows WASAPI Process Loopback reports `device_position == 0`
                // on every capture buffer; history is already cleared on
                // `header.discontinuity`, so contiguous zero-position sequences
                // share the same burst timeline.
                let contiguous = (prev.header.device_position == 0 && header.device_position == 0)
                    || prev
                        .header
                        .device_position
                        .saturating_add(u64::from(delta) * u64::from(audio::OPUS_FRAMES))
                        == header.device_position;
                if contiguous {
                    copies.push(audio::RedundantOpusCopy {
                        seq_delta: delta,
                        discontinuity: prev.header.discontinuity,
                        silent: prev.header.silent,
                        payload: &prev.payload,
                    });
                }
            }
        }
        // Gracefully shed redundancy if current path MTU shrinks below ~900 B.
        let encoded = loop {
            let candidate = audio::encode_opus_datagram_redundant(frame, &copies)?;
            if candidate.len() <= max_size || copies.is_empty() {
                break candidate;
            }
            copies.remove(0);
        };
        if history.len() >= 4 {
            history.pop_front();
        }
        history.push_back(SentOpus {
            header: header.clone(),
            payload: payload.clone(),
        });
        Ok(encoded)
    }
}

#[derive(Clone)]
pub struct AudioSender {
    pub(super) connection: Connection,
    pub(super) credit: Arc<Semaphore>,
    redundancy: Arc<Mutex<AudioRedundancyHistory>>,
}

impl AudioSender {
    pub(super) fn new(connection: Connection, credit: Arc<Semaphore>) -> Self {
        Self {
            connection,
            credit,
            redundancy: Arc::new(Mutex::new(AudioRedundancyHistory::default())),
        }
    }

    /// Send a negotiated 10 ms Opus packet as an unreliable QUIC datagram
    /// (with compact RFC 2198-style `N-1`/`N-3` redundancy when MTU allows)
    /// when negotiated by the peer. Returns `Ok(false)` when callers should
    /// fall back to a disposable uni-stream.
    pub fn try_send_datagram(&self, frame: &AudioPacket) -> Result<bool> {
        let AudioPacket::Opus { .. } = frame else {
            return Ok(false);
        };
        let Some(max_size) = self.connection.max_datagram_size() else {
            return Ok(false);
        };
        let encoded = self
            .redundancy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .encode_with_redundancy(frame, max_size)?;
        if encoded.len() > max_size {
            return Ok(false);
        }
        match self.connection.send_datagram(encoded.into()) {
            Ok(()) => Ok(true),
            Err(quinn::SendDatagramError::TooLarge)
            | Err(quinn::SendDatagramError::UnsupportedByPeer)
            | Err(quinn::SendDatagramError::Disabled) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// Submit an explicitly negotiated APP packet with the shared audio credit.
    pub async fn start_app(
        &mut self,
        frame: &AudioPacket,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        Ok(start(
            &self.connection,
            &self.credit,
            Payload::AppAudio(frame),
            deadline,
        )
        .await?
        .acknowledged())
    }
    /// Thirty-two typical 10 ms WASAPI packets give concurrent mapped-APP audio
    /// streams comfortable in-flight headroom without coupling capture cadence
    /// to transport ACKs. Each packet keeps its original expiry and video has
    /// separate credit.
    pub const CAPACITY: usize = 32;

    /// Start packets in capture order on the producer task. After the complete
    /// payload is queued, the returned future may await its ACK independently.
    /// Dropping it resets the stream. Its credit and capture-relative deadline
    /// remain in force until acknowledgement or cancellation.
    pub async fn start(
        &mut self,
        frame: &PcmFrame,
        deadline: Instant,
    ) -> Result<impl Future<Output = Result<()>> + Send + 'static + use<>> {
        let transfer = start(
            &self.connection,
            &self.credit,
            Payload::Audio(frame),
            deadline,
        )
        .await?;
        Ok(transfer.acknowledged())
    }
}

async fn start(
    connection: &Connection,
    credit: &Arc<Semaphore>,
    payload: Payload<'_>,
    deadline: Instant,
) -> Result<Transfer> {
    tokio::time::timeout_at(deadline.into(), async {
        let permit = credit.clone().acquire_owned().await?;
        ensure!(
            Instant::now() < deadline,
            "media transmission deadline expired"
        );
        let mut guard = SendGuard {
            stream: connection.open_uni().await?,
            complete: false,
        };
        match payload {
            Payload::DragFeedback(packet) => {
                guard.stream.set_priority(-1)?;
                crate::drag_feedback::write(&mut guard.stream, packet).await?;
            }
            Payload::Video { frame, priority } => {
                guard.stream.set_priority(priority)?;
                media::write_frame(&mut guard.stream, frame).await?;
            }
            Payload::Audio(frame) => {
                guard.stream.set_priority(-1)?;
                audio::write_frame(&mut guard.stream, frame).await?;
            }
            Payload::AppAudio(frame) => {
                guard.stream.set_priority(-1)?;
                audio::write_packet(&mut guard.stream, frame).await?;
            }
        }
        guard.stream.finish()?;
        Ok(Transfer {
            guard,
            _credit: permit,
            deadline,
        })
    })
    .await
    .context("media transmission deadline expired")?
}
struct Transfer {
    guard: SendGuard,
    _credit: OwnedSemaphorePermit,
    deadline: Instant,
}
impl Transfer {
    async fn acknowledged(mut self) -> Result<()> {
        let stopped = tokio::time::timeout_at(self.deadline.into(), self.guard.stream.stopped())
            .await
            .context("media transmission deadline expired")??;
        ensure!(stopped.is_none(), "receiver cancelled media frame");
        self.guard.complete = true;
        Ok(())
    }
}
struct SendGuard {
    stream: SendStream,
    complete: bool,
}
impl Drop for SendGuard {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.stream.reset(ABANDONED.into());
        }
    }
}

/// Persistent per-attachment bidirectional `ARV2` QUIC video stream opened by
/// the server. Frames stream strictly FIFO on the send half while the client
/// returns 8-byte big-endian `mapping_id` ACKs on the receive half.
pub struct VideoStreamSender {
    writer: VideoStreamWriter,
    acks: VideoStreamAckReader,
}

impl VideoStreamSender {
    pub async fn open(
        connection: &Connection,
        high_priority: bool,
        deadline: Instant,
    ) -> Result<Self> {
        tokio::time::timeout_at(deadline.into(), async {
            let (mut send, recv) = connection.open_bi().await?;
            let priority = persistent_video_priority(high_priority);
            send.set_priority(priority)?;
            send.write_all(&media::STREAM_MAGIC).await?;
            Ok(Self {
                writer: VideoStreamWriter {
                    send,
                    priority,
                    complete: false,
                },
                acks: VideoStreamAckReader {
                    recv,
                    complete: false,
                },
            })
        })
        .await
        .context("persistent video stream open deadline expired")?
    }

    pub fn split(self) -> (VideoStreamWriter, VideoStreamAckReader) {
        (self.writer, self.acks)
    }
}

fn persistent_video_priority(high_priority: bool) -> i32 {
    if high_priority {
        ACTIVE_VIDEO_PRIORITY_TOP
    } else {
        BACKGROUND_VIDEO_PRIORITY_TOP
    }
}

/// Send half of a persistent `ARV2` video stream. Dropping without calling
/// [`Self::finish`] resets the QUIC stream so stale in-flight frames are dropped.
pub struct VideoStreamWriter {
    send: SendStream,
    priority: i32,
    complete: bool,
}

impl VideoStreamWriter {
    pub fn set_priority(&mut self, high_priority: bool) {
        let next = persistent_video_priority(high_priority);
        if self.priority != next && self.send.set_priority(next).is_ok() {
            self.priority = next;
        }
    }

    pub async fn write_frame(&mut self, frame: VideoFrame, deadline: Instant) -> Result<()> {
        tokio::time::timeout_at(
            deadline.into(),
            media::write_frame_quinn(&mut self.send, frame, false),
        )
        .await
        .context("media transmission deadline expired")?
    }

    pub fn finish(mut self) {
        let _ = self.send.finish();
        self.complete = true;
    }
}

impl Drop for VideoStreamWriter {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.send.reset(ABANDONED.into());
        }
    }
}

/// Receive half of a persistent `ARV2` video stream reading 8-byte client ACKs.
pub struct VideoStreamAckReader {
    recv: RecvStream,
    complete: bool,
}

impl VideoStreamAckReader {
    pub async fn recv_ack(&mut self) -> Result<Option<u64>> {
        let mut first = [0u8; 1];
        match self.recv.read(&mut first).await? {
            None => {
                self.complete = true;
                Ok(None)
            }
            Some(0) => {
                self.complete = true;
                Ok(None)
            }
            Some(_) => {
                let mut buf = [first[0], 0, 0, 0, 0, 0, 0, 0];
                self.recv.read_exact(&mut buf[1..]).await?;
                Ok(Some(u64::from_be_bytes(buf)))
            }
        }
    }

    pub fn finish(mut self) {
        let _ = self.recv.stop(0u32.into());
        self.complete = true;
    }
}

impl Drop for VideoStreamAckReader {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.recv.stop(ABANDONED.into());
        }
    }
}

/// Client-side persistent `ARV2` video stream receiver.
///
/// Can be used directly via [`Self::recv_frame`] / [`Self::ack_frame`], or
/// split via [`Self::split`] so a dedicated receive task reads sequential
/// frames without ever cancelling an in-progress `recv_frame` read while a
/// companion ACK task writes 8-byte flow-control credits asynchronously.
pub struct VideoStreamReceiver {
    reader: VideoStreamFrameReader,
    acks: VideoStreamAckWriter,
}

impl VideoStreamReceiver {
    pub(crate) fn from_accepted(send: SendStream, recv: RecvStream) -> Result<Self> {
        // Reverse 8-byte frame ACKs stay high priority alongside control/input.
        send.set_priority(0)?;
        Ok(Self {
            reader: VideoStreamFrameReader {
                recv,
                complete: false,
            },
            acks: VideoStreamAckWriter {
                send,
                complete: false,
            },
        })
    }

    /// Splits into independent frame-reader and ACK-writer halves so callers
    /// can acknowledge decoded frames concurrently without racing or cancelling
    /// [`VideoStreamFrameReader::recv_frame`].
    pub fn split(self) -> (VideoStreamFrameReader, VideoStreamAckWriter) {
        (self.reader, self.acks)
    }

    /// Receive the next sequential video frame. Returns `Ok(None)` on clean
    /// stream FIN (e.g. when the server retires the attachment).
    pub async fn recv_frame(&mut self, frame_timeout: Duration) -> Result<Option<VideoFrame>> {
        let frame = self.reader.recv_frame(frame_timeout).await?;
        if frame.is_none() {
            let _ = self.acks.send.finish();
            self.acks.complete = true;
        }
        Ok(frame)
    }

    /// Acknowledge receipt of `mapping_id` back to the host for flow control.
    pub async fn ack_frame(&mut self, mapping_id: u64) -> Result<()> {
        self.acks.ack_frame(mapping_id).await
    }
}

/// Receive half of a client-side persistent `ARV2` video stream reading sequential frames.
pub struct VideoStreamFrameReader {
    recv: RecvStream,
    complete: bool,
}

impl VideoStreamFrameReader {
    /// Receive the next sequential video frame. Returns `Ok(None)` on clean
    /// stream FIN (e.g. when the server retires the attachment).
    ///
    /// Note: not cancel-safe across `.await` points; drive sequentially on its
    /// own task rather than cancelling mid-frame inside `tokio::select!`.
    pub async fn recv_frame(&mut self, frame_timeout: Duration) -> Result<Option<VideoFrame>> {
        ensure!(!frame_timeout.is_zero(), "frame timeout must be positive");
        let mut first = [0u8; 1];
        let Some(read) = self.recv.read(&mut first).await? else {
            self.complete = true;
            return Ok(None);
        };
        if read == 0 {
            self.complete = true;
            return Ok(None);
        }
        let frame = tokio::time::timeout(
            frame_timeout,
            media::read_payload_after_first_byte(&mut self.recv, first[0]),
        )
        .await
        .context("media receive deadline expired")??;
        Ok(Some(frame))
    }

    /// Marks the receive half cleanly completed.
    pub fn finish(mut self) {
        let _ = self.recv.stop(0u32.into());
        self.complete = true;
    }
}

impl Drop for VideoStreamFrameReader {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.recv.stop(ABANDONED.into());
        }
    }
}

/// Send half of a client-side persistent `ARV2` video stream writing 8-byte frame ACKs.
pub struct VideoStreamAckWriter {
    send: SendStream,
    complete: bool,
}

impl VideoStreamAckWriter {
    /// Acknowledge receipt of `mapping_id` back to the host for flow control.
    pub async fn ack_frame(&mut self, mapping_id: u64) -> Result<()> {
        self.send.write_all(&mapping_id.to_be_bytes()).await?;
        Ok(())
    }

    /// Gracefully finishes the ACK reverse stream.
    pub fn finish(mut self) {
        let _ = self.send.finish();
        self.complete = true;
    }
}

impl Drop for VideoStreamAckWriter {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.send.reset(ABANDONED.into());
        }
    }
}

/// A single accept loop serves audio and every video attachment. Bound parallel
/// reads so an incomplete picture cannot delay all smaller or newer streams.
pub struct MediaReceiver {
    connection: Connection,
    reads: JoinSet<Result<MediaPacket>>,
    pending_audio: VecDeque<AudioPacket>,
}
impl MediaReceiver {
    pub(super) fn new(connection: Connection) -> Self {
        Self {
            connection,
            reads: JoinSet::new(),
            pending_audio: VecDeque::new(),
        }
    }
    pub async fn recv_packet(&mut self) -> Result<MediaPacket> {
        self.next_packet(Duration::from_secs(10)).await
    }
    /// For sessions that have only requested video.
    pub async fn recv(&mut self) -> Result<VideoFrame> {
        self.recv_with_timeout(Duration::from_secs(10)).await
    }
    pub async fn recv_with_timeout(&mut self, timeout: Duration) -> Result<VideoFrame> {
        match self.next_packet(timeout).await? {
            MediaPacket::Video(frame) => Ok(frame),
            MediaPacket::Audio(_) | MediaPacket::DragFeedback(_) => {
                anyhow::bail!("unexpected media on a video-only receiver")
            }
        }
    }
    async fn next_packet(&mut self, timeout: Duration) -> Result<MediaPacket> {
        ensure!(!timeout.is_zero(), "frame timeout must be positive");
        if let Some(packet) = self.pending_audio.pop_front() {
            return Ok(MediaPacket::Audio(packet));
        }
        loop {
            tokio::select! {
                biased;
                datagram = self.connection.read_datagram() => {
                    let bytes = datagram?;
                    let mut batch = audio::decode_opus_datagram_batch(&bytes)?.into_iter();
                    if let Some(first) = batch.next() {
                        self.pending_audio.extend(batch);
                        return Ok(MediaPacket::Audio(first));
                    }
                }
                result = self.reads.join_next(), if !self.reads.is_empty() => {
                    return result.context("media reader ended")?.context("media reader panicked")?;
                }
                stream = self.connection.accept_uni(), if self.reads.len() < super::MEDIA_STREAMS => {
                    let guard = ReceiveGuard { stream: stream?, complete: false };
                    self.reads.spawn(read(guard, Instant::now() + timeout));
                }
            }
        }
    }
}

async fn read(mut guard: ReceiveGuard, deadline: Instant) -> Result<MediaPacket> {
    tokio::time::timeout_at(deadline.into(), async {
        let mut magic = [0; 4];
        guard.stream.read_exact(&mut magic).await?;
        let packet = match magic {
            crate::drag_feedback::MAGIC => {
                MediaPacket::DragFeedback(crate::drag_feedback::read(&mut guard.stream).await?)
            }
            media::MAGIC => MediaPacket::Video(media::read_payload(&mut guard.stream).await?),
            audio::MAGIC => MediaPacket::Audio(AudioPacket::Pcm(
                audio::read_payload(&mut guard.stream).await?,
            )),
            audio::OPUS_MAGIC => {
                MediaPacket::Audio(audio::read_opus_payload(&mut guard.stream).await?)
            }
            _ => anyhow::bail!("unknown media stream format"),
        };
        ensure!(
            guard.stream.read(&mut [0; 1]).await?.is_none(),
            "media stream has trailing bytes"
        );
        guard.complete = true;
        Ok(packet)
    })
    .await
    .context("media receive deadline expired")?
}
struct ReceiveGuard {
    stream: RecvStream,
    complete: bool,
}
impl Drop for ReceiveGuard {
    fn drop(&mut self) {
        if !self.complete {
            let _ = self.stream.stop(ABANDONED.into());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_priorities_preserve_fifo_order_and_tier_isolation() {
        let priorities = VideoPriorities::new();
        let a1 = priorities.allocate(true, true);
        let a2 = priorities.allocate(true, false);
        let a3 = priorities.allocate(true, false);
        let b1 = priorities.allocate(false, false);
        let b2 = priorities.allocate(false, false);

        // Control/input = 0, audio/drag feedback = -1; all video stays strictly below -1.
        assert!(a1 < -1);
        assert!(a1 > a2 && a2 > a3);
        assert!(a3 > b1 && b1 > b2);

        // Idle reset restores the top of each tier cleanly.
        assert_eq!(priorities.allocate(true, true), a1);
        assert_eq!(priorities.allocate(false, false), b1);
    }

    #[test]
    fn opus_redundancy_includes_prior_copies_when_device_position_is_zero() {
        let mut history = AudioRedundancyHistory::default();
        let make_pkt = |seq: u64, discontinuity: bool, tag: u8| AudioPacket::Opus {
            header: audio::PcmHeader {
                attachment: 7,
                generation: 3,
                sequence: seq,
                frames: audio::OPUS_FRAMES,
                device_position: 0,
                qpc_100ns: seq * 100_000,
                timestamp_valid: true,
                discontinuity,
                silent: false,
            },
            payload: vec![tag; audio::OPUS_BYTES],
        };

        let mut last = Vec::new();
        for seq in 1..=5u64 {
            last = history
                .encode_with_redundancy(&make_pkt(seq, seq == 1, seq as u8), 1200)
                .unwrap();
        }
        let decoded = audio::decode_opus_datagram_batch(&last).unwrap();
        let seqs: Vec<u64> = decoded.iter().map(|p| p.header().sequence).collect();
        assert_eq!(seqs, vec![2, 4, 5]);

        // A discontinuity clears history so packets across a silence gap are never mixed.
        let after_gap = history
            .encode_with_redundancy(&make_pkt(6, true, 6), 1200)
            .unwrap();
        let decoded_gap = audio::decode_opus_datagram_batch(&after_gap).unwrap();
        assert_eq!(decoded_gap.len(), 1);
        assert_eq!(decoded_gap[0].header().sequence, 6);
    }
}
