//! Opt-in, device-free production-graph benchmark for the VoxLock stage.
//!
//! The external benchmark script supplies held-out mono 48 kHz f32LE PCM through
//! `OPENKRISP_VOXLOCK_BENCH_INPUT` and evaluates the f32LE file written to
//! `OPENKRISP_VOXLOCK_BENCH_OUTPUT`. The output retains the graph's leading
//! fixed delay and has the same sample count as the input; the benchmark script
//! uses the reported latency to align its held-out quality score.

use std::{
    env, fs,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};

use super::graph::percentile;
use super::*;
use crate::bounded_audio_ring;
use audio_protocol::{ChannelCount, SampleFormat, SampleRateHz};
use denoise_dfn::{DfnNoiseReducer, default_model_path};

const RATE: usize = 48_000;
const MODEL_FRAME: usize = 480;
const RING_CAPACITY_FRAMES: usize = 9_600;
const STARTUP_FRAMES: usize = 100;
const DEVICE_CADENCE: Duration = Duration::from_millis(10);
const FINAL_SCHEDULER_WINDOW: Duration = Duration::from_micros(500);
const PACED_DEVICE_BUFFER_FRAMES: usize = RATE * 40 / 1_000;

fn benchmark_path(name: &str) -> PathBuf {
    PathBuf::from(
        env::var_os(name).unwrap_or_else(|| panic!("{name} must name the benchmark PCM file")),
    )
}

fn read_f32le(path: &PathBuf) -> Vec<f32> {
    let bytes = fs::read(path)
        .unwrap_or_else(|error| panic!("cannot read benchmark input {}: {error}", path.display()));
    assert_eq!(
        bytes.len() % size_of::<f32>(),
        0,
        "benchmark input {} is not f32LE PCM",
        path.display()
    );
    bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|sample| f32::from_le_bytes(*sample))
        .collect()
}

fn write_f32le(path: &PathBuf, samples: &[f32]) {
    let bytes: Vec<u8> = samples
        .iter()
        .flat_map(|sample| sample.to_le_bytes())
        .collect();
    fs::write(path, bytes).unwrap_or_else(|error| {
        panic!("cannot write benchmark output {}: {error}", path.display())
    });
}

fn drain_available(sink: &mut AudioRingConsumer, collected: &mut Vec<f32>) {
    let mut scratch = [0.0; MODEL_FRAME];
    loop {
        let report = sink
            .read(&mut scratch)
            .expect("fake output ring remains valid");
        collected.extend_from_slice(&scratch[..report.read_frames]);
        if report.read_frames < scratch.len() {
            return;
        }
    }
}

fn consume_device_block(sink: &mut AudioRingConsumer, collected: &mut Vec<f32>) -> usize {
    let mut callback = [0.0; MODEL_FRAME];
    let report = sink
        .read_or_silence(&mut callback)
        .expect("fake output device remains valid");
    collected.extend_from_slice(&callback);
    report.silence_frames
}

/// Waits like a device callback clock without trusting one coarse host sleep for the final tick.
/// The bounded yield window exposes actual scheduler coalescing as lateness instead of moving the
/// schedule forward to hide it.
fn wait_for_device_tick(deadline: Instant) -> Duration {
    loop {
        let now = Instant::now();
        let remaining = deadline.saturating_duration_since(now);
        if remaining.is_zero() {
            return now.saturating_duration_since(deadline);
        }
        if remaining > FINAL_SCHEDULER_WINDOW {
            thread::sleep(remaining - FINAL_SCHEDULER_WINDOW);
        } else {
            thread::yield_now();
        }
    }
}

#[test]
#[ignore = "real DFN + VoxLock held-out graph benchmark: run explicitly with --release"]
#[allow(clippy::assertions_on_constants)]
fn benchmark_voxlock_graph() {
    assert!(!cfg!(debug_assertions), "run with --release");
    let input_path = benchmark_path("OPENKRISP_VOXLOCK_BENCH_INPUT");
    let output_path = benchmark_path("OPENKRISP_VOXLOCK_BENCH_OUTPUT");
    let input = read_f32le(&input_path);
    assert!(
        !input.is_empty(),
        "benchmark input must contain held-out audio"
    );
    assert!(
        input.iter().all(|sample| sample.is_finite()),
        "benchmark input contains non-finite PCM"
    );

    let format = AudioFormat {
        sample_rate_hz: SampleRateHz::new(RATE as u32).expect("48 kHz"),
        channels: ChannelCount::new(1).expect("mono"),
        sample_format: SampleFormat::F32,
        buffer_size_frames: None,
    };
    let (_input_tx, input_rx) =
        bounded_audio_ring(RING_CAPACITY_FRAMES, format.channels).expect("fake input ring");
    let (mut output_tx, mut output_rx) =
        bounded_audio_ring(RING_CAPACITY_FRAMES, format.channels).expect("fake output ring");
    let input_ring = input_rx.metrics();
    let output_ring = output_tx.metrics();
    let metrics = RouteMetricsStore::new(
        input_ring.clone(),
        output_ring.clone(),
        format.clone(),
        format.clone(),
    );
    let paced = env::var("OPENKRISP_VOXLOCK_BENCH_PACED").is_ok_and(|value| value == "1");
    let bypass = env::var("OPENKRISP_VOXLOCK_BENCH_BYPASS").is_ok_and(|value| value == "1");
    let mut config = PipelineWorkerConfig::new(format.clone(), format, RING_CAPACITY_FRAMES / 2);
    // Offline quality drains eagerly. Paced timing mirrors HeadlessMonitor's 40 ms prefill and
    // consumes one 10 ms output callback block after each graph step.
    config.output_target_fill_frames = if paced {
        PACED_DEVICE_BUFFER_FRAMES
    } else {
        MODEL_FRAME
    };
    config.target_speaker_isolation = true;
    config.voxlock_unpaced = !paced;
    config.initially_bypassed = bypass;

    let mut reducer = DfnNoiseReducer::load(default_model_path(), DenoiseSettings::default())
        .expect("packaged DeepFilterNet model loads");
    reducer.warm_up(3).expect("DeepFilterNet warms up");
    let mut graph = PipelineGraph::new(
        &config,
        reducer.descriptor(),
        &metrics,
        RING_CAPACITY_FRAMES,
    )
    .expect("production graph with VoxLock starts");
    graph
        .start_target_speaker_isolation(&metrics)
        .expect("VoxLock stage starts for the enabled production graph");
    // Snapshot before the paced fake device seeds its callback queue: this is the graph's fixed
    // DSP delay, whereas later route snapshots intentionally include queued device latency.
    let dsp_latency_frames =
        (metrics.snapshot().estimated_latency_ms * RATE as f32 / 1_000.0).round() as usize;
    if !paced {
        // Offline quality capture retains real DSP/PCM while using a synthetic on-time clock so
        // helper waits cannot make the DFN overload guard select a dry path.
        graph.set_processing_cost(Duration::ZERO);
    }
    // This offline reference advances the producer and fake sink in the same call, so there is
    // no independent hardware clock to estimate. Disable only the controller's authority here:
    // production routes retain their normal bounded PI controller and must track real occupancy.
    graph.model.drift_controller =
        crate::drift::DriftController::new(crate::drift::DriftControllerConfig {
            max_correction_ppm: 0,
            ..crate::drift::DriftControllerConfig::for_target(config.output_target_fill_frames)
        });
    let device_buffer_frames = usize::from(paced) * PACED_DEVICE_BUFFER_FRAMES;
    if paced {
        let prefill = [0.0; PACED_DEVICE_BUFFER_FRAMES];
        let report = output_tx
            .write(&prefill)
            .expect("fake output device accepts HeadlessMonitor-equivalent prefill");
        assert_eq!(
            report.dropped_frames, 0,
            "fake output device dropped its startup prefill"
        );
    }

    let started = Instant::now();
    let mut next_device_callback = started;
    let mut wake_lateness_us = Vec::with_capacity(input.len() / MODEL_FRAME);
    let mut process_us = Vec::with_capacity(input.len() / MODEL_FRAME);
    let mut completion_lateness_us = Vec::with_capacity(input.len() / MODEL_FRAME);
    let mut raw_output = Vec::with_capacity(input.len() + RING_CAPACITY_FRAMES);
    let padded_frames = input.len().div_ceil(MODEL_FRAME);
    for frame_index in 0..padded_frames {
        if paced {
            let late = wait_for_device_tick(next_device_callback);
            if frame_index >= STARTUP_FRAMES {
                wake_lateness_us.push(late.as_micros() as u64);
            }
        }
        let mut frame = [0.0; MODEL_FRAME];
        let offset = frame_index * MODEL_FRAME;
        let copied = input.len().saturating_sub(offset).min(MODEL_FRAME);
        frame[..copied].copy_from_slice(&input[offset..offset + copied]);
        graph.input_scratch[..MODEL_FRAME].copy_from_slice(&frame);
        let processing_started = Instant::now();
        graph
            .process_input(&mut reducer, &mut output_tx, MODEL_FRAME, &metrics)
            .unwrap_or_else(|error| panic!("production graph frame {frame_index} failed: {error}"));
        let processing_elapsed = processing_started.elapsed();
        let completed = Instant::now();
        if paced && frame_index >= STARTUP_FRAMES {
            process_us.push(processing_elapsed.as_micros() as u64);
            completion_lateness_us.push(
                completed
                    .saturating_duration_since(next_device_callback + DEVICE_CADENCE)
                    .as_micros() as u64,
            );
        }
        if paced {
            next_device_callback += DEVICE_CADENCE;
        }
        assert_eq!(
            metrics.snapshot().drift_correction_ppm,
            0,
            "locked fake clocks must not request drift correction at frame {frame_index}"
        );
        if paced {
            assert_eq!(
                consume_device_block(&mut output_rx, &mut raw_output),
                0,
                "paced fake device underruns at input frame {frame_index}"
            );
        } else {
            drain_available(&mut output_rx, &mut raw_output);
        }
    }

    // The graph owns fixed delay accounting. Keep its leading delayed samples in the saved
    // file: the benchmark script independently measures/aligns that delay. No extra flush
    // frames are inserted because output must contain exactly the input timeline.
    let total_latency_frames = dsp_latency_frames + device_buffer_frames;
    let expected_output_tail_frames = graph.model.output_resampler.output_delay_frames();
    if paced {
        // The finite source ends immediately after its last real callback. Drain the remaining
        // device buffer without inventing a post-input hardware callback; the normal offline
        // tail check below permits only the resampler's known final shortfall.
        drain_available(&mut output_rx, &mut raw_output);
        assert!(
            raw_output.len() >= device_buffer_frames,
            "paced capture omitted the {device_buffer_frames}-sample device prefill"
        );
        raw_output.drain(..device_buffer_frames);
    } else {
        drain_available(&mut output_rx, &mut raw_output);
    }
    let elapsed_seconds = started.elapsed().as_secs_f64();

    let metrics_snapshot = metrics.snapshot();
    let input_ring = input_ring.snapshot();
    let output_ring = output_ring.snapshot();
    assert_eq!(
        metrics.model_errors(),
        0,
        "the production graph recorded a model error"
    );
    if paced && bypass {
        assert!(
            metrics_snapshot.inference_last_us > 0,
            "mandatory VoxLock helper work must remain visible while DFN is bypassed"
        );
        assert!(
            metrics_snapshot.inference_p95_us > 0,
            "paced isolated bypass must retain non-zero mandatory-work timing"
        );
    }
    assert_eq!(
        input_ring.dropped_frames, 0,
        "fake input device dropped audio"
    );
    assert_eq!(
        output_ring.dropped_frames, 0,
        "fake output device dropped audio"
    );
    assert_eq!(
        input_ring.fill_frames, 0,
        "fake input queue was not drained"
    );
    assert_eq!(
        output_ring.fill_frames, 0,
        "fake output queue was not drained"
    );
    if !bypass {
        assert_eq!(
            metrics_snapshot.skipped_inferences, 0,
            "the default graph path skipped inference"
        );
    }
    assert!(
        !metrics_snapshot.degraded,
        "the default graph path entered degraded mode"
    );
    assert_eq!(
        metrics_snapshot.drift_correction_ppm, 0,
        "locked fake clocks ended with a drift correction"
    );
    assert!(
        raw_output.len().saturating_add(expected_output_tail_frames) >= input.len(),
        "graph emitted {} samples for a {}-sample input timeline, exceeding its {}-sample final resampler tail",
        raw_output.len(),
        input.len(),
        expected_output_tail_frames
    );
    // A real output callback still runs for the final partial device interval after the graph's
    // resampler has no more samples. Preserve that callback's zero tail instead of adding
    // inference frames or stripping the graph's leading fixed delay.
    if raw_output.len() < input.len() {
        raw_output.resize(input.len(), 0.0);
    }
    raw_output.truncate(input.len());
    let raw_timeline = &raw_output[..input.len()];
    assert!(
        raw_timeline.iter().all(|sample| sample.is_finite()),
        "production graph emitted non-finite PCM"
    );
    if bypass {
        let comparable = input.len().saturating_sub(dsp_latency_frames);
        assert!(
            comparable > 0,
            "fixed graph delay consumed the bypass fixture"
        );
        let mean_absolute_difference = raw_timeline[dsp_latency_frames..]
            .iter()
            .zip(&input[..comparable])
            .map(|(isolated, raw)| (isolated - raw).abs())
            .sum::<f32>()
            / comparable as f32;
        assert!(
            mean_absolute_difference > 1.0e-4,
            "isolated bypass matched the latency-aligned raw microphone baseline"
        );
    }
    write_f32le(&output_path, raw_timeline);
    wake_lateness_us.sort_unstable();
    process_us.sort_unstable();
    completion_lateness_us.sort_unstable();
    let p95_lateness_us = percentile(&wake_lateness_us, 95);
    let max_lateness_us = wake_lateness_us.last().copied().unwrap_or_default();
    let late_blocks = wake_lateness_us
        .iter()
        .filter(|&&lateness| lateness > DEVICE_CADENCE.as_micros() as u64)
        .count();
    let p95_process_us = percentile(&process_us, 95);
    let max_process_us = process_us.last().copied().unwrap_or_default();
    let completed_after_period_late_samples = completion_lateness_us
        .iter()
        .filter(|&&lateness| lateness > 0)
        .count();
    let max_completion_lateness_us = completion_lateness_us.last().copied().unwrap_or_default();
    eprintln!(
        "VOXLOCK_BENCHMARK_STAGE={{\"latency_frames\":{dsp_latency_frames},\"dsp_latency_frames\":{dsp_latency_frames},\"device_buffer_frames\":{device_buffer_frames},\"total_latency_frames\":{total_latency_frames},\"elapsed_seconds\":{elapsed_seconds},\"paced\":{paced},\"p95_lateness_us\":{p95_lateness_us},\"max_lateness_us\":{max_lateness_us},\"late_blocks\":{late_blocks},\"p95_process_us\":{p95_process_us},\"max_process_us\":{max_process_us},\"completed_after_period_late_samples\":{completed_after_period_late_samples},\"max_completion_lateness_us\":{max_completion_lateness_us}}}"
    );
    if paced && !wake_lateness_us.is_empty() {
        assert!(
            max_lateness_us <= (DEVICE_CADENCE * 2).as_micros() as u64,
            "device-free graph fell more than two callback blocks behind: {max_lateness_us}us"
        );
        assert!(
            late_blocks * 5 < wake_lateness_us.len(),
            "device-free graph was late by a callback block on {late_blocks}/{} post-startup frames",
            wake_lateness_us.len()
        );
    }
    eprintln!("VoxLock benchmark metrics={metrics_snapshot:?}");
}
