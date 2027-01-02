use super::*;
use anyremote_audio_pipeline::MIN_TARGET_MS;
use anyremote_session::audio::{
    AudioProfile, OPUS_BYTES, OPUS_FRAMES, OPUS_RED_MAGIC, PcmFrame, PcmHeader,
    SESSION_AUDIO_ATTACHMENT, decode_opus_datagram_batch,
};
use std::time::Duration;

#[derive(Default)]
struct RecordingSink {
    samples: Vec<i16>,
    muted: bool,
    resets: u32,
}

impl AudioOutputBackend for RecordingSink {
    fn write_pcm(&mut self, interleaved_s16: &[i16]) -> Result<(), PlatformError> {
        if !self.muted {
            self.samples.extend_from_slice(interleaved_s16);
        }
        Ok(())
    }

    fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
    }
}

impl AudioPlaybackSink for RecordingSink {
    fn reset_buffer(&mut self) {
        self.resets += 1;
    }
}

fn sine_sample(frame: u64) -> i16 {
    (10_000.0 * (frame as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin()) as i16
}

fn encode_opus_stream(count: u64, attachment: u64, generation: u64) -> Vec<AudioPacket> {
    let mut enc =
        opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::LowDelay).unwrap();
    enc.set_bitrate(opus::Bitrate::Bits(192_000)).unwrap();
    enc.set_vbr(false).unwrap();
    let mut packets = Vec::with_capacity(count as usize);
    for idx in 0..count {
        let base = idx * u64::from(OPUS_FRAMES);
        let mut pcm = Vec::with_capacity(OPUS_FRAMES as usize * 2);
        for f in 0..u64::from(OPUS_FRAMES) {
            let s = sine_sample(base + f);
            pcm.push(s);
            pcm.push(s);
        }
        let payload = enc.encode_vec(&pcm, OPUS_BYTES).unwrap();
        assert_eq!(payload.len(), OPUS_BYTES);
        packets.push(AudioPacket::Opus {
            header: PcmHeader {
                attachment,
                generation,
                sequence: idx + 1,
                frames: OPUS_FRAMES,
                device_position: 0, // Matches Windows WASAPI Process Loopback.
                qpc_100ns: (idx + 1) * 100_000,
                timestamp_valid: true,
                discontinuity: idx == 0,
                silent: false,
            },
            payload,
        });
    }
    packets
}

/// Builds wire-identical `ARO2` redundant datagrams (`N-3`, `N-1`, `N`) just
/// like `anyremote_session::transport::media_io::AudioRedundancyHistory`.
fn build_aro2_datagram(packets: &[AudioPacket], idx: usize) -> Vec<u8> {
    let AudioPacket::Opus { header, payload } = &packets[idx] else {
        panic!("expected Opus packet");
    };
    let mut copies: Vec<(u8, &PcmHeader, &[u8])> = Vec::new();
    for delta in [3usize, 1usize] {
        if idx >= delta {
            let AudioPacket::Opus {
                header: prev_h,
                payload: prev_p,
            } = &packets[idx - delta]
            else {
                panic!("expected Opus packet");
            };
            copies.push((delta as u8, prev_h, prev_p.as_slice()));
        }
    }
    let header_bytes = serde_json::to_vec(header).unwrap();
    if copies.is_empty() {
        let mut encoded = Vec::new();
        encoded.extend_from_slice(&anyremote_session::audio::OPUS_MAGIC);
        encoded.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
        encoded.extend_from_slice(&header_bytes);
        encoded.extend_from_slice(payload);
        return encoded;
    }
    let mut encoded = Vec::new();
    encoded.extend_from_slice(&OPUS_RED_MAGIC);
    encoded.push(copies.len() as u8);
    encoded.extend_from_slice(&(header_bytes.len() as u32).to_le_bytes());
    encoded.extend_from_slice(&header_bytes);
    encoded.extend_from_slice(payload);
    for (delta, prev_h, prev_p) in copies {
        let flags = u8::from(prev_h.discontinuity) | (u8::from(prev_h.silent) << 1);
        encoded.push(delta);
        encoded.push(flags);
        encoded.extend_from_slice(prev_p);
    }
    encoded
}

fn measure_sine_snr_db(interleaved_s16: &[i16], start_frame: usize, end_frame: usize) -> f64 {
    // Opus LowDelay at 48 kHz adds 120 frames of algorithmic lookahead.
    const LOOKAHEAD: usize = 120;
    let mut signal = 0.0f64;
    let mut error = 0.0f64;
    for f in start_frame..end_frame {
        let ideal = f64::from(sine_sample(f as u64));
        let actual = f64::from(interleaved_s16[(f + LOOKAHEAD) * 2]);
        signal += ideal * ideal;
        error += (actual - ideal).powi(2);
    }
    10.0 * (signal / error.max(1e-9)).log10()
}

#[test]
fn opus_decoder_round_trips_48k_stereo_10ms_frame() {
    let mut enc = opus::Encoder::new(48_000, opus::Channels::Stereo, opus::Application::Audio)
        .expect("Opus encoder");
    let pcm_in = vec![0i16; 480 * 2];
    let mut encoded = vec![0u8; 512];
    let n = enc.encode(&pcm_in, &mut encoded).expect("Opus encode");
    assert!(n > 0);

    let mut dec = MacOpusDecoder::new().expect("MacOpusDecoder");
    let pcm_out = dec.decode_packet(&encoded[..n]).expect("Opus decode");
    assert_eq!(pcm_out.len(), 480 * 2);
    let plc = dec.decode_plc().expect("Opus PLC");
    assert_eq!(plc.len(), 480 * 2);
}

#[test]
fn mac_audio_output_starts_accepts_bounded_pcm_and_disposes_cleanly() {
    let mut out = MacAudioOutput::new().expect("macOS AudioQueue output initialized");
    assert!(!out.is_running(), "output must start paused at 0% idle CPU");
    out.set_muted(true);
    let silence = vec![0i16; 960];
    for _ in 0..20 {
        out.write_pcm(&silence).unwrap();
    }
    assert!(!out.is_running(), "muted output must stay paused");
}

#[test]
fn mac_audio_output_auto_pauses_after_idle_silence_and_rebuilds_on_route_change() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeOutputDriver {
        rt: Arc<OutputRtState>,
        running: Arc<AtomicBool>,
        stop: Arc<AtomicBool>,
        rebuilds: Arc<AtomicUsize>,
        consumer: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeOutputDriver {
        fn new(wakeups: Arc<AtomicUsize>, rebuilds: Arc<AtomicUsize>) -> Self {
            let rt = Arc::new(OutputRtState {
                spsc: spsc::SpscStereoRing::new(),
                muted: AtomicBool::new(false),
                stopping: AtomicBool::new(false),
            });
            let running = Arc::new(AtomicBool::new(false));
            let stop = Arc::new(AtomicBool::new(false));
            let rt_bg = rt.clone();
            let running_bg = running.clone();
            let stop_bg = stop.clone();
            let consumer = std::thread::spawn(move || {
                let mut scratch = [[0i16; 2]; QUEUE_BUFFER_FRAMES];
                while !stop_bg.load(Ordering::Acquire) {
                    if running_bg.load(Ordering::Acquire) {
                        wakeups.fetch_add(1, Ordering::AcqRel);
                        let _ = rt_bg.spsc.pop_slice(&mut scratch);
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            });
            Self {
                rt,
                running,
                stop,
                rebuilds,
                consumer: Some(consumer),
            }
        }
    }

    impl Drop for FakeOutputDriver {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(h) = self.consumer.take() {
                let _ = h.join();
            }
        }
    }

    impl OutputQueueDriver for FakeOutputDriver {
        fn rt(&self) -> &Arc<OutputRtState> {
            &self.rt
        }
        fn is_running(&self) -> bool {
            self.running.load(Ordering::Acquire)
        }
        fn start(&mut self) -> Result<(), PlatformError> {
            self.running.store(true, Ordering::Release);
            Ok(())
        }
        fn pause(&mut self) {
            self.running.store(false, Ordering::Release);
            self.rt.spsc.reset_when_stopped();
        }
        fn rebuild(&mut self, _muted: bool) -> Result<(), PlatformError> {
            self.rebuilds.fetch_add(1, Ordering::AcqRel);
            self.rt.spsc.reset_when_stopped();
            Ok(())
        }
    }

    let wakeups = Arc::new(AtomicUsize::new(0));
    let rebuilds = Arc::new(AtomicUsize::new(0));
    let driver = FakeOutputDriver::new(wakeups.clone(), rebuilds.clone());
    let mut out = MacAudioOutput::from_driver(driver, Duration::from_millis(120), false).unwrap();
    assert!(!out.is_running());

    // Push 50 ms of active tone -> worker starts output & feeds SPSC lock-free.
    let tone: Vec<i16> = (0..QUEUE_BUFFER_FRAMES as u64)
        .flat_map(|i| {
            let s = sine_sample(i);
            [s, s]
        })
        .collect();
    for _ in 0..5 {
        out.write_pcm(&tone).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while !out.is_running() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(out.is_running(), "output should start when audio arrives");

    // Simulate a default output device / AirPods route change while playing.
    out.trigger_route_change_for_test();
    let rebuild_deadline = Instant::now() + Duration::from_secs(1);
    while rebuilds.load(Ordering::Acquire) == 0 && Instant::now() < rebuild_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(rebuilds.load(Ordering::Acquire), 1);
    assert!(
        out.is_running(),
        "output must resume running after route rebuild"
    );

    // Wait past the 120 ms idle pause timeout -> output must auto-pause to 0 Hz wakeups.
    let pause_deadline = Instant::now() + Duration::from_secs(2);
    while out.is_running() && Instant::now() < pause_deadline {
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(
        !out.is_running(),
        "output must auto-pause after idle silence to eliminate 100 Hz wakeups"
    );
    let wakeups_at_pause = wakeups.load(Ordering::Acquire);
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        wakeups.load(Ordering::Acquire),
        wakeups_at_pause,
        "paused output must incur zero audio callback wakeups"
    );

    // Subsequent audio resumes playback cleanly.
    for _ in 0..5 {
        out.write_pcm(&tone).unwrap();
    }
    let resume_deadline = Instant::now() + Duration::from_secs(1);
    while !out.is_running() && Instant::now() < resume_deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        out.is_running(),
        "output must resume cleanly after idle pause"
    );
}

#[test]
fn mac_audio_input_enumerates_real_coreaudio_devices() {
    let input = MacAudioInput::new();
    let devices = input.list_input_devices().unwrap();
    let default_count = devices.iter().filter(|d| d.is_default).count();
    assert!(
        default_count <= 1,
        "at most one default CoreAudio input device"
    );
    for dev in &devices {
        assert!(!dev.id.trim().is_empty(), "device UID must be non-empty");
        assert!(!dev.name.trim().is_empty(), "device name must be non-empty");
    }
    if let Some(first) = devices.first()
        && default_count == 1
    {
        assert!(
            first.is_default,
            "default input device must be sorted first"
        );
    }
}

#[test]
fn aro2_redundant_datagrams_deduplicate_and_preserve_clean_tone() {
    let packets = encode_opus_stream(30, SESSION_AUDIO_ATTACHMENT, 1);
    let receiver = MacAudioReceiver::new(Some(RecordingSink::default()));
    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 1, AudioProfile::Opus10)
        .unwrap();

    let mut total_unpacked = 0usize;
    for idx in 0..packets.len() {
        let datagram = build_aro2_datagram(&packets, idx);
        let batch = decode_opus_datagram_batch(&datagram).unwrap();
        total_unpacked += batch.len();
        for pkt in batch {
            receiver.push_packet(pkt);
        }
    }
    // ARO2 emits ~3x packets (N-3, N-1, N); receiver must play exact 1x PCM.
    assert!(total_unpacked > packets.len() * 2);

    let (seq, plc, resets, skipped) = receiver.stream_stats(SESSION_AUDIO_ATTACHMENT).unwrap();
    assert_eq!(seq, 30);
    assert_eq!(plc, 0);
    assert_eq!(resets, 0);
    assert_eq!(skipped, 0);

    receiver.with_sink(|sink| {
        let sink = sink.unwrap();
        assert_eq!(sink.samples.len(), 30 * OPUS_FRAMES as usize * 2);
        let snr = measure_sine_snr_db(&sink.samples, 480, 30 * 480 - 240);
        assert!(
            snr > 20.0,
            "ARO2 deduplicated playback SNR too low: {snr:.2} dB"
        );
    });
}

#[test]
fn aro2_recovers_three_consecutive_dropped_datagrams_without_plc() {
    let packets = encode_opus_stream(30, SESSION_AUDIO_ATTACHMENT, 2);
    let receiver = MacAudioReceiver::new(Some(RecordingSink::default()));
    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 2, AudioProfile::Opus10)
        .unwrap();

    for idx in 0..packets.len() {
        // Drop a 3-datagram Wi-Fi burst (indices 10, 11, 12).
        if matches!(idx, 10..=12) {
            continue;
        }
        let datagram = build_aro2_datagram(&packets, idx);
        for pkt in decode_opus_datagram_batch(&datagram).unwrap() {
            receiver.push_packet(pkt);
        }
    }

    let (seq, plc, resets, skipped) = receiver.stream_stats(SESSION_AUDIO_ATTACHMENT).unwrap();
    assert_eq!(seq, 30);
    assert_eq!(plc, 0, "3-packet burst must recover bit-exactly via ARO2");
    assert_eq!(resets, 0);
    assert_eq!(skipped, 0);

    receiver.with_sink(|sink| {
        let sink = sink.unwrap();
        assert_eq!(sink.samples.len(), 30 * OPUS_FRAMES as usize * 2);
        let snr = measure_sine_snr_db(&sink.samples, 480, 30 * 480 - 240);
        assert!(
            snr > 20.0,
            "ARO2 burst-recovered playback SNR too low: {snr:.2} dB"
        );
    });
}

#[test]
fn extended_loss_uses_opus_plc_and_blackout_resets_with_fade_in() {
    let packets = encode_opus_stream(28, SESSION_AUDIO_ATTACHMENT, 3);
    let receiver = MacAudioReceiver::new(Some(RecordingSink::default()));
    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 3, AudioProfile::Opus10)
        .unwrap();

    // Feed packets 0..5, drop 5..7 (2 packets -> PLC), then feed 7..12,
    // drop 12..20 (8 packets > MAX_PLC -> decoder reset + 2 ms fade-in), feed 20..28.
    for (idx, pkt) in packets.into_iter().enumerate() {
        if matches!(idx, 5..=6 | 12..=19) {
            continue;
        }
        receiver.push_packet(pkt);
    }

    let (seq, plc, resets, skipped) = receiver.stream_stats(SESSION_AUDIO_ATTACHMENT).unwrap();
    assert_eq!(seq, 28);
    assert_eq!(plc, 2);
    assert_eq!(resets, 1);
    assert_eq!(skipped, 10);

    receiver.with_sink(|sink| {
        let sink = sink.unwrap();
        // 18 delivered frames (28 - 2 - 8) + 2 PLC frames = 20 x 480 stereo frames.
        assert_eq!(sink.samples.len(), 20 * OPUS_FRAMES as usize * 2);
        // First sample after blackout reset (5 + 2 PLC + 5 = frame index 12 * 480)
        // must start at 0 (2 ms fade-in).
        let blackout_resume_offset = 12 * OPUS_FRAMES as usize * 2;
        assert_eq!(sink.samples[blackout_resume_offset], 0);
        assert_eq!(sink.samples[blackout_resume_offset + 1], 0);
    });
}

#[test]
fn early_datagrams_stage_until_app_audio_started_and_stale_generation_drops() {
    let gen1 = encode_opus_stream(6, SESSION_AUDIO_ATTACHMENT, 1);
    let gen2 = encode_opus_stream(6, SESSION_AUDIO_ATTACHMENT, 2);
    let receiver = MacAudioReceiver::new(Some(RecordingSink::default()));

    // First 3 datagrams overtake AppAudioStarted.
    for idx in 0..3 {
        for pkt in decode_opus_datagram_batch(&build_aro2_datagram(&gen1, idx)).unwrap() {
            receiver.push_packet(pkt);
        }
    }
    receiver.with_sink(|sink| assert!(sink.unwrap().samples.is_empty()));

    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 1, AudioProfile::Opus10)
        .unwrap();
    receiver.with_sink(|sink| {
        assert_eq!(sink.unwrap().samples.len(), 3 * OPUS_FRAMES as usize * 2);
    });

    // Switch to generation 2 -> buffer resets and old generation 1 packets are dropped.
    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 2, AudioProfile::Opus10)
        .unwrap();
    for pkt in &gen1[3..] {
        receiver.push_packet(pkt.clone());
    }
    receiver.with_sink(|sink| {
        let sink = sink.unwrap();
        assert_eq!(sink.resets, 1);
        assert_eq!(sink.samples.len(), 3 * OPUS_FRAMES as usize * 2);
    });
    for pkt in &gen2 {
        receiver.push_packet(pkt.clone());
    }
    assert_eq!(
        receiver.stream_stats(SESSION_AUDIO_ATTACHMENT).unwrap().0,
        6
    );
}

#[test]
fn discontinuity_and_silent_flag_flush_immediately_without_click() {
    let mut packets = encode_opus_stream(12, SESSION_AUDIO_ATTACHMENT, 4);
    packets[8].mark_discontinuity();
    if let AudioPacket::Opus { header, .. } = &mut packets[9] {
        header.silent = true;
    }

    let receiver = MacAudioReceiver::new(Some(RecordingSink::default()));
    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 4, AudioProfile::Opus10)
        .unwrap();

    for pkt in &packets[..4] {
        receiver.push_packet(pkt.clone());
    }
    // Skip sequences 5..8 (silence pause on host) and resume with discontinuity at seq 9.
    receiver.push_packet(packets[8].clone());
    assert_eq!(
        receiver.stream_stats(SESSION_AUDIO_ATTACHMENT).unwrap().0,
        9,
        "discontinuity must flush immediately without waiting on reorder window"
    );
    receiver.push_packet(packets[9].clone());

    receiver.with_sink(|sink| {
        let sink = sink.unwrap();
        // 4 pre-pause + 1 resumed + 1 silent = 6 frames.
        assert_eq!(sink.samples.len(), 6 * OPUS_FRAMES as usize * 2);
        // Resumed frame starts with 2 ms fade-in from 0.
        let resumed_start = 4 * OPUS_FRAMES as usize * 2;
        assert_eq!(sink.samples[resumed_start], 0);
        // Silent frame is exact zeros.
        let silent_start = 5 * OPUS_FRAMES as usize * 2;
        assert!(sink.samples[silent_start..].iter().all(|&s| s == 0));
    });
}

#[test]
fn pcm_profile_deduplicates_and_respects_silence() {
    let receiver = MacAudioReceiver::new(Some(RecordingSink::default()));
    receiver
        .start_stream(SESSION_AUDIO_ATTACHMENT, 1, AudioProfile::Pcm)
        .unwrap();
    let make_pcm = |seq: u64, sample: i16, silent: bool| {
        let val = if silent { 0 } else { sample };
        let pcm: Vec<u8> = (0..480)
            .flat_map(|_| [val, val].into_iter().flat_map(i16::to_le_bytes))
            .collect();
        AudioPacket::Pcm(PcmFrame {
            header: PcmHeader {
                attachment: SESSION_AUDIO_ATTACHMENT,
                generation: 1,
                sequence: seq,
                frames: 480,
                device_position: (seq - 1) * 480,
                qpc_100ns: seq * 100_000,
                timestamp_valid: true,
                discontinuity: seq == 1,
                silent,
            },
            pcm,
        })
    };
    receiver.push_packet(make_pcm(1, 500, false));
    receiver.push_packet(make_pcm(1, 500, false)); // duplicate
    receiver.push_packet(make_pcm(2, 0, true));
    receiver.with_sink(|sink| {
        let sink = sink.unwrap();
        assert_eq!(sink.samples.len(), 2 * 480 * 2);
        assert!(sink.samples[..480 * 2].iter().all(|&s| s == 500));
        assert!(sink.samples[480 * 2..].iter().all(|&s| s == 0));
    });
}

#[test]
fn output_buffer_prebuffers_cold_start_and_fades_on_underrun() {
    let mut buf = OutputBuffer::new();
    let t0 = Instant::now();
    let tone: Vec<i16> = (0..480)
        .flat_map(|i| {
            let s = sine_sample(i);
            [s, s]
        })
        .collect();

    // Push 30 ms (< 40 ms cold-start prebuffer): callback must output silence while priming.
    for i in 0..3u64 {
        buf.push_interleaved(&tone, t0 + Duration::from_millis(i * 10));
    }
    let out_priming = buf.fill_next_quantum(false, t0 + Duration::from_millis(25));
    assert!(out_priming.iter().all(|&f| f == [0, 0]));
    assert!(buf.cold_starting);

    // 4th packet hits 40 ms -> playback begins smoothly without underruns.
    buf.push_interleaved(&tone, t0 + Duration::from_millis(30));
    let has_sound = buf
        .fill_next_quantum(false, t0 + Duration::from_millis(30))
        .iter()
        .any(|&f| f != [0, 0]);
    assert!(has_sound);
    assert!(!buf.cold_starting);
    assert_eq!(buf.pacer.underruns(), 0);

    // Drain queue during active tone to simulate sudden blackout -> underrun triggers
    // smooth rebuffering + target cushion bump (no hard click).
    let mut tick_ms = 40u64;
    for _ in 0..10 {
        let _ = buf.fill_next_quantum(false, t0 + Duration::from_millis(tick_ms));
        tick_ms += 10;
    }
    assert!(buf.pacer.underruns() >= 1);
    assert!(buf.pacer.is_rebuffering());
    assert!(buf.pacer.target_ms() > MIN_TARGET_MS);
}

#[test]
fn mac_opus_encoder_emits_strict_240_byte_cbr_packets_for_session_wire() {
    let mut enc = MacOpusEncoder::new(7).expect("MacOpusEncoder");
    let tone: Vec<i16> = (0..960)
        .flat_map(|i| {
            let s = sine_sample(i);
            [s, s]
        })
        .collect();
    let packets = enc.push_pcm_48k_stereo(&tone).expect("encode mic tone");
    assert_eq!(packets.len(), 2);
    for (idx, pkt) in packets.iter().enumerate() {
        let AudioPacket::Opus { header, payload } = pkt else {
            panic!("expected Opus10 packet");
        };
        header.validate().expect("valid header");
        assert_eq!(header.attachment, SESSION_MICROPHONE_ATTACHMENT);
        assert_eq!(header.generation, 7);
        assert_eq!(header.sequence, (idx + 1) as u64);
        assert_eq!(header.frames, OPUS_FRAMES);
        assert_eq!(
            payload.len(),
            OPUS_BYTES,
            "microphone Opus10 packet must be exact 240B CBR"
        );
    }
}

#[test]
fn output_buffer_sustained_stream_with_jitter_has_zero_underruns() {
    let mut buf = OutputBuffer::new();
    let t0 = Instant::now();
    let mut frame_cursor = 0u64;
    let mut next_chunk = || {
        let mut pcm = Vec::with_capacity(480 * 2);
        for _ in 0..480 {
            let s = sine_sample(frame_cursor);
            frame_cursor += 1;
            pcm.push(s);
            pcm.push(s);
        }
        pcm
    };

    // Simulate 1.5 seconds of 10 ms packets with periodic 20 ms jitter spikes.
    let mut buffered_in_net: Vec<Vec<i16>> = Vec::new();
    for tick in 0..150u64 {
        let now = t0 + Duration::from_millis(tick * 10);
        buffered_in_net.push(next_chunk());
        // Hold packets briefly every 250 ms to simulate 20 ms Wi-Fi jitter.
        let stalled = (tick % 25) == 10 || (tick % 25) == 11;
        if !stalled {
            for pkt in buffered_in_net.drain(..) {
                buf.push_interleaved(&pkt, now);
            }
        }
        let _ = buf.fill_next_quantum(false, now);
    }

    assert_eq!(
        buf.pacer.underruns(),
        0,
        "adaptive WSOLA buffer must absorb routine 20 ms jitter with zero underruns"
    );
}

#[test]
fn mac_audio_output_handles_repeated_lazy_start_pause_mute_and_resume() {
    let mut output = MacAudioOutput::new().expect("CoreAudio AudioQueue output");
    let pcm = vec![0i16; QUEUE_BUFFER_FRAMES * 2];
    for _ in 0..3 {
        output
            .write_pcm(&pcm)
            .expect("write_pcm should start or resume AudioQueue");
        output.reset();
    }
    output.set_muted(true);
    output
        .write_pcm(&pcm)
        .expect("muted write_pcm stays paused cleanly");
    output.set_muted(false);
    output
        .write_pcm(&pcm)
        .expect("unmuted write_pcm resumes AudioQueue cleanly");
}

#[test]
fn output_worker_does_not_stuff_silence_into_spsc_during_cold_start_prebuffer() {
    struct CapturingDriver {
        rt: Arc<OutputRtState>,
        running: bool,
    }

    impl OutputQueueDriver for CapturingDriver {
        fn rt(&self) -> &Arc<OutputRtState> {
            &self.rt
        }
        fn is_running(&self) -> bool {
            self.running
        }
        fn start(&mut self) -> Result<(), PlatformError> {
            self.running = true;
            Ok(())
        }
        fn pause(&mut self) {
            self.running = false;
            self.rt.spsc.reset_when_stopped();
        }
        fn rebuild(&mut self, _muted: bool) -> Result<(), PlatformError> {
            self.rt.spsc.reset_when_stopped();
            Ok(())
        }
    }

    let rt = Arc::new(OutputRtState {
        spsc: spsc::SpscStereoRing::new(),
        muted: AtomicBool::new(false),
        stopping: AtomicBool::new(false),
    });
    let driver = CapturingDriver {
        rt: rt.clone(),
        running: false,
    };
    let mut out = MacAudioOutput::from_driver(driver, Duration::from_secs(5), false).unwrap();

    let tone: Vec<i16> = (0..QUEUE_BUFFER_FRAMES as u64)
        .flat_map(|i| {
            let s = sine_sample(i + 20);
            [s, s]
        })
        .collect();

    // Only 10 ms arrived (< 40 ms prebuffer): worker must NOT start prematurely or
    // stuff 20 ms of artificial silence into the SPSC ring.
    out.write_pcm(&tone).unwrap();
    std::thread::sleep(Duration::from_millis(12));
    assert!(
        !out.is_running() && rt.spsc.len() == 0,
        "10 ms packet must wait for prebuffer instead of stuffing silence into SPSC"
    );

    // Deliver the remaining 30 ms -> prebuffer satisfied; first frames popped from
    // SPSC must immediately carry real signal (no 20 ms leading zero block).
    for _ in 0..3 {
        out.write_pcm(&tone).unwrap();
    }
    let deadline = Instant::now() + Duration::from_secs(1);
    while (!out.is_running() || rt.spsc.len() < QUEUE_BUFFER_FRAMES) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(out.is_running());
    let mut first_quantum = [[0i16; 2]; QUEUE_BUFFER_FRAMES];
    let n = rt.spsc.pop_slice(&mut first_quantum);
    assert_eq!(n, QUEUE_BUFFER_FRAMES);
    assert!(
        first_quantum.iter().any(|&[l, r]| l != 0 || r != 0),
        "first SPSC quantum after prebuffer must contain real audio, not stuffed silence"
    );
}

#[test]
fn mac_audio_receiver_per_stream_sinks_isolate_and_drop_independently() {
    use std::sync::Mutex;

    #[derive(Clone)]
    struct SharedRecordingSink {
        samples: Arc<Mutex<Vec<i16>>>,
        dropped: Arc<AtomicBool>,
    }

    impl AudioOutputBackend for SharedRecordingSink {
        fn write_pcm(&mut self, interleaved_s16: &[i16]) -> Result<(), PlatformError> {
            self.samples
                .lock()
                .unwrap()
                .extend_from_slice(interleaved_s16);
            Ok(())
        }

        fn set_muted(&mut self, _muted: bool) {}
    }

    impl AudioPlaybackSink for SharedRecordingSink {}

    impl Drop for SharedRecordingSink {
        fn drop(&mut self) {
            self.dropped
                .store(true, std::sync::atomic::Ordering::Release);
        }
    }

    type SinkRecord = (Arc<Mutex<Vec<i16>>>, Arc<AtomicBool>);
    let created: Arc<Mutex<Vec<SinkRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let created_factory = created.clone();
    let receiver = MacAudioReceiver::with_sink_factory(move || {
        let samples = Arc::new(Mutex::new(Vec::new()));
        let dropped = Arc::new(AtomicBool::new(false));
        created_factory
            .lock()
            .unwrap()
            .push((samples.clone(), dropped.clone()));
        Some(SharedRecordingSink { samples, dropped })
    });

    assert_eq!(receiver.active_stream_count(), 0);
    assert!(created.lock().unwrap().is_empty());

    receiver.start_stream(10, 1, AudioProfile::Pcm).unwrap();
    receiver.start_stream(20, 1, AudioProfile::Pcm).unwrap();
    assert_eq!(receiver.active_stream_count(), 2);
    assert_eq!(created.lock().unwrap().len(), 2);

    let make_pcm = |attachment: u64, seq: u64, sample: i16| {
        let pcm: Vec<u8> = (0..480)
            .flat_map(|_| [sample, sample].into_iter().flat_map(i16::to_le_bytes))
            .collect();
        AudioPacket::Pcm(PcmFrame {
            header: PcmHeader {
                attachment,
                generation: 1,
                sequence: seq,
                frames: 480,
                device_position: (seq - 1) * 480,
                qpc_100ns: seq * 100_000,
                timestamp_valid: true,
                discontinuity: seq == 1,
                silent: false,
            },
            pcm,
        })
    };

    receiver.push_packet(make_pcm(10, 1, 1111));
    receiver.push_packet(make_pcm(20, 1, 2222));

    let sinks = created.lock().unwrap().clone();
    assert_eq!(sinks[0].0.lock().unwrap().len(), 480 * 2);
    assert!(sinks[0].0.lock().unwrap().iter().all(|&s| s == 1111));
    assert_eq!(sinks[1].0.lock().unwrap().len(), 480 * 2);
    assert!(sinks[1].0.lock().unwrap().iter().all(|&s| s == 2222));

    // Removing attachment 10 drops only sink 0; attachment 20 keeps playing cleanly.
    receiver.remove_attachment(10);
    assert_eq!(receiver.active_stream_count(), 1);
    assert!(sinks[0].1.load(std::sync::atomic::Ordering::Acquire));
    assert!(!sinks[1].1.load(std::sync::atomic::Ordering::Acquire));

    receiver.push_packet(make_pcm(20, 2, 3333));
    assert_eq!(sinks[1].0.lock().unwrap().len(), 2 * 480 * 2);

    receiver.remove_attachment(20);
    assert_eq!(receiver.active_stream_count(), 0);
    assert!(sinks[1].1.load(std::sync::atomic::Ordering::Acquire));
}

#[test]
fn mac_audio_routes_desktop_idle_and_window_lifecycle() {
    use anyremote_client_core::core::ClientCore;
    use anyremote_session::{
        Attachment, CleanupResult, Command, ErrorCode, Failure, Geometry, InputDesktopState,
        ServerEvent, ViewTarget, WindowInfo, WindowRole, WindowsSessionInfo, WindowsSessionState,
    };

    let mut core = ClientCore::new(None);
    core.connect(1).unwrap();
    core.on_connected();
    core.connection_id = Some(42);
    let now = Instant::now();
    core.server(
        ServerEvent::WindowsSessionChanged {
            status: WindowsSessionInfo {
                windows_session_id: 1,
                session_identity: "ab".repeat(32),
                generation: 1,
                revision: 1,
                state: WindowsSessionState::RemoteAllowed,
                reason: None,
                cleanup: CleanupResult::Complete,
            },
        },
        now,
    )
    .unwrap();
    core.input_desktop = Some((1, InputDesktopState::DefaultActive));
    core.desktop_ready_revision = Some(1);
    core.take_effects();

    let make_win = |window_id: u64, app_id: u64, pid: u32, popup: bool| WindowInfo {
        window_id,
        app_id,
        parent_window_id: None,
        role: WindowRole::Independent,
        transient_popup: popup,
        floating_overlay: false,
        no_activate: false,
        fullscreen: false,
        title: format!("win-{window_id}"),
        app_name: Some("App".into()),
        app_group_id: None,
        process_id: pid,
        process_start_time: Some(500),
        dpi: 96,
        monitor_dpi: 96,
        geometry: Geometry {
            position_revision: 1,
            layout_revision: 1,
            input_revision: 1,
            window: [0, 0, 800, 600],
            client: [0, 0, 800, 600],
            capture_origin: [0, 0],
        },
        visible: true,
        minimized: false,
        foreground: false,
        enabled: true,
        frame: None,
        mode: None,
    };

    let receiver = MacAudioReceiver::with_sink_factory(|| Some(RecordingSink::default()));
    let mut routes = MacAudioRoutes::new();
    routes.set_welcome_capabilities(true, true, true);
    let mut next_req_id = 100u64;

    // 1. Connected with 0 views -> no remote audio started.
    assert!(
        routes
            .reconcile(&core, &receiver, &mut next_req_id, now)
            .is_empty()
    );
    assert_eq!(receiver.active_stream_count(), 0);

    // 2. Enter Desktop mode -> starts SESSION_AUDIO_ATTACHMENT with Opus10.
    let desktop_att = Attachment {
        id: 1,
        connection_id: 42,
        target: ViewTarget::Desktop { display_id: 1 },
    };
    core.attachment = Some(desktop_att.clone());
    let cmds = routes.reconcile(&core, &receiver, &mut next_req_id, now);
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        cmds[0].command,
        Command::StartAppAudio {
            attachment: SESSION_AUDIO_ATTACHMENT,
            profile: AudioProfile::Opus10,
        }
    );
    assert!(routes.on_server_event(
        &ServerEvent::AppAudioStarted {
            request_id: cmds[0].id,
            attachment: SESSION_AUDIO_ATTACHMENT,
            generation: 7,
            profile: AudioProfile::Opus10,
        },
        &receiver,
        now,
    ));
    assert_eq!(receiver.active_stream_count(), 1);

    // 3. Exit Desktop mode (0 views) -> immediately drops local sink and emits StopAppAudio.
    core.attachment = None;
    let cmds = routes.reconcile(&core, &receiver, &mut next_req_id, now);
    assert_eq!(receiver.active_stream_count(), 0);
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        cmds[0].command,
        Command::StopAppAudio {
            attachment: SESSION_AUDIO_ATTACHMENT,
            generation: 7,
        }
    );
    let stop_req_id = cmds[0].id;

    // 4. Rapidly re-entering Desktop before AppAudioStopped arrives waits cleanly
    //    and restarts once the stop completes.
    core.attachment = Some(desktop_att.clone());
    assert!(
        routes
            .reconcile(&core, &receiver, &mut next_req_id, now)
            .is_empty()
    );
    assert!(routes.on_server_event(
        &ServerEvent::AppAudioStopped {
            request_id: Some(stop_req_id),
            attachment: SESSION_AUDIO_ATTACHMENT,
            generation: 7,
            reason: None,
        },
        &receiver,
        now,
    ));
    let cmds = routes.reconcile(&core, &receiver, &mut next_req_id, now);
    assert_eq!(cmds.len(), 1);
    assert_eq!(
        cmds[0].command,
        Command::StartAppAudio {
            attachment: SESSION_AUDIO_ATTACHMENT,
            profile: AudioProfile::Opus10,
        }
    );
    routes.on_server_event(
        &ServerEvent::AppAudioStarted {
            request_id: cmds[0].id,
            attachment: SESSION_AUDIO_ATTACHMENT,
            generation: 8,
            profile: AudioProfile::Opus10,
        },
        &receiver,
        now,
    );
    assert_eq!(receiver.active_stream_count(), 1);

    // 5. Switch Desktop -> Window mode with two windows sharing PID 1000 + one
    //    popup + one second app PID 2000: stops SESSION_AUDIO_ATTACHMENT and
    //    starts only one stream per unique remote process tree.
    let win_a1 = Attachment {
        id: 10,
        connection_id: 42,
        target: ViewTarget::Window {
            app_id: 100,
            window_id: 1000,
        },
    };
    let win_a2 = Attachment {
        id: 11,
        connection_id: 42,
        target: ViewTarget::Window {
            app_id: 100,
            window_id: 1001,
        },
    };
    let popup = Attachment {
        id: 12,
        connection_id: 42,
        target: ViewTarget::Window {
            app_id: 100,
            window_id: 1002,
        },
    };
    let win_b = Attachment {
        id: 20,
        connection_id: 42,
        target: ViewTarget::Window {
            app_id: 200,
            window_id: 2000,
        },
    };
    core.windows = vec![
        make_win(1000, 100, 1000, false),
        make_win(1001, 100, 1000, false),
        make_win(1002, 100, 3000, true),
        make_win(2000, 200, 2000, false),
    ];
    core.retained.insert(10, win_a1.clone());
    core.retained.insert(11, win_a2);
    core.retained.insert(12, popup);
    core.retained.insert(20, win_b);
    core.attachment = Some(win_a1);

    let cmds = routes.reconcile(&core, &receiver, &mut next_req_id, now);
    assert_eq!(receiver.active_stream_count(), 0);
    assert_eq!(cmds.len(), 3);
    assert!(cmds.iter().any(|c| {
        c.command
            == Command::StopAppAudio {
                attachment: SESSION_AUDIO_ATTACHMENT,
                generation: 8,
            }
    }));
    let start_10 = cmds
        .iter()
        .find(|c| {
            c.command
                == Command::StartAppAudio {
                    attachment: 10,
                    profile: AudioProfile::Opus10,
                }
        })
        .expect("start window 10");
    let start_20 = cmds
        .iter()
        .find(|c| {
            c.command
                == Command::StartAppAudio {
                    attachment: 20,
                    profile: AudioProfile::Opus10,
                }
        })
        .expect("start window 20");
    // Retryable failure on window 20 schedules bounded backoff and retries after deadline.
    assert!(routes.on_server_event(
        &ServerEvent::Error {
            request_id: start_20.id,
            attachment: Some(20),
            error: Failure {
                code: ErrorCode::Busy,
                message: "settling".into(),
            },
        },
        &receiver,
        now,
    ));
    let retry_at = routes.next_deadline().expect("retry deadline scheduled");
    assert!(
        routes
            .reconcile(&core, &receiver, &mut next_req_id, now)
            .is_empty()
    );
    let retry_cmds = routes.reconcile(
        &core,
        &receiver,
        &mut next_req_id,
        retry_at + Duration::from_millis(1),
    );
    assert_eq!(retry_cmds.len(), 1);
    assert_eq!(
        retry_cmds[0].command,
        Command::StartAppAudio {
            attachment: 20,
            profile: AudioProfile::Opus10,
        }
    );

    routes.on_server_event(
        &ServerEvent::AppAudioStarted {
            request_id: start_10.id,
            attachment: 10,
            generation: 9,
            profile: AudioProfile::Opus10,
        },
        &receiver,
        now,
    );
    routes.on_server_event(
        &ServerEvent::AppAudioStarted {
            request_id: retry_cmds[0].id,
            attachment: 20,
            generation: 10,
            profile: AudioProfile::Opus10,
        },
        &receiver,
        now,
    );
    assert_eq!(receiver.active_stream_count(), 2);

    // 6. Disabling speaker silences and stops all active streams immediately.
    routes.set_speaker_allowed(false);
    let stop_cmds = routes.reconcile(&core, &receiver, &mut next_req_id, now);
    assert_eq!(receiver.active_stream_count(), 0);
    assert_eq!(stop_cmds.len(), 2);
}
