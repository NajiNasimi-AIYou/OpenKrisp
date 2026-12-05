//! Deterministic native recorder coverage.  This deliberately goes through the service worker
//! and the recording fan-out rather than pushing frames into `MeetingTimeline` directly.

use super::{MeetingService, StartRequest};
use audio_engine::{NativeAudioTaps, RecordingFixture};
use std::{
    fs,
    path::Path,
    thread,
    time::{Duration, Instant},
};

const YOU_HZ: f64 = 437.0;
const REMOTE_HZ: f64 = 883.0;
const YOU_RATE: u32 = 48_000;
const REMOTE_RATE: u32 = 44_100;
const STEP: Duration = Duration::from_millis(5);
const CAPTURE_STEPS: usize = 104;
const REMOTE_GAP: std::ops::Range<usize> = 40..60;

#[test]
fn service_captures_synchronized_tracks_without_idle_capture_and_survives_relaunch() {
    let temporary = tempfile::tempdir().expect("temporary meeting library");
    let root = temporary.path().join("meetings");

    // A service with no post-processing routes cannot be started and, importantly, cannot create
    // an entry merely because callers have attempted capture.
    let empty = MeetingService::new(root.clone(), NativeAudioTaps::default().recording_sources())
        .expect("empty service");
    assert_eq!(empty.status().phase, "idle");
    assert!(!empty.status().you_available && !empty.status().remote_available);
    assert!(
        empty
            .start(StartRequest {
                you: true,
                remote: false
            })
            .is_err()
    );
    assert!(empty.list().expect("empty library").is_empty());
    drop(empty);

    // These fixture writers install the same recording fan-out as a live post-processing route.
    // They are intentionally fed in real time: `AudioTapWriter` rejects stale callback data.
    let (taps, mut writers) = RecordingFixture::pair([YOU_RATE, REMOTE_RATE], [1, 1])
        .expect("synthetic post-processing routes");
    let sources = taps.recording_sources();
    let service = MeetingService::new(root.clone(), sources.clone()).expect("recording service");
    assert_eq!(service.status().phase, "idle");
    assert!(service.status().you_available && service.status().remote_available);

    // PCM submitted while no lease is armed must not be retained for the first recording.
    let before_start = sources.now_ns();
    writers[0]
        .submit(&vec![0.95; 240], before_start, before_start)
        .expect("unarmed synthetic submit");
    thread::sleep(STEP);

    service
        .start(StartRequest {
            you: true,
            remote: true,
        })
        .expect("start recording");
    assert_eq!(service.status().phase, "recording");
    feed_dual_capture(&sources, &mut writers, 0, CAPTURE_STEPS);
    let first_status = service.stop();
    assert!(matches!(first_status.phase, "finalizing" | "idle"));
    wait_until_idle(&service);

    let first = only_summary(&service);
    assert!(first.you && first.remote && !first.incomplete);
    assert!(
        first.duration_ms >= 430 && first.duration_ms <= 1_400,
        "{}ms",
        first.duration_ms
    );
    assert!(first.gap_count > 0);
    let remote_gap = first
        .gaps
        .iter()
        .filter(|gap| gap.source == "remote")
        .max_by_key(|gap| gap.end_ms.saturating_sub(gap.start_ms))
        .expect("remote silent-gap metadata");
    assert!(
        remote_gap.end_ms.saturating_sub(remote_gap.start_ms) >= 70,
        "expected the deliberate remote silence, got {remote_gap:?}"
    );

    let first_directory = root.join(&first.id);
    let you = read_pcm16_mono(&first_directory.join("you.wav"));
    let remote = read_pcm16_mono(&first_directory.join("remote.wav"));
    let playback_path = service
        .store
        .playback_path(&first.id)
        .expect("validated playback path");
    let playback = read_pcm16_mono(&playback_path);
    assert_eq!(you.len(), remote.len(), "native tracks share one timeline");
    assert_eq!(you.len(), playback.len(), "mix shares native timeline");
    assert!(you.len() >= 20_000, "captured frames: {}", you.len());
    assert!(
        you.iter().all(|sample| sample.unsigned_abs() < 23_000),
        "the high-amplitude pre-start sentinel leaked into the saved track"
    );
    let stable_begin = first_non_silent(&you)
        .max(first_non_silent(&remote))
        .saturating_add(1_000);
    let stable_end = stable_begin.saturating_add(6_000);
    assert!(stable_end <= you.len(), "enough steady audio was captured");
    assert_frequency(&you, YOU_RATE, YOU_HZ, stable_begin, stable_end);
    assert_frequency(&remote, YOU_RATE, REMOTE_HZ, stable_begin, stable_end);
    assert_summary_gap_is_silent(&remote, remote_gap.start_ms, remote_gap.end_ms);
    assert_mix(&you, &remote, &playback);

    // A fresh service instance is the relaunch boundary.  It must find the finalized first
    // recording and accept a second session using the same healthy routes.
    drop(service);
    let relaunched = MeetingService::new(root.clone(), sources.clone()).expect("relaunch service");
    assert_eq!(relaunched.list().expect("relaunch list").len(), 1);
    relaunched
        .start(StartRequest {
            you: true,
            remote: true,
        })
        .expect("second recording");
    feed_dual_capture(&sources, &mut writers, CAPTURE_STEPS, 26);
    relaunched.stop();
    wait_until_idle(&relaunched);
    let recordings = relaunched.list().expect("second list");
    assert_eq!(
        recordings.len(),
        2,
        "repeat capture is finalized independently"
    );
    assert!(recordings.iter().all(|summary| !summary.incomplete));

    relaunched
        .delete(&first.id)
        .expect("delete first recording");
    let remaining = relaunched.list().expect("list after delete");
    assert_eq!(remaining.len(), 1);
    assert_ne!(remaining[0].id, first.id);
    assert!(!first_directory.exists());
}

fn feed_dual_capture(
    sources: &audio_engine::RecordingSources,
    writers: &mut [audio_engine::RecordingFixtureWriter; 2],
    step_offset: usize,
    steps: usize,
) {
    let mut you_frame = step_offset * 240;
    let mut remote_frame = step_offset * 220 + step_offset / 2;
    let timestamp_base = sources.now_ns();
    let pace_base = Instant::now();
    for local_step in 0..steps {
        let absolute_step = step_offset + local_step;
        // Drive timestamps from native frame positions, not from host scheduler jitter. Pacing
        // remains contemporary with the 200ms tap window while the worker sees a stable 5ms
        // source clock on both differently-rated routes.
        let now = timestamp_base + local_step as u64 * 5_000_000;
        writers[0]
            .submit(&tone(YOU_HZ, YOU_RATE, you_frame, 240), now, now)
            .expect("you synthetic submit");
        let remote_frames = if absolute_step.is_multiple_of(2) {
            220
        } else {
            221
        };
        if !REMOTE_GAP.contains(&absolute_step) {
            writers[1]
                .submit(
                    &tone(REMOTE_HZ, REMOTE_RATE, remote_frame, remote_frames),
                    now,
                    now,
                )
                .expect("remote synthetic submit");
        }
        you_frame += 240;
        remote_frame += remote_frames;
        let next = pace_base + STEP * (local_step + 1) as u32;
        if let Some(remaining) = next.checked_duration_since(Instant::now()) {
            thread::sleep(remaining);
        }
    }
}

fn tone(frequency: f64, rate: u32, first_frame: usize, frames: usize) -> Vec<f32> {
    (0..frames)
        .map(|offset| {
            let phase = 2.0 * std::f64::consts::PI * frequency * (first_frame + offset) as f64
                / f64::from(rate);
            (phase.sin() * 0.55) as f32
        })
        .collect()
}

fn wait_until_idle(service: &MeetingService) {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if service.status().phase == "idle" {
            return;
        }
        assert_ne!(
            service.status().phase,
            "error",
            "recorder failed: {:?}",
            service.status().error
        );
        thread::sleep(Duration::from_millis(10));
    }
    panic!("meeting recorder did not finalize before bounded deadline");
}

fn only_summary(service: &MeetingService) -> super::MeetingSummary {
    let recordings = service.list().expect("recording list");
    assert_eq!(recordings.len(), 1);
    recordings.into_iter().next().expect("one summary")
}

fn read_pcm16_mono(path: &Path) -> Vec<i16> {
    let bytes = fs::read(path).expect("read WAV");
    assert!(bytes.len() >= 44 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WAVE");
    assert_eq!(u16::from_le_bytes([bytes[20], bytes[21]]), 1, "PCM WAV");
    assert_eq!(u16::from_le_bytes([bytes[22], bytes[23]]), 1, "mono WAV");
    assert_eq!(
        u32::from_le_bytes(bytes[24..28].try_into().unwrap()),
        YOU_RATE
    );
    assert_eq!(u16::from_le_bytes([bytes[34], bytes[35]]), 16, "PCM16 WAV");
    let declared = u32::from_le_bytes(bytes[40..44].try_into().unwrap()) as usize;
    assert_eq!(declared + 44, bytes.len(), "playable finalized WAV length");
    bytes[44..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample))
        .collect()
}

fn first_non_silent(samples: &[i16]) -> usize {
    samples
        .iter()
        .position(|sample| sample.unsigned_abs() > 750)
        .unwrap_or(samples.len())
}

fn assert_frequency(samples: &[i16], rate: u32, expected_hz: f64, begin: usize, end: usize) {
    let window = &samples[begin..end];
    let power = goertzel(window, rate, expected_hz);
    let nearby = goertzel(window, rate, expected_hz + 110.0);
    assert!(
        power > nearby * 15.0,
        "expected {expected_hz}Hz tone: power={power}, nearby={nearby}"
    );
}

fn goertzel(samples: &[i16], rate: u32, frequency: f64) -> f64 {
    let coefficient = 2.0 * (2.0 * std::f64::consts::PI * frequency / f64::from(rate)).cos();
    let (mut previous, mut previous2) = (0.0, 0.0);
    for sample in samples {
        let current = f64::from(*sample) + coefficient * previous - previous2;
        previous2 = previous;
        previous = current;
    }
    previous * previous + previous2 * previous2 - coefficient * previous * previous2
}

fn assert_summary_gap_is_silent(samples: &[i16], start_ms: u64, end_ms: u64) {
    // Leave a small edge tolerance for timestamp/frame quantization and verify the interior.
    let begin = (start_ms.saturating_add(5) as usize) * 48;
    let end = (end_ms.saturating_sub(5) as usize) * 48;
    assert!(
        begin < end && end <= samples.len(),
        "gap is inside saved timeline"
    );
    let peak = samples[begin..end]
        .iter()
        .map(|sample| sample.unsigned_abs())
        .max()
        .unwrap();
    assert!(peak < 750, "remote silent gap contained sample peak {peak}");
}

fn assert_mix(you: &[i16], remote: &[i16], playback: &[i16]) {
    for ((you, remote), mixed) in you.iter().zip(remote).zip(playback) {
        let expected = ((*you as i32 + *remote as i32) / 2) as i16;
        assert_eq!(*mixed, expected, "playback is synchronized average mix");
    }
}
