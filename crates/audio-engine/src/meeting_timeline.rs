//! A small, bounded PCM timeline for meeting recording.
//!
//! Tap timestamps are expressed in the process monotonic clock, so each source can be placed on
//! the same 48 kHz frame grid without treating either device clock as the master.  The ring only
//! retains a short future window; an absurd timestamp therefore cannot turn into an absurd
//! allocation (or a multi-hour output file).
use audio_cpal::TimedAudioBlock;
use serde::{Deserialize, Serialize};
use std::io;

pub const MEETING_RATE: u32 = 48_000;

const NS_PER_SECOND: u64 = 1_000_000_000;
const NORMAL_LAG_FRAMES: u64 = MEETING_RATE as u64 / 10;
const RING_FRAMES: usize = MEETING_RATE as usize * 10;
const WRITE_CHUNK_FRAMES: usize = 960;
const MAX_GAPS: usize = 1_024;
/// Estimated callback times routinely move by a millisecond or two.  Preserve the native-rate
/// frame sequence inside this window instead of creating a tiny hole at every callback.
const TIMESTAMP_JITTER_FRAMES: u64 = MEETING_RATE as u64 / 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MeetingGap {
    pub source: String,
    pub start_ms: u64,
    pub end_ms: u64,
}

#[derive(Clone, Copy)]
struct Slot {
    frame: u64,
    samples: [i16; 2],
    present: u8,
}

impl Default for Slot {
    fn default() -> Self {
        Self {
            frame: u64::MAX,
            samples: [0; 2],
            present: 0,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct SourceTiming {
    stream_id: u64,
    epoch: u64,
    next_frame: Option<u64>,
    /// Remainder of the native-to-meeting-rate conversion.  Keeping this across blocks avoids
    /// 44.1 kHz rounding gaps even when native blocks are only a few hundred frames long.
    rate_remainder: u64,
}

/// Aligns post-processing tap blocks onto a fixed-rate stereo frame timeline.
///
/// `push` is deliberately allocation-free after construction.  It accepts late/replaced blocks,
/// but never lets them overwrite frames which have already been handed to the writer.
pub struct MeetingTimeline {
    start_ns: u64,
    selected: [bool; 2],
    cursor: u64,
    slots: Vec<Slot>,
    sources: [SourceTiming; 2],
    gaps: Vec<MeetingGap>,
    gap_count: u64,
}

impl MeetingTimeline {
    pub fn new(start_ns: u64, selected: [bool; 2]) -> Self {
        Self {
            start_ns,
            selected,
            cursor: 0,
            slots: vec![Slot::default(); RING_FRAMES],
            sources: [SourceTiming::default(); 2],
            gaps: Vec::with_capacity(MAX_GAPS),
            gap_count: 0,
        }
    }

    /// Downmixes one native block and puts its samples at their process-clock positions.
    pub fn push(&mut self, source: usize, block: &TimedAudioBlock) {
        if source >= 2 || !self.selected[source] || block.frames == 0 {
            return;
        }
        let rate = u64::from(block.timestamp.sample_rate_hz);
        let channels = usize::from(block.timestamp.channels);
        if rate == 0
            || !(1..=2).contains(&channels)
            || block.samples().len() < block.frames * channels
        {
            return;
        }

        // `estimated_time_ns` includes device latency.  When CPAL cannot provide a reliable
        // estimate, use callback arrival plus the chunk's native-frame offset.  The latter is
        // important because several split blocks share one callback observation.
        let offset_frames = block
            .timestamp
            .frame_position
            .saturating_sub(block.timestamp.callback_frame_position);
        let fallback_ns = i128::from(block.timestamp.observed_ns)
            + i128::from(offset_frames) * i128::from(NS_PER_SECOND) / i128::from(rate);
        let first_ns = block
            .timestamp
            .estimated_time_ns
            .map_or(fallback_ns, i128::from);
        let duration_ns =
            i128::from(block.frames as u64) * i128::from(NS_PER_SECOND) / i128::from(rate);
        let raw_first_signed = self.frame_offset(first_ns);
        let raw_end = self.frame_offset(first_ns + duration_ns);
        if raw_end <= 0 {
            return;
        }
        let timing = &mut self.sources[source];
        let changed_generation = timing.next_frame.is_some()
            && (timing.stream_id != block.timestamp.stream_id
                || timing.epoch != block.timestamp.epoch);
        if block.discontinuity || changed_generation {
            *timing = SourceTiming {
                stream_id: block.timestamp.stream_id,
                epoch: block.timestamp.epoch,
                ..SourceTiming::default()
            };
        } else if timing.next_frame.is_none() {
            timing.stream_id = block.timestamp.stream_id;
            timing.epoch = block.timestamp.epoch;
        }
        let converted = u128::from(block.frames as u64) * u128::from(MEETING_RATE)
            + u128::from(timing.rate_remainder);
        let total_output_frames = (converted / u128::from(rate)).max(1) as u64;
        timing.rate_remainder = (converted % u128::from(rate)) as u64;
        let skipped_output_frames = if raw_first_signed < 0 {
            raw_first_signed
                .saturating_neg()
                .min(i128::from(total_output_frames)) as u64
        } else {
            0
        };
        let raw_first = u64::try_from(raw_first_signed).unwrap_or(0);
        let first_frame = timing
            .next_frame
            .filter(|expected| expected.abs_diff(raw_first) <= TIMESTAMP_JITTER_FRAMES)
            .unwrap_or(raw_first);
        let output_frames = total_output_frames.saturating_sub(skipped_output_frames);
        if output_frames == 0 {
            return;
        }

        // Do not retain stale input or accept an outlier more than one bounded ring ahead.
        if first_frame.saturating_add(output_frames) <= self.cursor
            || first_frame >= self.cursor.saturating_add(RING_FRAMES as u64)
        {
            return;
        }
        timing.next_frame = Some(first_frame.saturating_add(output_frames));
        let last_frame = first_frame
            .saturating_add(output_frames)
            .min(self.cursor.saturating_add(RING_FRAMES as u64));
        for frame in first_frame.max(self.cursor)..last_frame {
            let relative = frame - first_frame + skipped_output_frames;
            let position = relative as u128 * block.frames as u128;
            let native_index =
                (position / total_output_frames as u128).min((block.frames - 1) as u128) as usize;
            let fraction =
                (position % total_output_frames as u128) as f64 / total_output_frames as f64;
            let sample = downmix_interpolated(block.samples(), channels, native_index, fraction);
            self.put(frame, source, sample);
        }
    }

    /// Emits ready frames in bounded chunks. Normal drains retain a small reordering window;
    /// final draining cuts exactly at `now_ns` and never pads beyond Stop.
    pub fn drain(
        &mut self,
        now_ns: u64,
        finish: bool,
        mut write: impl FnMut(&[[i16; 2]]) -> io::Result<()>,
    ) -> io::Result<()> {
        let Some(mut end) = self.frame_at(i128::from(now_ns)) else {
            return Ok(());
        };
        if !finish {
            end = end.saturating_sub(NORMAL_LAG_FRAMES);
        }
        if end <= self.cursor {
            return Ok(());
        }
        if end - self.cursor > RING_FRAMES as u64 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "timeline span exceeds bounded recording window",
            ));
        }

        while self.cursor < end {
            let count = (end - self.cursor).min(WRITE_CHUNK_FRAMES as u64) as usize;
            let chunk_start = self.cursor;
            let mut chunk = [[0_i16; 2]; WRITE_CHUNK_FRAMES];
            let mut missing = [[false; 2]; WRITE_CHUNK_FRAMES];
            for (offset, output) in chunk[..count].iter_mut().enumerate() {
                let frame = chunk_start + offset as u64;
                let slot = &mut self.slots[frame as usize % RING_FRAMES];
                if slot.frame == frame {
                    *output = slot.samples;
                    for (source, is_missing) in missing[offset].iter_mut().enumerate() {
                        *is_missing = self.selected[source] && slot.present & (1 << source) == 0;
                    }
                } else {
                    for (source, is_missing) in missing[offset].iter_mut().enumerate() {
                        *is_missing = self.selected[source];
                    }
                }
            }
            write(&chunk[..count])?;
            // Do not discard an unwritten prefix if the storage closure failed.  A caller may
            // retry draining after a transient error and obtain the same bounded chunk.
            for offset in 0..count {
                let frame = chunk_start + offset as u64;
                let slot = &mut self.slots[frame as usize % RING_FRAMES];
                if slot.frame == frame {
                    *slot = Slot::default();
                }
            }
            self.record_missing(chunk_start, &missing[..count]);
            self.cursor += count as u64;
        }
        Ok(())
    }

    pub fn gaps(&self) -> Vec<MeetingGap> {
        self.gaps.clone()
    }

    pub fn gap_count(&self) -> u64 {
        self.gap_count
    }

    fn frame_at(&self, time_ns: i128) -> Option<u64> {
        u64::try_from(self.frame_offset(time_ns)).ok()
    }

    fn frame_offset(&self, time_ns: i128) -> i128 {
        time_ns
            .saturating_sub(i128::from(self.start_ns))
            .saturating_mul(i128::from(MEETING_RATE))
            / i128::from(NS_PER_SECOND)
    }

    fn put(&mut self, frame: u64, source: usize, sample: i16) {
        let slot = &mut self.slots[frame as usize % RING_FRAMES];
        if slot.frame != frame {
            *slot = Slot {
                frame,
                samples: [0; 2],
                present: 0,
            };
        }
        slot.samples[source] = sample;
        slot.present |= 1 << source;
    }

    fn record_missing(&mut self, start: u64, missing: &[[bool; 2]]) {
        for source in 0..2 {
            let mut run = None;
            for (index, flags) in missing.iter().enumerate() {
                match (run, flags[source]) {
                    (None, true) => run = Some(index),
                    (Some(begin), false) => {
                        self.push_gap(source, start + begin as u64, start + index as u64);
                        run = None;
                    }
                    _ => {}
                }
            }
            if let Some(begin) = run {
                self.push_gap(source, start + begin as u64, start + missing.len() as u64);
            }
        }
    }

    fn push_gap(&mut self, source: usize, start: u64, end: u64) {
        if start >= end || !self.selected[source] {
            return;
        }
        let source_name = if source == 0 { "you" } else { "remote" };
        let start_ms = start.saturating_mul(1_000) / u64::from(MEETING_RATE);
        let end_ms = end.saturating_mul(1_000) / u64::from(MEETING_RATE);
        if let Some(last) = self
            .gaps
            .iter_mut()
            .rev()
            .find(|gap| gap.source == source_name && gap.end_ms >= start_ms)
        {
            last.end_ms = last.end_ms.max(end_ms);
            return;
        }
        self.gap_count = self.gap_count.saturating_add(1);
        if self.gaps.len() < MAX_GAPS {
            self.gaps.push(MeetingGap {
                source: source_name.to_owned(),
                start_ms,
                end_ms,
            });
        }
    }
}

fn downmix_interpolated(samples: &[f32], channels: usize, index: usize, fraction: f64) -> i16 {
    let at = |frame: usize| -> f64 {
        samples[frame * channels..][..channels]
            .iter()
            .copied()
            .map(f64::from)
            .sum::<f64>()
            / channels as f64
    };
    let first = at(index);
    let second = at((index + 1).min(samples.len() / channels - 1));
    let sum = first + (second - first) * fraction;
    (sum.clamp(-1.0, 1.0) * f64::from(i16::MAX)).round() as i16
}

#[cfg(test)]
mod tests {
    use super::*;
    use audio_cpal::{StreamDirection, audio_tap};
    use audio_protocol::{AudioFormat, ChannelCount, SampleFormat, SampleRateHz};
    use std::sync::{Arc, atomic::AtomicBool};

    const START: u64 = 1_000_000_000;

    fn block(rate: u32, at_ns: u64, samples: &[f32]) -> TimedAudioBlock {
        let format = AudioFormat {
            sample_rate_hz: SampleRateHz::new(rate).unwrap(),
            channels: ChannelCount::new(1).unwrap(),
            sample_format: SampleFormat::F32,
            buffer_size_frames: None,
        };
        let (mut writer, mut reader) = audio_tap(
            format,
            StreamDirection::Output,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        writer
            .submit_synthetic(samples, at_ns, at_ns + 1, at_ns)
            .unwrap();
        reader.read_at_for_test(at_ns).unwrap()
    }

    fn paired_blocks(
        rate: u32,
        first_at_ns: u64,
        samples: [&[f32]; 2],
        extra_delay_ns: u64,
    ) -> [TimedAudioBlock; 2] {
        let format = AudioFormat {
            sample_rate_hz: SampleRateHz::new(rate).unwrap(),
            channels: ChannelCount::new(1).unwrap(),
            sample_format: SampleFormat::F32,
            buffer_size_frames: None,
        };
        let (mut writer, mut reader) = audio_tap(
            format,
            StreamDirection::Output,
            Arc::new(AtomicBool::new(true)),
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap();
        writer
            .submit_synthetic(samples[0], first_at_ns, first_at_ns + 1, first_at_ns)
            .unwrap();
        // Consume the first callback before a later synthetic callback can legitimately revoke
        // the primary tap generation because of its intentionally injected timing gap.
        let mut first = reader.read_at_for_test(first_at_ns).unwrap();
        first.discontinuity = false;
        let second_at_ns = first_at_ns + 256 * NS_PER_SECOND / u64::from(rate) + extra_delay_ns;
        writer
            .submit_synthetic(samples[1], second_at_ns, second_at_ns + 1, second_at_ns)
            .unwrap();
        let second = reader.read_at_for_test(second_at_ns).unwrap();
        [first, second]
    }

    fn drain_all(timeline: &mut MeetingTimeline, now_ns: u64) -> Vec<[i16; 2]> {
        let mut actual = Vec::new();
        timeline
            .drain(now_ns, true, |frames| {
                actual.extend_from_slice(frames);
                Ok(())
            })
            .unwrap();
        actual
    }

    #[test]
    fn aligns_distinct_rates_and_start_offsets_without_cross_talk() {
        let mut timeline = MeetingTimeline::new(START, [true, true]);
        timeline.push(0, &block(48_000, START + 20_000_000, &[0.25; 256]));
        timeline.push(1, &block(44_100, START + 40_000_000, &[-0.5; 256]));
        let output = drain_all(&mut timeline, START + 60_000_000);
        assert_eq!(output.len(), 2_880);
        assert!(output[..960].iter().all(|frame| frame == &[0, 0]));
        assert!(
            output[960..1_216]
                .iter()
                .all(|frame| frame[0] > 7_000 && frame[1] == 0)
        );
        assert!(output[1_920..].iter().any(|frame| frame[1] < -15_000));
    }

    #[test]
    fn gaps_replacement_and_pre_start_audio_are_handled_without_stale_samples() {
        let mut timeline = MeetingTimeline::new(START, [true, true]);
        timeline.push(0, &block(48_000, START - 10_000_000, &[0.9; 256]));
        timeline.push(0, &block(48_000, START + 10_000_000, &[0.2; 256]));
        // A replacement source has a different timestamp/voice and must overwrite only its grid.
        timeline.push(1, &block(48_000, START + 25_000_000, &[-0.7; 256]));
        let output = drain_all(&mut timeline, START + 50_000_000);
        assert!(output[..480].iter().all(|frame| *frame == [0, 0]));
        assert!(output.iter().all(|frame| frame[0] < 20_000));
        assert!(output[1_200..].iter().any(|frame| frame[1] < -20_000));
        assert!(timeline.gap_count() >= 2);
        assert!(timeline.gaps().iter().all(|gap| gap.end_ms >= gap.start_ms));
    }

    #[test]
    fn callback_offsets_and_extreme_windows_stay_bounded() {
        let mut timeline = MeetingTimeline::new(START, [true, false]);
        // Same callback-origin timing but separated native block times: neither may collapse.
        timeline.push(0, &block(44_100, START + 5_000_000, &[0.1; 256]));
        timeline.push(
            0,
            &block(
                44_100,
                START + 5_000_000 + 256 * NS_PER_SECOND / 44_100,
                &[0.3; 256],
            ),
        );
        // A clock jump cannot enlarge the ring or cause a future file span.
        timeline.push(0, &block(48_000, START + 9_000_000_000_000, &[1.0; 256]));
        assert_eq!(timeline.slots.len(), RING_FRAMES);
        let output = drain_all(&mut timeline, START + 30_000_000);
        assert_eq!(output.len(), 1_440);
        assert!(output.iter().any(|frame| frame[0] > 9_000));
        assert!(timeline.gaps.len() <= MAX_GAPS);
        assert!(
            timeline
                .drain(START + 9_000_000_000_000, false, |_| Ok(()))
                .is_err()
        );
    }

    #[test]
    fn ordinary_timestamp_jitter_keeps_native_blocks_contiguous() {
        let mut timeline = MeetingTimeline::new(START, [true, false]);
        let blocks = paired_blocks(
            44_100,
            START + 10_000_000,
            [&[0.2; 256], &[0.4; 256]],
            1_500_000,
        );
        timeline.push(0, &blocks[0]);
        timeline.push(0, &blocks[1]);
        let output = drain_all(&mut timeline, START + 30_000_000);
        let audible: Vec<_> = output.iter().filter(|frame| frame[0] != 0).collect();
        // Two 256-frame 44.1 kHz chunks map to 557 or 558 frames continuously; no 1.5 ms
        // callback jitter hole is permitted between them.
        assert!(audible.len() >= 556);
        assert!(
            audible
                .windows(2)
                .all(|pair| pair[0][0] != 0 && pair[1][0] != 0)
        );
    }

    #[test]
    fn a_real_remote_timestamp_gap_is_not_compressed_as_callback_jitter() {
        let mut timeline = MeetingTimeline::new(START, [false, true]);
        timeline.push(1, &block(48_000, START + 10_000_000, &[-0.3; 256]));
        // A replacement/discontinuity gets a fresh tap generation but remains on the shared
        // process timeline.  Its 80 ms timestamp gap must remain visible in the master.
        timeline.push(1, &block(48_000, START + 95_333_333, &[-0.6; 256]));
        let output = drain_all(&mut timeline, START + 110_000_000);
        // The first block ends near frame 736 and the second starts near frame 4,576.  Every
        // frame between is rendered as silence, rather than snapped over an 80 ms source loss.
        assert!(output[800..4_500].iter().all(|frame| frame[1] == 0));
        assert!(output[4_600..].iter().any(|frame| frame[1] < -15_000));
        assert!(timeline.gaps().iter().any(|gap| gap.source == "remote"));
    }

    #[test]
    fn clipped_multirate_ramp_is_interpolated_without_pre_start_samples() {
        let ramp: Vec<f32> = (0..256).map(|sample| sample as f32 / 255.0).collect();
        let mut timeline = MeetingTimeline::new(START, [true, false]);
        timeline.push(0, &block(44_100, START - 1_000_000, &ramp));
        let output = drain_all(&mut timeline, START + 10_000_000);
        let audible: Vec<i16> = output
            .iter()
            .map(|frame| frame[0])
            .filter(|sample| *sample != 0)
            .collect();
        assert!(!audible.is_empty());
        assert!(audible.windows(2).all(|pair| pair[1] >= pair[0]));
        // Clipping begins roughly 44 native frames into the ramp, not with its pre-Start zero.
        assert!(audible[0] > 4_000);
    }

    #[test]
    fn unselected_source_does_not_create_infinite_missing_gap() {
        let mut timeline = MeetingTimeline::new(START, [true, false]);
        let _ = drain_all(&mut timeline, START + 100_000_000);
        assert!(timeline.gaps().iter().all(|gap| gap.source == "you"));
    }
}
