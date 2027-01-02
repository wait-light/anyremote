use anyremote_session::media::{VideoFrame, VideoHeader};
use anyremote_session::{
    Command, ControlRequest, Geometry, Identity, Link, Server, connect, generate_identity_pair,
    read_message, write_message,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;

static NEXT: AtomicU64 = AtomicU64::new(1);
struct Credentials {
    directory: PathBuf,
    server: Identity,
    client: Identity,
}
impl Credentials {
    fn new() -> anyhow::Result<Self> {
        let directory = std::env::temp_dir().join(format!(
            "anyremote-session-test-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        generate_identity_pair(&directory)?;
        Ok(Self {
            server: Identity::load(&directory.join("server.json"))?,
            client: Identity::load(&directory.join("client.json"))?,
            directory,
        })
    }
}
impl Drop for Credentials {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}
async fn pair(credentials: &Credentials) -> anyhow::Result<(Server, Link, Link)> {
    let server = Server::bind("127.0.0.1:0".parse()?, &credentials.server)?;
    let (client, host) = tokio::try_join!(
        connect(server.local_addr()?, &credentials.client),
        server.accept()
    )?;
    assert_eq!(client.peer_id, credentials.server.fingerprint());
    assert_eq!(host.peer_id, credentials.client.fingerprint());
    Ok((server, host, client))
}
fn frame() -> VideoFrame {
    VideoFrame {
        header: VideoHeader {
            mapping: anyremote_session::media::ViewMapping::Window {
                window_id: 2,
                geometry: Geometry {
                    position_revision: 1,
                    layout_revision: 1,
                    input_revision: 1,
                    window: [0, 0, 64, 64],
                    client: [0, 0, 64, 64],
                    capture_origin: [0, 0],
                },
                surfaces: vec![anyremote_session::media::SurfaceMapping {
                    window_id: 2,
                    geometry: Geometry {
                        position_revision: 1,
                        layout_revision: 1,
                        input_revision: 1,
                        window: [0, 0, 64, 64],
                        client: [0, 0, 64, 64],
                        capture_origin: [0, 0],
                    },
                    enabled: true,
                    foreground: true,
                    capture_timestamp_100ns: 1,
                }],
            },
            attachment: 1,
            mapping_id: 3,

            stream_id: 1,
            generation: 1,
            sequence: 1,
            size: [64, 64],
            frame_rate: [60, 1],
            timestamp_100ns: 1,
            capture_timestamp_100ns: 1,
            duration_100ns: 166667,
            keyframe: true,
            codec: anyremote_session::media::VideoCodec::H264,
        },
        h264: vec![
            0, 0, 1, 0x67, 0x80, 0, 0, 1, 0x68, 0x80, 0, 0, 1, 0x65, 0x80,
        ],
        alpha: Some(vec![127; 4096]),
    }
}

#[tokio::test]
async fn authenticated_channels_and_media_are_independent() -> anyhow::Result<()> {
    let credentials = Credentials::new()?;
    let (_server, mut host, mut client) = pair(&credentials).await?;
    let mut sender = host.media_sender();
    let mut receiver = client.media_receiver();
    let media = frame();
    let control = ControlRequest {
        id: anyremote_session::RequestId::new(1).unwrap(),
        command: Command::ListWindows,
    };
    let input = ControlRequest {
        id: anyremote_session::RequestId::new(2).unwrap(),
        command: Command::Status,
    };
    write_message(&mut client.control.send, &control).await?;
    write_message(&mut client.input.send, &input).await?;
    assert_eq!(
        read_message::<_, ControlRequest>(&mut host.input.recv).await?,
        input
    );
    assert_eq!(
        read_message::<_, ControlRequest>(&mut host.control.recv).await?,
        control
    );
    let (sent, received) = tokio::join!(
        sender.send(&media, Instant::now() + Duration::from_secs(3)),
        receiver.recv()
    );
    sent?;
    assert_eq!(received?, media);
    host.connection.close(0u32.into(), b"test complete");
    Ok(())
}

#[tokio::test]
async fn stalled_video_stream_allows_audio_and_another_attachment_to_arrive() -> anyhow::Result<()>
{
    use anyremote_session::{
        MediaPacket,
        audio::{PcmFrame, PcmHeader},
    };
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;
    let mut incomplete = host.connection.open_uni().await?;
    incomplete.write_all(b"ARV1").await?;
    let mut receiver = client.media_receiver();
    let audio = PcmFrame {
        header: PcmHeader {
            attachment: 2,
            generation: 3,
            sequence: 1,
            frames: 1,
            device_position: 10,
            qpc_100ns: 500,
            timestamp_valid: true,
            discontinuity: true,
            silent: false,
        },
        pcm: vec![1, 0, 7, 0],
    };
    let mut video = frame();
    video.header.attachment = 7;
    let mut speaker = host.audio_sender();
    let mut pictures = host.media_sender();
    let deadline = Instant::now() + Duration::from_secs(3);
    let collect = async {
        let mut samples = None;
        let mut picture = None;
        for _ in 0..2 {
            match receiver.recv_packet().await? {
                MediaPacket::DragFeedback(_) => panic!("unexpected drag feedback"),
                MediaPacket::Audio(packet) => samples = Some(packet),
                MediaPacket::Video(frame) => picture = Some(frame),
            }
        }
        assert_eq!(
            samples,
            Some(anyremote_session::audio::AudioPacket::Pcm(audio.clone()))
        );
        assert_eq!(picture.as_ref(), Some(&video));
        Ok::<_, anyhow::Error>(())
    };
    let (a, v, received) = tokio::join!(
        async { speaker.start(&audio, deadline).await?.await },
        pictures.send(&video, deadline),
        tokio::time::timeout_at(deadline.into(), collect)
    );
    a?;
    v?;
    received??;
    drop(receiver);
    assert!(
        tokio::time::timeout(Duration::from_secs(3), incomplete.stopped())
            .await??
            .is_some()
    );
    Ok(())
}

#[tokio::test]
async fn negotiated_opus_requires_exactly_one_packet_and_fin() -> anyhow::Result<()> {
    use anyremote_session::{
        MediaPacket,
        audio::{AudioPacket, OPUS_BYTES, OPUS_FRAMES, PcmHeader, write_packet},
    };
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;
    let packet = AudioPacket::Opus {
        header: PcmHeader {
            attachment: 4,
            generation: 2,
            sequence: 1,
            frames: OPUS_FRAMES,
            device_position: 480,
            qpc_100ns: 15000,
            timestamp_valid: true,
            discontinuity: true,
            silent: false,
        },
        payload: vec![0x91; OPUS_BYTES],
    };
    let mut receiver = client.media_receiver();
    let mut bytes = Vec::new();
    write_packet(&mut bytes, &packet).await?;
    for malformed in [
        &bytes[..bytes.len() - 1],
        &[bytes.as_slice(), &[0]].concat()[..],
    ] {
        let mut stream = host.connection.open_uni().await?;
        stream.write_all(malformed).await?;
        stream.finish()?;
        assert!(receiver.recv_packet().await.is_err());
    }
    let mut sender = host.audio_sender();
    let expiry = Instant::now() + Duration::from_secs(2);
    let (received, sent) = tokio::join!(receiver.recv_packet(), async {
        sender.start_app(&packet, expiry).await?.await
    });
    sent?;
    assert!(matches!(received?, MediaPacket::Audio(value) if value==packet));
    Ok(())
}

#[tokio::test]
async fn negotiated_opus_datagram_delivers_without_uni_streams_and_pcm_falls_back()
-> anyhow::Result<()> {
    use anyremote_session::{
        MediaPacket,
        audio::{AudioPacket, OPUS_BYTES, OPUS_FRAMES, PcmFrame, PcmHeader},
    };
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;
    let opus = AudioPacket::Opus {
        header: PcmHeader {
            attachment: 4,
            generation: 2,
            sequence: 7,
            frames: OPUS_FRAMES,
            device_position: 3360,
            qpc_100ns: 42_000,
            timestamp_valid: true,
            discontinuity: false,
            silent: false,
        },
        payload: vec![0x5a; OPUS_BYTES],
    };
    let pcm = AudioPacket::Pcm(PcmFrame {
        header: PcmHeader {
            attachment: 4,
            generation: 2,
            sequence: 8,
            frames: 480,
            device_position: 3840,
            qpc_100ns: 52_000,
            timestamp_valid: true,
            discontinuity: false,
            silent: false,
        },
        pcm: vec![0x11; 480 * 4],
    });
    let sender = host.audio_sender();
    let mut receiver = client.media_receiver();

    assert!(
        sender.try_send_datagram(&opus)?,
        "Opus10 must use QUIC unreliable datagrams when peer negotiates them"
    );
    let received = tokio::time::timeout(Duration::from_secs(2), receiver.recv_packet()).await??;
    assert!(matches!(received, MediaPacket::Audio(value) if value == opus));
    assert_eq!(
        host.connection.stats().frame_tx.reset_stream,
        0,
        "datagram audio must never emit RESET_STREAM frames"
    );
    assert!(
        !sender.try_send_datagram(&pcm)?,
        "PCM audio must return Ok(false) to fall back to uni-streams"
    );
    Ok(())
}

#[tokio::test]
async fn microphone_streams_keep_capture_order_when_acks_are_polled_in_reverse()
-> anyhow::Result<()> {
    use anyremote_session::audio::{PcmFrame, PcmHeader, read_frame};

    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;
    let mut microphone = client.audio_sender();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut acknowledgements = Vec::new();
    let capacity = anyremote_session::AudioSender::CAPACITY as u64;
    for sequence in 1..=capacity {
        let frame = PcmFrame {
            header: PcmHeader {
                attachment: 1,
                generation: 1,
                sequence,
                frames: 480,
                device_position: (sequence - 1) * 480,
                qpc_100ns: sequence * 100_000,
                timestamp_valid: true,
                discontinuity: false,
                silent: false,
            },
            pcm: vec![42; 480 * 4],
        };
        acknowledgements.push(microphone.start(&frame, deadline).await?);
        if sequence == capacity {
            let limit = Instant::now() + Duration::from_millis(30);
            assert!(microphone.start(&frame, limit).await.is_err());
        }
    }
    let receive = async {
        for sequence in 1..=capacity {
            let mut stream = host.connection.accept_uni().await?;
            assert_eq!(read_frame(&mut stream).await?.header.sequence, sequence);
            assert!(stream.read(&mut [0; 1]).await?.is_none());
        }
        Ok::<_, anyhow::Error>(())
    };
    let acknowledge = async {
        while let Some(ack) = acknowledgements.pop() {
            ack.await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::time::timeout_at(deadline.into(), async {
        tokio::try_join!(receive, acknowledge)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn unrelated_authority_and_wrong_client_certificate_are_rejected() -> anyhow::Result<()> {
    let trusted = Credentials::new()?;
    let other = Credentials::new()?;
    let server = Server::bind("127.0.0.1:0".parse()?, &trusted.server)?;
    let (client, host) = tokio::join!(
        connect(server.local_addr()?, &other.client),
        server.accept()
    );
    assert!(client.is_err());
    assert!(host.is_err());
    // Trust the actual server, but retain a client leaf from another CA. This
    // isolates the server's mandatory client-certificate verification.
    let mut untrusted = serde_json::to_value(&other.client)?;
    untrusted["authority"] = serde_json::to_value(&trusted.client)?["authority"].clone();
    let untrusted: Identity = serde_json::from_value(untrusted)?;
    let (client, host) = tokio::join!(connect(server.local_addr()?, &untrusted), server.accept());
    assert!(host.is_err());
    if let Ok(client) = client {
        tokio::time::timeout(Duration::from_secs(3), client.connection.closed()).await?;
    }
    assert!(generate_identity_pair(&trusted.directory).is_err());
    Ok(())
}

#[tokio::test]
async fn partial_and_trailing_media_are_stopped_without_blocking_control() -> anyhow::Result<()> {
    let credentials = Credentials::new()?;
    let (_server, mut host, mut client) = pair(&credentials).await?;
    let mut receiver = client.media_receiver();
    let mut stream = host.connection.open_uni().await?;
    stream.write_all(b"ARV1").await?;
    assert!(
        receiver
            .recv_with_timeout(Duration::from_millis(50))
            .await
            .is_err()
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(3), stream.stopped())
            .await??
            .is_some()
    );
    let mut stream = host.connection.open_uni().await?;
    anyremote_session::media::write_frame(&mut stream, &frame()).await?;
    stream.write_all(b"extra").await?;
    stream.finish()?;
    assert!(receiver.recv().await.is_err());
    let request = ControlRequest {
        id: anyremote_session::RequestId::new(1).unwrap(),
        command: Command::Status,
    };
    write_message(&mut client.control.send, &request).await?;
    assert_eq!(
        read_message::<_, ControlRequest>(&mut host.control.recv).await?,
        request
    );
    Ok(())
}

#[tokio::test]
async fn sender_deadline_resets_a_flow_control_blocked_frame() -> anyhow::Result<()> {
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;
    let mut sender = host.media_sender();
    let mut frame = frame();
    frame.h264.resize(12 * 1024 * 1024, 0x80);
    // No application reader: 12MiB cannot fit in the 8MiB stream window.
    assert!(
        sender
            .send(&frame, Instant::now() + Duration::from_millis(100))
            .await
            .is_err()
    );
    let mut receiver = client.media_receiver();
    assert!(
        tokio::time::timeout(Duration::from_secs(3), receiver.recv())
            .await?
            .is_err()
    );
    let recovered = super_frame();
    let (sent, read) = tokio::join!(
        sender.send(&recovered, Instant::now() + Duration::from_secs(3)),
        receiver.recv()
    );
    sent?;
    assert_eq!(read?, recovered);
    Ok(())
}
fn super_frame() -> VideoFrame {
    let mut value = frame();
    value.header.sequence = 2;
    value
}

#[tokio::test]
async fn fragmented_json_and_oversized_lengths_are_bounded() -> anyhow::Result<()> {
    let request = ControlRequest {
        id: anyremote_session::RequestId::new(5).unwrap(),
        command: Command::ListWindows,
    };
    let mut bytes = Vec::new();
    write_message(&mut bytes, &request).await?;
    let (mut writer, mut reader) = tokio::io::duplex(1);
    let task = tokio::spawn(async move {
        for byte in bytes {
            writer.write_u8(byte).await.unwrap();
        }
    });
    assert_eq!(
        read_message::<_, ControlRequest>(&mut reader).await?,
        request
    );
    task.await?;
    for bytes in [&[255, 255, 255, 255][..], &[0, 0, 0, 0], &[0, 0, 0, 9, 123]] {
        assert!(
            read_message::<_, ControlRequest>(&mut &*bytes)
                .await
                .is_err()
        );
    }
    Ok(())
}

#[tokio::test]
async fn started_message_deadline_covers_an_incomplete_length_prefix() -> anyhow::Result<()> {
    let (mut writer, mut reader) = tokio::io::duplex(8);
    writer.write_u8(0).await?;
    let result = anyremote_session::transport::read_message_with_timeout::<_, ControlRequest>(
        &mut reader,
        Duration::from_millis(25),
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("deadline"));
    Ok(())
}

#[tokio::test]
async fn start_video_owned_pipelines_multiple_frames_and_acknowledges() -> anyhow::Result<()> {
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;
    let mut sender = host.media_sender();
    let mut receiver = client.media_receiver();

    let mut f1 = frame();
    f1.header.sequence = 10;
    let mut f2 = frame();
    f2.header.sequence = 11;

    let deadline = Instant::now() + Duration::from_secs(3);
    let t1 = sender.start_video_owned(f1.clone(), true, deadline).await?;
    let t2 = sender.start_video_owned(f2.clone(), true, deadline).await?;

    let (received, ack1, ack2) = tokio::join!(
        async {
            let a = receiver.recv().await?;
            let b = receiver.recv().await?;
            Ok::<_, anyhow::Error>((a, b))
        },
        t1,
        t2,
    );
    ack1?;
    ack2?;
    let (r1, r2) = received?;
    let mut seqs = vec![r1.header.sequence, r2.header.sequence];
    seqs.sort();
    assert_eq!(seqs, vec![10, 11]);
    Ok(())
}

#[tokio::test]
async fn arv2_persistent_video_stream_preserves_fifo_order_and_acks() -> anyhow::Result<()> {
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;

    let deadline = Instant::now() + Duration::from_secs(3);
    let (sender, accepted) = tokio::try_join!(
        anyremote_session::VideoStreamSender::open(&host.connection, true, deadline),
        anyremote_session::uac::ServerStream::accept(&client.connection),
    )?;
    let anyremote_session::uac::ServerStream::Video(mut receiver) = accepted else {
        anyhow::bail!("expected ARV2 video stream");
    };
    let (mut writer, mut acks) = sender.split();

    let mut f1 = frame();
    f1.header.mapping_id = 101;
    f1.header.sequence = 1;
    let mut f2 = frame();
    f2.header.mapping_id = 102;
    f2.header.sequence = 2;
    f2.header.keyframe = false;
    f2.h264 = vec![0, 0, 1, 0x41, 0x99];
    f2.alpha = None;

    let recv_task = tokio::spawn(async move {
        let r1 = receiver.recv_frame(Duration::from_secs(3)).await?.unwrap();
        receiver.ack_frame(r1.header.mapping_id).await?;
        let r2 = receiver.recv_frame(Duration::from_secs(3)).await?.unwrap();
        receiver.ack_frame(r2.header.mapping_id).await?;
        let eof = receiver.recv_frame(Duration::from_secs(3)).await?;
        assert!(eof.is_none());
        Ok::<_, anyhow::Error>((r1, r2))
    });

    writer.write_frame(f1.clone(), deadline).await?;
    writer.set_priority(false);
    writer.write_frame(f2.clone(), deadline).await?;
    assert_eq!(acks.recv_ack().await?, Some(101));
    assert_eq!(acks.recv_ack().await?, Some(102));
    writer.finish();
    assert_eq!(acks.recv_ack().await?, None);

    let (r1, r2) = recv_task.await??;
    assert_eq!(r1, f1);
    assert_eq!(r2, f2);
    Ok(())
}

#[tokio::test]
async fn arv2_split_receiver_concurrent_recv_and_post_decode_acks_stay_in_sync()
-> anyhow::Result<()> {
    let credentials = Credentials::new()?;
    let (_server, host, client) = pair(&credentials).await?;

    let deadline = Instant::now() + Duration::from_secs(5);
    let (sender, accepted) = tokio::try_join!(
        anyremote_session::VideoStreamSender::open(&host.connection, true, deadline),
        anyremote_session::uac::ServerStream::accept(&client.connection),
    )?;
    let anyremote_session::uac::ServerStream::Video(receiver) = accepted else {
        anyhow::bail!("expected ARV2 video stream");
    };
    let (mut writer, mut acks) = sender.split();
    let (mut frame_reader, mut ack_writer) = receiver.split();

    let (ack_q_tx, mut ack_q_rx) =
        tokio::sync::mpsc::channel::<(u64, tokio::sync::oneshot::Receiver<u64>)>(2);
    let ack_task = tokio::spawn(async move {
        while let Some((mapping_id, rx)) = ack_q_rx.recv().await {
            let id = rx.await.unwrap_or(mapping_id);
            ack_writer.ack_frame(id).await?;
        }
        ack_writer.finish();
        Ok::<_, anyhow::Error>(())
    });

    let total_frames = 20u64;
    let recv_task = tokio::spawn(async move {
        let mut received = Vec::new();
        while let Some(f) = frame_reader.recv_frame(Duration::from_secs(5)).await? {
            let mapping_id = f.header.mapping_id;
            received.push((f.header.sequence, mapping_id, f.h264.len()));
            let (tx, rx) = tokio::sync::oneshot::channel();
            // Simulate asynchronous VideoToolbox decode completing while next frame is mid-read.
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(2)).await;
                let _ = tx.send(mapping_id);
            });
            ack_q_tx.send((mapping_id, rx)).await?;
        }
        drop(ack_q_tx);
        ack_task.await??;
        Ok::<_, anyhow::Error>(received)
    });

    let ack_collector = tokio::spawn(async move {
        let mut got = Vec::new();
        while let Some(id) = acks.recv_ack().await? {
            got.push(id);
        }
        Ok::<_, anyhow::Error>(got)
    });

    for seq in 1..=total_frames {
        let mut f = frame();
        f.header.sequence = seq;
        f.header.mapping_id = 1000 + seq;
        f.header.keyframe = seq == 1;
        // 64 KiB valid Annex-B payload forces multiple QUIC stream chunks while previous ACKs fire concurrently.
        let mut payload = if seq == 1 {
            f.h264.clone()
        } else {
            vec![0, 0, 1, 0x41, 0x80]
        };
        payload.resize(64 * 1024, (0x80 | (seq & 0x7F)) as u8);
        f.h264 = payload;
        f.alpha = None;
        writer.write_frame(f, deadline).await?;
    }
    writer.finish();

    let received = recv_task.await??;
    let got_acks = ack_collector.await??;
    assert_eq!(received.len(), total_frames as usize);
    assert_eq!(got_acks.len(), total_frames as usize);
    for seq in 1..=total_frames {
        assert_eq!(received[(seq - 1) as usize], (seq, 1000 + seq, 64 * 1024));
        assert_eq!(got_acks[(seq - 1) as usize], 1000 + seq);
    }
    Ok(())
}
