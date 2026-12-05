//! Offline mono capture processing for the microphone test.
//!
//! This deliberately mirrors the production order: device-rate capture is resampled to the
//! model rate, processed in complete DeepFilterNet hops, then resampled back to the device
//! rate. Unlike a live route, the finite capture is padded and flushed, and the known pipeline
//! latency is removed before returning it to the caller.

use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

use audio_dsp::StreamingResampler;
use audio_protocol::{ChannelCount, DenoiseSettings, SampleRateHz};
use denoise_core::NoiseReducer;
use denoise_dfn::DfnNoiseReducer;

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
    let mono = ChannelCount::new(1).map_err(|error| error.to_string())?;
    let input_chunk_frames = device_rate.get().div_ceil(100) as usize;
    let mut input_resampler = StreamingResampler::new(
        device_rate,
        descriptor.sample_rate_hz,
        mono,
        input_chunk_frames,
    )
    .map_err(|error| error.to_string())?;
    let mut output_resampler =
        StreamingResampler::new(descriptor.sample_rate_hz, device_rate, mono, hop)
            .map_err(|error| error.to_string())?;

    // Complete the last input-resampler block, then add only the model/resampler state that can
    // still contain capture audio. This is deliberately derived from the real graph latencies,
    // not a heuristic number of seconds of extra model inference.
    let model_tail = input_resampler
        .output_delay_frames()
        .checked_add(descriptor.algorithmic_latency_samples)
        .and_then(|frames| frames.checked_add(hop))
        .and_then(|frames| frames.checked_add(hop))
        .ok_or_else(|| "microphone test padding overflowed".to_owned())?;
    let tail = scaled_frames(
        model_tail,
        descriptor.sample_rate_hz.get(),
        device_rate.get(),
    )?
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
            .checked_add(descriptor.algorithmic_latency_samples)
            .ok_or_else(|| "microphone test delay overflowed".to_owned())?,
        descriptor.sample_rate_hz.get(),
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
        reducer
            .process_planar(&model_frame, &mut model_output)
            .map_err(|error| error.to_string())?;
        validate_samples(&model_output)?;
        append_resampled(
            &mut output_resampler,
            &model_output,
            &mut rendered,
            cancelled,
        )?;
    }

    // Flush only enough model hops to cover the native samples still missing, plus one complete
    // output-resampler block. This handles partial model hops without an arbitrary long tail.
    let missing_output = required_output.saturating_sub(rendered.len());
    let maximum_flush_frames = scaled_frames(
        missing_output,
        device_rate.get(),
        descriptor.sample_rate_hz.get(),
    )?
    .checked_add(hop)
    .and_then(|frames| frames.checked_add(hop))
    .and_then(|frames| frames.checked_div(hop))
    .and_then(|hops| hops.checked_add(4))
    .ok_or_else(|| "microphone test flush bound overflowed".to_owned())?;
    let silence = vec![0.0; hop];
    for _ in 0..maximum_flush_frames {
        if rendered.len() >= required_output {
            break;
        }
        ensure_active(cancelled)?;
        reducer
            .process_planar(&silence, &mut model_output)
            .map_err(|error| error.to_string())?;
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
}
