//! Native, bounded audio I/O used exclusively by the microphone test flow.
//!
//! The callbacks own their SPSC endpoint and only touch preallocated scratch
//! buffers and atomics. UI/controller code observes progress from atomics and
//! never needs to lock or route live audio.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use audio_cpal::{CpalHost, CpalStream, DeviceSelection, NegotiationPreferences, StreamIssueStore};
use audio_protocol::{ChannelCount, DeviceId, DeviceKind, SampleRateHz};

use crate::transport::{AudioRingConsumer, bounded_audio_ring};

const MAX_CAPTURE_SECONDS: u32 = 8;
const STARTUP_STARVATION_DEADLINE: Duration = Duration::from_secs(2);
const CALLBACK_FRAMES: usize = 2_048;
const MIN_DEVICE_RATE_HZ: u32 = 8_000;
const MAX_DEVICE_RATE_HZ: u32 = 192_000;

/// A short-lived bounded native microphone capture.
pub(super) struct Capture {
    stream: Option<CpalStream>,
    issues: Option<StreamIssueStore>,
    consumer: Option<AudioRingConsumer>,
    sample_rate: u32,
    captured_frames: Arc<AtomicU64>,
    complete: Arc<AtomicBool>,
    started: Instant,
    last_callback_ms: Arc<AtomicU64>,
    #[cfg(test)]
    fixture_samples: Option<Vec<f32>>,
}

impl Capture {
    pub(super) fn start(input_id: &str) -> Result<Self, String> {
        #[cfg(test)]
        if input_id == "__mic_test_fixture_input__" {
            let sample_rate = 48_000;
            let samples = vec![0.25_f32; 480];
            return Ok(Self {
                stream: None,
                issues: None,
                consumer: None,
                sample_rate,
                captured_frames: Arc::new(AtomicU64::new(samples.len() as u64)),
                complete: Arc::new(AtomicBool::new(true)),
                started: Instant::now(),
                last_callback_ms: Arc::new(AtomicU64::new(0)),
                fixture_samples: Some(samples),
            });
        }
        let input_id = exact_physical_id(input_id)?;
        let host = CpalHost::new_default();
        validate_physical_endpoint(&host, &input_id, true)?;
        let device = host
            .resolve_input(&DeviceSelection::Id(input_id))
            .map_err(render_error)?;
        let preferences = NegotiationPreferences::new(
            SampleRateHz::new(48_000).map_err(|_| "invalid preferred sample rate".to_owned())?,
            ChannelCount::new(1).map_err(|_| "invalid mono channel count".to_owned())?,
        );
        let config = device.negotiate_input(preferences).map_err(render_error)?;
        let sample_rate = config.protocol().sample_rate_hz.get();
        validate_device_rate(sample_rate)?;
        let channels = config.protocol().channels.as_usize();
        let capacity_frames = capture_capacity_frames(sample_rate)?;
        let mono = ChannelCount::new(1).map_err(|_| "invalid mono channel count".to_owned())?;
        let (mut producer, consumer) = bounded_audio_ring(capacity_frames, mono)
            .map_err(|error| format!("microphone capture setup failed: {error}"))?;
        let issues = StreamIssueStore::default();
        let callback_issues = issues.clone();
        let captured_frames = Arc::new(AtomicU64::new(0));
        let callback_captured_frames = captured_frames.clone();
        let complete = Arc::new(AtomicBool::new(false));
        let callback_complete = complete.clone();
        let started = Instant::now();
        let callback_started = started;
        let last_callback_ms = Arc::new(AtomicU64::new(0));
        let callback_last_callback_ms = last_callback_ms.clone();
        // This is allocated before the stream starts. CPAL's adapter bounds every delivered
        // callback chunk to CALLBACK_FRAMES, so no callback-time growth is needed.
        let mut mono_scratch = vec![0.0_f32; CALLBACK_FRAMES];
        let stream = device
            .build_input_stream(
                &config,
                move |samples| {
                    callback_last_callback_ms.store(
                        callback_started.elapsed().as_millis() as u64,
                        Ordering::Release,
                    );
                    if callback_complete.load(Ordering::Acquire) {
                        return;
                    }
                    let frames = samples.len() / channels;
                    if frames > mono_scratch.len() || samples.len() % channels != 0 {
                        callback_issues.record_callback_violation();
                        callback_complete.store(true, Ordering::Release);
                        return;
                    }
                    downmix_mono(samples, channels, &mut mono_scratch[..frames]);
                    match producer.write(&mono_scratch[..frames]) {
                        Ok(report) => {
                            callback_captured_frames
                                .fetch_add(report.written_frames as u64, Ordering::Release);
                            if report.dropped_frames > 0
                                || report.written_frames < frames
                                || producer.capacity_frames()
                                    == callback_captured_frames.load(Ordering::Acquire) as usize
                            {
                                callback_complete.store(true, Ordering::Release);
                            }
                        }
                        Err(_) => {
                            callback_issues.record_callback_violation();
                            callback_complete.store(true, Ordering::Release);
                        }
                    }
                },
                issues.clone(),
            )
            .map_err(render_error)?;
        stream.play().map_err(render_error)?;
        Ok(Self {
            stream: Some(stream),
            issues: Some(issues),
            consumer: Some(consumer),
            sample_rate,
            captured_frames,
            complete,
            started,
            last_callback_ms,
            #[cfg(test)]
            fixture_samples: None,
        })
    }

    pub(super) fn duration_ms(&self) -> u32 {
        frames_to_ms(
            self.captured_frames.load(Ordering::Acquire),
            self.sample_rate,
        )
    }

    pub(super) fn complete(&self) -> bool {
        self.complete.load(Ordering::Acquire)
    }

    pub(super) fn check(&self) -> Result<(), String> {
        #[cfg(test)]
        if self.fixture_samples.is_some() {
            return Ok(());
        }
        check_issues(
            self.issues.as_ref().expect("native capture issues"),
            "microphone capture",
        )?;
        let elapsed = self.started.elapsed();
        let callbacks = self
            .stream
            .as_ref()
            .expect("native capture stream")
            .callback_metrics()
            .callbacks;
        let last_callback = Duration::from_millis(self.last_callback_ms.load(Ordering::Acquire));
        if elapsed >= STARTUP_STARVATION_DEADLINE
            && (callbacks == 0
                || elapsed.saturating_sub(last_callback) >= STARTUP_STARVATION_DEADLINE)
        {
            return Err("microphone capture audio callback stalled for 2 seconds".to_owned());
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<(Vec<f32>, u32), String> {
        #[cfg(test)]
        if let Some(samples) = self.fixture_samples.take() {
            return Ok((samples, self.sample_rate));
        }
        self.stream
            .as_mut()
            .expect("native capture stream")
            .pause()
            .map_err(render_error)?;
        self.check()?;
        let frames = usize::try_from(self.captured_frames.load(Ordering::Acquire))
            .map_err(|_| "microphone capture length overflowed".to_owned())?;
        let mut samples = vec![0.0_f32; frames];
        let report = self
            .consumer
            .as_mut()
            .expect("native capture consumer")
            .read(&mut samples)
            .map_err(|error| format!("microphone capture read failed: {error}"))?;
        samples.truncate(report.read_frames);
        Ok((samples, self.sample_rate))
    }
}

/// A short-lived native playback stream for original or denoised test PCM.
pub(super) struct Playback {
    stream: Option<CpalStream>,
    issues: Option<StreamIssueStore>,
    position_frames: Arc<AtomicU64>,
    complete: Arc<AtomicBool>,
    cleaned_selected: Arc<AtomicBool>,
    sample_rate: u32,
    started: Instant,
    last_callback_ms: Arc<AtomicU64>,
    #[cfg(test)]
    fixture: bool,
}

impl Playback {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn start(
        output_id: &str,
        original: Arc<[f32]>,
        cleaned: Arc<[f32]>,
        rate: u32,
        cleaned_selected: bool,
        position_ms: u32,
    ) -> Result<Self, String> {
        if rate == 0 {
            return Err("playback sample rate must be non-zero".to_owned());
        }
        #[cfg(test)]
        if output_id == "__mic_test_fixture_output__" {
            let frames = u64::from(position_ms).saturating_mul(u64::from(rate)) / 1_000;
            return Ok(Self {
                stream: None,
                issues: None,
                position_frames: Arc::new(AtomicU64::new(frames)),
                complete: Arc::new(AtomicBool::new(false)),
                cleaned_selected: Arc::new(AtomicBool::new(cleaned_selected)),
                sample_rate: rate,
                started: Instant::now(),
                last_callback_ms: Arc::new(AtomicU64::new(0)),
                fixture: true,
            });
        }
        let output_id = exact_physical_id(output_id)?;
        let host = CpalHost::new_default();
        validate_physical_endpoint(&host, &output_id, false)?;
        let device = host
            .resolve_output(&DeviceSelection::Id(output_id))
            .map_err(render_error)?;
        let preferences = NegotiationPreferences::new(
            SampleRateHz::new(rate).map_err(|_| "invalid playback sample rate".to_owned())?,
            ChannelCount::new(2).map_err(|_| "invalid stereo channel count".to_owned())?,
        );
        let config = device.negotiate_output(preferences).map_err(render_error)?;
        let output_rate = config.protocol().sample_rate_hz.get();
        validate_device_rate(output_rate)?;
        let output_channels = config.protocol().channels.as_usize();
        let start_frame = u64::from(position_ms)
            .saturating_mul(u64::from(rate))
            .checked_div(1_000)
            .unwrap_or(u64::MAX);
        let position_frames = Arc::new(AtomicU64::new(start_frame));
        let callback_position = position_frames.clone();
        let complete = Arc::new(AtomicBool::new(false));
        let callback_complete = complete.clone();
        let selected = Arc::new(AtomicBool::new(cleaned_selected));
        let callback_selected = selected.clone();
        let issues = StreamIssueStore::default();
        let callback_issues = issues.clone();
        let started = Instant::now();
        let callback_started = started;
        let last_callback_ms = Arc::new(AtomicU64::new(0));
        let callback_last_callback_ms = last_callback_ms.clone();
        let mut phase = start_frame as f64;
        let step = f64::from(rate) / f64::from(output_rate);
        let stream = device
            .build_output_stream(
                &config,
                move |output| {
                    callback_last_callback_ms.store(
                        callback_started.elapsed().as_millis() as u64,
                        Ordering::Release,
                    );
                    if output.len() % output_channels != 0 {
                        callback_issues.record_callback_violation();
                        output.fill(0.0);
                        callback_complete.store(true, Ordering::Release);
                        return;
                    }
                    let source = if callback_selected.load(Ordering::Acquire) {
                        &cleaned
                    } else {
                        &original
                    };
                    render_resampled_mono(
                        output,
                        output_channels,
                        source,
                        &mut phase,
                        step,
                        &callback_position,
                        &callback_complete,
                    );
                },
                issues.clone(),
            )
            .map_err(render_error)?;
        stream.play().map_err(render_error)?;
        Ok(Self {
            stream: Some(stream),
            issues: Some(issues),
            position_frames,
            complete,
            cleaned_selected: selected,
            sample_rate: rate,
            started,
            last_callback_ms,
            #[cfg(test)]
            fixture: false,
        })
    }

    pub(super) fn position_ms(&self) -> u32 {
        frames_to_ms(
            self.position_frames.load(Ordering::Acquire),
            self.sample_rate,
        )
    }

    pub(super) fn complete(&self) -> bool {
        #[cfg(test)]
        if self.fixture {
            return false;
        }
        self.complete.load(Ordering::Acquire)
    }

    pub(super) fn select(&self, cleaned: bool) {
        // Source selection intentionally does not alter the resampling cursor or gain.
        self.cleaned_selected.store(cleaned, Ordering::Release);
    }

    pub(super) fn check(&self) -> Result<(), String> {
        #[cfg(test)]
        if self.fixture {
            return Ok(());
        }
        check_issues(
            self.issues.as_ref().expect("native playback issues"),
            "microphone test playback",
        )?;
        let elapsed = self.started.elapsed();
        let callbacks = self
            .stream
            .as_ref()
            .expect("native playback stream")
            .callback_metrics()
            .callbacks;
        let last_callback = Duration::from_millis(self.last_callback_ms.load(Ordering::Acquire));
        if !self.complete()
            && elapsed >= STARTUP_STARVATION_DEADLINE
            && (callbacks == 0
                || elapsed.saturating_sub(last_callback) >= STARTUP_STARVATION_DEADLINE)
        {
            return Err("microphone test playback callback stalled for 2 seconds".to_owned());
        }
        Ok(())
    }
}

fn exact_physical_id(value: &str) -> Result<DeviceId, String> {
    DeviceId::new(value.to_owned()).map_err(|_| "audio device identifier is invalid".to_owned())
}

fn validate_physical_endpoint(host: &CpalHost, id: &DeviceId, input: bool) -> Result<(), String> {
    if matches!(
        id.as_str(),
        "pipewire:input_default" | "pipewire:output_default" | "default"
    ) {
        return Err(
            "choose a specific physical audio device, not a dynamic default alias".to_owned(),
        );
    }
    let inventory = host.inventory().map_err(render_error)?;
    let matches = inventory
        .devices
        .iter()
        .filter(|device| device.id == *id)
        .collect::<Vec<_>>();
    let Some(device) = matches.first() else {
        return Err("selected audio device is unavailable".to_owned());
    };
    if matches.len() != 1
        || device.kind != DeviceKind::Physical
        || (input && !device.supports_input)
        || (!input && !device.supports_output)
    {
        return Err("selected device is not an eligible physical audio endpoint".to_owned());
    }
    Ok(())
}

fn check_issues(issues: &StreamIssueStore, operation: &str) -> Result<(), String> {
    let snapshot = issues.snapshot();
    if snapshot.terminal > 0 {
        return Err(format!(
            "{operation} stopped after a terminal stream fault: {:?}",
            snapshot.last_terminal_kind
        ));
    }
    if snapshot.callback_violations > 0 {
        return Err(format!("{operation} received malformed callback audio"));
    }
    Ok(())
}

fn downmix_mono(input: &[f32], channels: usize, output: &mut [f32]) {
    for (frame, mono) in input.chunks_exact(channels).zip(output) {
        *mono = frame.iter().copied().sum::<f32>() / channels as f32;
    }
}

fn render_resampled_mono(
    output: &mut [f32],
    channels: usize,
    source: &[f32],
    phase: &mut f64,
    step: f64,
    position: &AtomicU64,
    complete: &AtomicBool,
) {
    for frame in output.chunks_exact_mut(channels) {
        let index = *phase as usize;
        if index >= source.len() {
            frame.fill(0.0);
            complete.store(true, Ordering::Release);
        } else {
            let next = source.get(index + 1).copied().unwrap_or(source[index]);
            let fraction = (*phase - index as f64) as f32;
            let sample = source[index] + (next - source[index]) * fraction;
            frame.fill(sample);
            *phase += step;
            if *phase >= source.len() as f64 {
                complete.store(true, Ordering::Release);
            }
        }
    }
    position.store((*phase).floor() as u64, Ordering::Release);
}

fn frames_to_ms(frames: u64, rate: u32) -> u32 {
    let milliseconds = frames.saturating_mul(1_000) / u64::from(rate);
    milliseconds.min(u64::from(u32::MAX)) as u32
}

fn validate_device_rate(rate: u32) -> Result<(), String> {
    if !(MIN_DEVICE_RATE_HZ..=MAX_DEVICE_RATE_HZ).contains(&rate) {
        return Err(format!(
            "microphone test sample rate must be between {MIN_DEVICE_RATE_HZ} and {MAX_DEVICE_RATE_HZ} Hz"
        ));
    }
    Ok(())
}

fn capture_capacity_frames(rate: u32) -> Result<usize, String> {
    usize::try_from(rate)
        .ok()
        .and_then(|rate| rate.checked_mul(MAX_CAPTURE_SECONDS as usize))
        .ok_or_else(|| "microphone capture capacity overflowed".to_owned())
}

fn render_error(error: impl std::fmt::Display) -> String {
    error.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downmixes_each_native_frame_without_cross_frame_bleed() {
        let mut mono = [0.0; 3];
        downmix_mono(&[1.0, 3.0, -1.0, 1.0, 0.25, 0.75], 2, &mut mono);
        assert_eq!(mono, [2.0, 0.0, 0.5]);
    }

    #[test]
    fn capture_capacity_is_fixed_to_eight_seconds_and_rate_is_bounded() {
        assert_eq!(capture_capacity_frames(48_000), Ok(384_000));
        assert_eq!(capture_capacity_frames(192_000), Ok(1_536_000));
        assert!(validate_device_rate(7_999).is_err());
        assert!(validate_device_rate(192_001).is_err());
    }

    #[test]
    fn playback_resampling_duplicates_to_all_output_channels_and_keeps_cursor() {
        let position = AtomicU64::new(0);
        let complete = AtomicBool::new(false);
        let mut phase = 0.0;
        let mut output = [0.0; 6];
        render_resampled_mono(
            &mut output,
            3,
            &[0.0, 1.0, 0.0],
            &mut phase,
            0.5,
            &position,
            &complete,
        );
        assert_eq!(output, [0.0, 0.0, 0.0, 0.5, 0.5, 0.5]);
        assert_eq!(position.load(Ordering::Acquire), 1);
        assert!(!complete.load(Ordering::Acquire));
    }

    #[test]
    fn playback_marks_completion_and_silences_after_source_end() {
        let position = AtomicU64::new(1);
        let complete = AtomicBool::new(false);
        let mut phase = 1.0;
        let mut output = [9.0; 4];
        render_resampled_mono(
            &mut output,
            2,
            &[0.25],
            &mut phase,
            1.0,
            &position,
            &complete,
        );
        assert_eq!(output, [0.0; 4]);
        assert!(complete.load(Ordering::Acquire));
    }

    #[test]
    fn playback_marks_completion_when_final_frame_lands_on_callback_boundary() {
        let position = AtomicU64::new(0);
        let complete = AtomicBool::new(false);
        let mut phase = 0.0;
        let mut output = [0.0; 2];
        render_resampled_mono(
            &mut output,
            2,
            &[0.75],
            &mut phase,
            1.0,
            &position,
            &complete,
        );
        assert_eq!(output, [0.75, 0.75]);
        assert!(complete.load(Ordering::Acquire));
    }
}
