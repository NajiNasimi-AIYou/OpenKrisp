//! Offline mono capture processing for the microphone test.
//!
//! This deliberately mirrors the production order: device-rate capture is resampled to the
//! model rate, processed in complete DeepFilterNet hops, then resampled back to the device
//! rate. Unlike a live route, the finite capture is padded and flushed, and the known pipeline
//! latency is removed before returning it to the caller.

use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use audio_dsp::StreamingResampler;
use audio_protocol::{ChannelCount, DenoiseSettings, SampleRateHz};
use denoise_core::NoiseReducer;
use denoise_dfn::DfnNoiseReducer;

use crate::voxlock::VoxLockStage;

/// The isolation preview is deliberately conservative: it only runs on enough audible
/// microphone material to make the comparison useful, and never presents a processing error as
/// an absence of speech.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum IsolatedClipError {
    InsufficientAudio,
    ProcessingFailed,
}

const ISOLATION_RATE_HZ: u32 = 48_000;
const ISOLATION_HOP_FRAMES: usize = 480;
const MINIMUM_ISOLATION_SECONDS: usize = 2;
// -50 dBFS RMS. This is deliberately a full-clip energy check, not VAD: it makes no claim
// about whether a target speaker was present.
const MINIMUM_ISOLATION_RMS: f64 = 0.003_162_277_660_168_379_4;

/// Produces the microphone-test target-speaker-isolation preview.
///
/// The graph is intentionally the same as the live microphone path: device-rate PCM is
/// converted to 48 kHz, sent through VoxLock in one paced 10-ms hop at a time, optionally sent
/// through DeepFilterNet, and converted back to the device rate. Padding and trimming are kept
/// local to this finite graph; `original` is never changed.
pub(super) fn clean_isolated_clip(
    original: &[f32],
    rate: u32,
    model: &Path,
    settings: DenoiseSettings,
    stage: &mut VoxLockStage,
    cancelled: &AtomicBool,
) -> Result<Vec<f32>, IsolatedClipError> {
    ensure_active(cancelled).map_err(|_| IsolatedClipError::ProcessingFailed)?;
    let device_rate = valid_device_rate(rate).map_err(|_| IsolatedClipError::ProcessingFailed)?;
    validate_samples(original).map_err(|_| IsolatedClipError::ProcessingFailed)?;
    settings
        .validate()
        .map_err(|_| IsolatedClipError::ProcessingFailed)?;

    if !has_usable_isolation_audio(original, device_rate.get()) {
        return Err(IsolatedClipError::InsufficientAudio);
    }

    ensure_active(cancelled).map_err(|_| IsolatedClipError::ProcessingFailed)?;
    let model_rate =
        SampleRateHz::new(ISOLATION_RATE_HZ).map_err(|_| IsolatedClipError::ProcessingFailed)?;

    let mut reducer = if settings.enabled {
        let mut reducer = DfnNoiseReducer::load(model, settings)
            .map_err(|_| IsolatedClipError::ProcessingFailed)?;
        let descriptor = reducer.descriptor().clone();
        if descriptor.channels.get() != 1
            || descriptor.sample_rate_hz.get() != ISOLATION_RATE_HZ
            || hop_with_descriptor(&descriptor).map_err(|_| IsolatedClipError::ProcessingFailed)?
                != ISOLATION_HOP_FRAMES
        {
            return Err(IsolatedClipError::ProcessingFailed);
        }
        warm_reducer(&mut reducer, ISOLATION_HOP_FRAMES, cancelled)
            .map_err(|_| IsolatedClipError::ProcessingFailed)?;
        Some(reducer)
    } else {
        None
    };

    let dfn_latency = reducer.as_ref().map_or(0, |reducer| {
        reducer.descriptor().algorithmic_latency_samples
    });
    let mut pacer = IsolationPacer::new();
    render_finite_clip(
        original,
        device_rate,
        model_rate,
        ISOLATION_HOP_FRAMES,
        stage
            .latency_frames_48k()
            .checked_add(dfn_latency)
            .ok_or(IsolatedClipError::ProcessingFailed)?,
        cancelled,
        |model_frame, model_output| {
            process_isolation_hop(
                stage,
                reducer.as_mut(),
                model_frame,
                model_output,
                &mut pacer,
                cancelled,
            )
            .map_err(|_| "microphone test isolation processing failed".to_owned())
        },
    )
    .map_err(|_| IsolatedClipError::ProcessingFailed)
}

fn has_usable_isolation_audio(samples: &[f32], rate: u32) -> bool {
    let minimum_frames = usize::try_from(rate)
        .ok()
        .and_then(|rate| rate.checked_mul(MINIMUM_ISOLATION_SECONDS));
    if minimum_frames.is_none_or(|minimum| samples.len() < minimum) || samples.is_empty() {
        return false;
    }
    let energy = samples
        .iter()
        .map(|sample| f64::from(*sample) * f64::from(*sample))
        .sum::<f64>();
    (energy / samples.len() as f64).sqrt() > MINIMUM_ISOLATION_RMS
}

struct IsolationPacer {
    next_hop: Instant,
}

impl IsolationPacer {
    fn new() -> Self {
        Self {
            next_hop: Instant::now(),
        }
    }

    fn wait_for_next_hop(&mut self, cancelled: &AtomicBool) -> Result<(), IsolatedClipError> {
        // Check cancellation during the wait rather than sleeping an unbounded 10 ms interval.
        while let Some(remaining) = self.next_hop.checked_duration_since(Instant::now()) {
            ensure_active(cancelled).map_err(|_| IsolatedClipError::ProcessingFailed)?;
            thread::sleep(remaining.min(Duration::from_millis(1)));
        }
        ensure_active(cancelled).map_err(|_| IsolatedClipError::ProcessingFailed)?;
        Ok(())
    }

    fn finish_hop(&mut self) {
        // Schedule from completion, rather than an old deadline, so a slow helper never causes
        // an offline preview to issue a catch-up burst of isolation requests.
        self.next_hop = Instant::now() + Duration::from_millis(10);
    }
}

#[allow(clippy::too_many_arguments)]
fn process_isolation_hop(
    stage: &mut VoxLockStage,
    reducer: Option<&mut DfnNoiseReducer>,
    model_frame: &mut [f32],
    model_output: &mut [f32],
    pacer: &mut IsolationPacer,
    cancelled: &AtomicBool,
) -> Result<(), IsolatedClipError> {
    pacer.wait_for_next_hop(cancelled)?;
    stage
        .process_with_budget(model_frame, Duration::from_millis(250))
        .map_err(|_| IsolatedClipError::ProcessingFailed)?;
    pacer.finish_hop();
    ensure_active(cancelled).map_err(|_| IsolatedClipError::ProcessingFailed)?;
    if let Some(reducer) = reducer {
        reducer
            .process_planar(model_frame, model_output)
            .map_err(|_| IsolatedClipError::ProcessingFailed)?;
    } else {
        model_output.copy_from_slice(model_frame);
    }
    validate_samples(model_output).map_err(|_| IsolatedClipError::ProcessingFailed)?;
    Ok(())
}

/// Renders a finite mono graph with a fixed-rate, fixed-hop middle stage. Both microphone-test
/// variants use this one padding, flushing, and device-rate delay-trimming implementation.
fn render_finite_clip<F>(
    original: &[f32],
    device_rate: SampleRateHz,
    model_rate: SampleRateHz,
    hop: usize,
    middle_latency_frames: usize,
    cancelled: &AtomicBool,
    mut process_hop: F,
) -> Result<Vec<f32>, String>
where
    F: FnMut(&mut [f32], &mut [f32]) -> Result<(), String>,
{
    if hop == 0 {
        return Err("microphone test model hop size must be greater than zero".to_owned());
    }
    let mono = ChannelCount::new(1).map_err(|error| error.to_string())?;
    let input_chunk_frames = device_rate.get().div_ceil(100) as usize;
    let mut input_resampler =
        StreamingResampler::new(device_rate, model_rate, mono, input_chunk_frames)
            .map_err(|error| error.to_string())?;
    let mut output_resampler = StreamingResampler::new(model_rate, device_rate, mono, hop)
        .map_err(|error| error.to_string())?;
    let model_tail = input_resampler
        .output_delay_frames()
        .checked_add(middle_latency_frames)
        .and_then(|frames| frames.checked_add(hop))
        .and_then(|frames| frames.checked_add(hop))
        .ok_or_else(|| "microphone test padding overflowed".to_owned())?;
    let tail = scaled_frames(model_tail, model_rate.get(), device_rate.get())?
        .checked_add(input_chunk_frames)
        .ok_or_else(|| "microphone test padding overflowed".to_owned())?;
    let padded_len = original
        .len()
        .checked_add(tail)
        .ok_or_else(|| "microphone test capture is too large".to_owned())?;
    let mut padded = Vec::with_capacity(padded_len);
    padded.extend_from_slice(original);
    padded.resize(padded_len, 0.0);
    let model_input = resample_all(&mut input_resampler, &padded, cancelled)?;
    let total_delay = scaled_frames(
        input_resampler
            .output_delay_frames()
            .checked_add(middle_latency_frames)
            .ok_or_else(|| "microphone test delay overflowed".to_owned())?,
        model_rate.get(),
        device_rate.get(),
    )?
    .checked_add(output_resampler.output_delay_frames())
    .ok_or_else(|| "microphone test delay overflowed".to_owned())?;
    let required_output = total_delay
        .checked_add(original.len())
        .ok_or_else(|| "microphone test capture is too large".to_owned())?;
    let mut model_frame = vec![0.0; hop];
    let mut model_output = vec![0.0; hop];
    let mut rendered = Vec::with_capacity(required_output.saturating_add(tail));

    for input in model_input.chunks(hop) {
        ensure_active(cancelled)?;
        model_frame.fill(0.0);
        model_frame[..input.len()].copy_from_slice(input);
        process_hop(&mut model_frame, &mut model_output)?;
        validate_samples(&model_output)?;
        append_resampled(
            &mut output_resampler,
            &model_output,
            &mut rendered,
            cancelled,
        )?;
    }

    let missing_output = required_output.saturating_sub(rendered.len());
    let maximum_flush_hops = scaled_frames(missing_output, device_rate.get(), model_rate.get())?
        .checked_add(hop)
        .and_then(|frames| frames.checked_add(hop))
        .and_then(|frames| frames.checked_div(hop))
        .and_then(|hops| hops.checked_add(4))
        .ok_or_else(|| "microphone test flush bound overflowed".to_owned())?;
    for _ in 0..maximum_flush_hops {
        if rendered.len() >= required_output {
            break;
        }
        ensure_active(cancelled)?;
        model_frame.fill(0.0);
        process_hop(&mut model_frame, &mut model_output)?;
        validate_samples(&model_output)?;
        append_resampled(
            &mut output_resampler,
            &model_output,
            &mut rendered,
            cancelled,
        )?;
    }
    if rendered.len() < required_output {
        return Err("microphone test could not flush denoiser output".to_owned());
    }
    let end = total_delay
        .checked_add(original.len())
        .ok_or_else(|| "microphone test capture is too large".to_owned())?;
    let cleaned = rendered
        .get(total_delay..end)
        .ok_or_else(|| "microphone test output was shorter than expected".to_owned())?
        .to_vec();
    validate_samples(&cleaned)?;
    ensure_active(cancelled)?;
    Ok(cleaned)
}

/// Denoises a finite, mono device-rate capture while preserving its device rate and duration.
///
/// The model only accepts 48 kHz, fixed-size planar hops. Both sample-rate conversions and the
/// model introduce a known delay; zero padding drains their state and that delay is removed from
/// the returned clip. The caller owns channel mixing and playback after this function returns.
pub(super) fn clean_clip(
    original: &[f32],
    rate: u32,
    model: &Path,
    settings: DenoiseSettings,
    cancelled: &AtomicBool,
) -> Result<Vec<f32>, String> {
    ensure_active(cancelled)?;
    let device_rate = valid_device_rate(rate)?;
    validate_samples(original)?;
    settings.validate().map_err(|error| error.to_string())?;

    // The route treats disabled denoising as a transparent bypass. Do the same here rather than
    // needlessly loading the model (which also makes a disabled preview immediately cancellable).
    if !settings.enabled || original.is_empty() {
        return Ok(original.to_vec());
    }

    ensure_active(cancelled)?;
    let mut reducer = DfnNoiseReducer::load(model, settings).map_err(|error| error.to_string())?;
    let descriptor = reducer.descriptor().clone();
    if descriptor.channels.get() != 1 {
        return Err("microphone test requires a mono DeepFilterNet model".to_owned());
    }
    if descriptor.sample_rate_hz.get() != 48_000 {
        return Err(format!(
            "microphone test requires a 48000 Hz model, got {} Hz",
            descriptor.sample_rate_hz.get()
        ));
    }

    warm_reducer(
        &mut reducer,
        descriptor.frame_samples_per_channel,
        cancelled,
    )?;

    let hop = hop_with_descriptor(&descriptor)?;
    render_finite_clip(
        original,
        device_rate,
        descriptor.sample_rate_hz,
        hop,
        descriptor.algorithmic_latency_samples,
        cancelled,
        |model_frame, model_output| {
            reducer
                .process_planar(model_frame, model_output)
                .map(|_| ())
                .map_err(|error| error.to_string())
        },
    )
}

fn valid_device_rate(rate: u32) -> Result<SampleRateHz, String> {
    SampleRateHz::new(rate).map_err(|error| error.to_string())
}

fn hop_with_descriptor(descriptor: &denoise_core::NoiseReducerDescriptor) -> Result<usize, String> {
    if descriptor.frame_samples_per_channel == 0 {
        Err("model hop size must be greater than zero".to_owned())
    } else {
        Ok(descriptor.frame_samples_per_channel)
    }
}

fn validate_samples(samples: &[f32]) -> Result<(), String> {
    if samples.iter().any(|sample| !sample.is_finite()) {
        return Err("microphone test samples must be finite".to_owned());
    }
    Ok(())
}

fn ensure_active(cancelled: &AtomicBool) -> Result<(), String> {
    if cancelled.load(Ordering::Acquire) {
        Err("microphone test was cancelled".to_owned())
    } else {
        Ok(())
    }
}

fn warm_reducer(
    reducer: &mut DfnNoiseReducer,
    hop: usize,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let warmup: Vec<f32> = (0..hop)
        .map(|index| {
            if index.is_multiple_of(2) {
                0.001
            } else {
                -0.001
            }
        })
        .collect();
    let mut output = vec![0.0; hop];
    for _ in 0..3 {
        ensure_active(cancelled)?;
        reducer
            .process_planar(&warmup, &mut output)
            .map_err(|error| error.to_string())?;
    }
    ensure_active(cancelled)?;
    reducer.reset().map_err(|error| error.to_string())
}

fn resample_all(
    resampler: &mut StreamingResampler,
    input: &[f32],
    cancelled: &AtomicBool,
) -> Result<Vec<f32>, String> {
    let mut output = Vec::new();
    let mut scratch = vec![0.0; resampler.output_frames_max()];
    let mut offset = 0;
    while offset < input.len() || resampler.pending_output_frames() > 0 {
        ensure_active(cancelled)?;
        let progress = resampler
            .process(&input[offset..], &mut scratch)
            .map_err(|error| error.to_string())?;
        if progress.input_frames_consumed == 0 && progress.output_frames_written == 0 {
            return Err("microphone test input resampler stalled".to_owned());
        }
        offset += progress.input_frames_consumed;
        output.extend_from_slice(&scratch[..progress.output_frames_written]);
    }
    Ok(output)
}

fn append_resampled(
    resampler: &mut StreamingResampler,
    input: &[f32],
    output: &mut Vec<f32>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let mut scratch = vec![0.0; resampler.output_frames_max()];
    let mut offset = 0;
    while offset < input.len() || resampler.pending_output_frames() > 0 {
        ensure_active(cancelled)?;
        let progress = resampler
            .process(&input[offset..], &mut scratch)
            .map_err(|error| error.to_string())?;
        if progress.input_frames_consumed == 0 && progress.output_frames_written == 0 {
            return Err("microphone test output resampler stalled".to_owned());
        }
        offset += progress.input_frames_consumed;
        output.extend_from_slice(&scratch[..progress.output_frames_written]);
    }
    Ok(())
}

fn scaled_frames(
    frames: usize,
    source_rate_hz: u32,
    destination_rate_hz: u32,
) -> Result<usize, String> {
    let numerator = u128::try_from(frames)
        .map_err(|_| "microphone test delay overflowed".to_owned())?
        .checked_mul(u128::from(destination_rate_hz))
        .ok_or_else(|| "microphone test delay overflowed".to_owned())?;
    let rounded = numerator
        .checked_add(u128::from(source_rate_hz / 2))
        .ok_or_else(|| "microphone test delay overflowed".to_owned())?
        / u128::from(source_rate_hz);
    usize::try_from(rounded).map_err(|_| "microphone test delay overflowed".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use denoise_dfn::default_model_path;
    use std::{
        collections::VecDeque,
        fs::{self, File},
        io::Write,
    };

    fn delayed_copy_renderer(
        delay: usize,
    ) -> impl FnMut(&mut [f32], &mut [f32]) -> Result<(), String> {
        let mut pending = VecDeque::from(vec![0.0; delay]);
        move |input, output| {
            for (source, destination) in input.iter().zip(output.iter_mut()) {
                pending.push_back(*source);
                *destination = pending.pop_front().expect("delay queue is never empty");
            }
            Ok(())
        }
    }

    #[test]
    fn rejects_invalid_rate_and_non_finite_capture() {
        let cancelled = AtomicBool::new(false);
        let model = Path::new("not-needed-for-validation");
        assert!(clean_clip(&[0.0], 0, model, DenoiseSettings::default(), &cancelled).is_err());
        assert!(
            clean_clip(
                &[f32::NAN],
                48_000,
                model,
                DenoiseSettings::default(),
                &cancelled
            )
            .is_err()
        );
    }

    #[test]
    fn cancellation_prevents_model_loading() {
        let cancelled = AtomicBool::new(true);
        let error = clean_clip(
            &[0.0; 480],
            48_000,
            Path::new("does-not-exist"),
            DenoiseSettings::default(),
            &cancelled,
        )
        .expect_err("cancelled clip must not load a model");
        assert!(error.contains("cancelled"));
    }

    #[test]
    fn disabled_denoising_is_an_exact_bypass() {
        let cancelled = AtomicBool::new(false);
        let original = vec![-0.75, -0.1, 0.0, 0.25, 0.91];
        let settings = DenoiseSettings {
            enabled: false,
            ..DenoiseSettings::default()
        };
        assert_eq!(
            clean_clip(
                &original,
                44_100,
                Path::new("not-needed"),
                settings,
                &cancelled
            )
            .expect("disabled bypass"),
            original
        );
    }

    #[test]
    fn pinned_model_is_deterministic_and_returns_delay_aligned_partial_capture() {
        let cancelled = AtomicBool::new(false);
        let original: Vec<f32> = (0..1_237)
            .map(|index| {
                ((index as f32 * 0.071).sin() * 0.23) + ((index % 17) as f32 - 8.0) * 0.002
            })
            .collect();
        let first = clean_clip(
            &original,
            44_100,
            &default_model_path(),
            DenoiseSettings::default(),
            &cancelled,
        )
        .expect("pinned model processes partial capture");
        let second = clean_clip(
            &original,
            44_100,
            &default_model_path(),
            DenoiseSettings::default(),
            &cancelled,
        )
        .expect("pinned model repeat processes partial capture");
        assert_eq!(first.len(), original.len());
        assert!(first.iter().all(|sample| sample.is_finite()));
        assert!(
            first
                .iter()
                .zip(&second)
                .all(|(a, b)| (a - b).abs() < 1.0e-6)
        );
        // The first retained sample belongs to the capture, not model/resampler start-up silence.
        assert!(first[..64].iter().any(|sample| sample.abs() > 1.0e-5));
    }

    #[test]
    fn trims_the_pinned_models_known_algorithmic_delay_at_native_model_rate() {
        let cancelled = AtomicBool::new(false);
        let original: Vec<f32> = (0..731)
            .map(|index| ((index as f32 * 0.043).sin() * 0.31) + (index % 7) as f32 * 0.001)
            .collect();
        let settings = DenoiseSettings::default();
        let cleaned = clean_clip(
            &original,
            48_000,
            &default_model_path(),
            settings.clone(),
            &cancelled,
        )
        .expect("native-rate clip processes");

        // This reference intentionally bypasses `clean_clip`: it captures the raw model stream
        // and removes the manifest's documented 480-sample algorithmic delay itself. At 48 kHz
        // both audio-dsp resamplers are passthrough, so it detects an off-by-hop trim directly.
        let mut reducer = DfnNoiseReducer::load(default_model_path(), settings).expect("model");
        warm_reducer(&mut reducer, 480, &cancelled).expect("warm model");
        let mut padded = original.clone();
        padded.resize(((original.len() + 480).div_ceil(480) + 2) * 480, 0.0);
        let mut frame = vec![0.0; 480];
        let mut output = vec![0.0; 480];
        let mut raw = Vec::new();
        for chunk in padded.chunks(480) {
            frame.fill(0.0);
            frame[..chunk.len()].copy_from_slice(chunk);
            reducer
                .process_planar(&frame, &mut output)
                .expect("reference model frame");
            raw.extend_from_slice(&output);
        }
        let expected = &raw[480..480 + original.len()];
        assert!(
            cleaned
                .iter()
                .zip(expected)
                .all(|(actual, expected)| (actual - expected).abs() < 1.0e-6),
            "native clip must remove exactly the model's documented algorithmic delay"
        );
    }

    #[test]
    fn shared_renderer_trims_terminal_marker_at_48khz_and_preserves_the_input() {
        const DELAY: usize = 37;
        let cancelled = AtomicBool::new(false);
        let mut original = vec![0.0; 1_003]; // Includes a partial terminal 10-ms hop.
        original[0] = 0.2;
        let terminal = original.len() - 1;
        original[terminal] = 0.875;
        let before = original.clone();
        let rate = SampleRateHz::new(48_000).expect("valid rate");
        let rendered = render_finite_clip(
            &original,
            rate,
            rate,
            ISOLATION_HOP_FRAMES,
            DELAY,
            &cancelled,
            delayed_copy_renderer(DELAY),
        )
        .expect("render terminal marker");
        assert_eq!(
            rendered, original,
            "must remove the exact declared middle delay"
        );
        assert_eq!(original, before, "renderer must not mutate the capture");
    }

    #[test]
    fn shared_renderer_keeps_a_44100hz_terminal_marker_after_delay_trim() {
        const DELAY: usize = 37;
        let cancelled = AtomicBool::new(false);
        let mut original = vec![0.0; 1_003];
        let terminal = original.len() - 1;
        original[terminal] = 0.875;
        let rendered = render_finite_clip(
            &original,
            SampleRateHz::new(44_100).expect("valid device rate"),
            SampleRateHz::new(48_000).expect("valid model rate"),
            ISOLATION_HOP_FRAMES,
            DELAY,
            &cancelled,
            delayed_copy_renderer(DELAY),
        )
        .expect("resampled terminal marker");
        assert_eq!(rendered.len(), original.len());
        assert!(rendered.iter().all(|sample| sample.is_finite()));
        assert!(
            rendered[rendered.len().saturating_sub(16)..]
                .iter()
                .any(|sample| sample.abs() > 0.01),
            "the terminal marker must survive SRC and exact graph-delay trimming"
        );
    }

    /// File-backed release check for the complete isolated microphone-test graph. Input and
    /// output are mono f32le PCM at 48 kHz; the input may end in a partial 10-ms hop.
    #[test]
    #[ignore = "requires explicit VoxLock model/reference configuration and benchmark files"]
    fn benchmark_mic_test_voice_preview() {
        let input_path = std::env::var_os("OPENKRISP_VOXLOCK_BENCH_INPUT")
            .expect("OPENKRISP_VOXLOCK_BENCH_INPUT");
        let output_path = std::env::var_os("OPENKRISP_VOXLOCK_BENCH_OUTPUT")
            .expect("OPENKRISP_VOXLOCK_BENCH_OUTPUT");
        let bytes = fs::read(input_path).expect("read benchmark input");
        assert_eq!(bytes.len() % size_of::<f32>(), 0, "input must be f32le PCM");
        let original: Vec<f32> = bytes
            .as_chunks::<{ size_of::<f32>() }>()
            .0
            .iter()
            .map(|bytes| f32::from_le_bytes(*bytes))
            .collect();
        assert!(
            original.len() >= ISOLATION_RATE_HZ as usize * MINIMUM_ISOLATION_SECONDS,
            "benchmark input must satisfy the isolation preview's two-second minimum"
        );
        let original_before = original.clone();
        let cancelled = AtomicBool::new(false);
        let mut stage = VoxLockStage::start_cancellable(&cancelled).expect("start VoxLock");
        let cleaned = clean_isolated_clip(
            &original,
            ISOLATION_RATE_HZ,
            &default_model_path(),
            DenoiseSettings::default(),
            &mut stage,
            &cancelled,
        )
        .expect("render isolated preview");
        assert_eq!(
            cleaned.len(),
            original.len(),
            "preview duration must be preserved"
        );
        assert!(cleaned.iter().all(|sample| sample.is_finite()));
        assert_eq!(
            original, original_before,
            "preview must not mutate the capture"
        );
        write_f32le(&output_path, &cleaned);

        if let Some(normal_output_path) = std::env::var_os("OPENKRISP_MIC_TEST_NORMAL_OUTPUT") {
            let normal = clean_clip(
                &original,
                ISOLATION_RATE_HZ,
                &default_model_path(),
                DenoiseSettings::default(),
                &cancelled,
            )
            .expect("render same-sample normal DFN preview");
            assert_eq!(normal.len(), original.len());
            assert!(normal.iter().all(|sample| sample.is_finite()));
            write_f32le(normal_output_path, &normal);
        }
    }

    fn write_f32le(path: impl AsRef<std::path::Path>, samples: &[f32]) {
        let mut output = File::create(path).expect("create benchmark output");
        for sample in samples {
            output
                .write_all(&sample.to_le_bytes())
                .expect("write benchmark sample");
        }
        output.flush().expect("flush benchmark output");
    }
}
