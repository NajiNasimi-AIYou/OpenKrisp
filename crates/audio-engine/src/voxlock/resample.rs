//! Fixed-ratio, streaming sample-rate conversion for the VoxLock helper.
//!
//! The helper consumes 16-kHz, 10-ms frames while the transport operates on
//! 48-kHz, 10-ms frames.  This deliberately does not use the general-purpose
//! transport resampler: its ratio is fixed and the small, fixed working set is
//! appropriate for the target-speaker path.

/// Number of 48-kHz frames by which `down` followed by `up` delays a signal.
///
/// Both causal, linear-phase filters have 97 taps, hence a 48-frame group
/// delay.  The decimator's centre tap is sampled at `3 * 16`, and the
/// interpolator's centre tap appears 48 output samples later: `48 + 48`.
pub(super) const DELAY_FRAMES_48K: usize = 96;

const FACTOR: usize = 3;
const TAPS: usize = 97;
const GROUP_DELAY: usize = (TAPS - 1) / 2;
const CUTOFF_HZ: f64 = 7_200.0;
const SAMPLE_RATE_HZ: f64 = 48_000.0;

/// A causal FIR delay line.  The ring is intentionally kept separate for the
/// two directions: resetting or advancing one direction must never disturb
/// the other direction's stream.
struct Fir {
    samples: [f32; TAPS],
    next: usize,
}

impl Fir {
    const fn new() -> Self {
        Self {
            samples: [0.0; TAPS],
            next: 0,
        }
    }

    fn reset(&mut self) {
        self.samples = [0.0; TAPS];
        self.next = 0;
    }

    #[inline]
    fn filter(&mut self, input: f32, coefficients: &[f32; TAPS]) -> f32 {
        self.samples[self.next] = input;

        // `next` is the newest sample.  Coefficient zero therefore multiplies
        // x[n], which makes the delay and phase convention explicit.
        let mut index = self.next;
        let mut sum = 0.0_f32;
        for &coefficient in coefficients {
            sum += coefficient * self.samples[index];
            index = if index == 0 { TAPS - 1 } else { index - 1 };
        }
        self.next = (self.next + 1) % TAPS;
        sum
    }
}

/// Stateful 3:1 decimator and 1:3 interpolator.
///
/// The 97-tap Blackman-windowed sinc has a 7.2-kHz cutoff.  It is normalized
/// to unity DC gain for decimation; interpolation feeds zero-stuffed samples
/// at a gain of three so its retained 16-kHz-band gain is also unity.  All
/// state is stack-owned and every call has fixed work and no allocation.
pub(super) struct Converter {
    coefficients: [f32; TAPS],
    down_filter: Fir,
    up_filter: Fir,
}

impl Converter {
    pub(super) fn new() -> Self {
        Self {
            coefficients: make_coefficients(),
            down_filter: Fir::new(),
            up_filter: Fir::new(),
        }
    }

    /// Low-pass then decimate one contiguous 10-ms 48-kHz frame.
    pub(super) fn down(&mut self, input: &[f32; 480]) -> [f32; 160] {
        let mut output = [0.0; 160];
        for (input_index, &sample) in input.iter().enumerate() {
            let filtered = self.down_filter.filter(sample, &self.coefficients);
            if input_index % FACTOR == 0 {
                output[input_index / FACTOR] = filtered;
            }
        }
        output
    }

    /// Zero-stuff then low-pass interpolate one contiguous 10-ms 16-kHz frame.
    pub(super) fn up(&mut self, input: &[f32; 160], output: &mut [f32; 480]) {
        for (input_index, &sample) in input.iter().enumerate() {
            let output_index = input_index * FACTOR;
            // A zero-stuffed sequence loses two thirds of its DC energy.  The
            // factor restores unity gain in the original 0..8-kHz band.
            output[output_index] = self
                .up_filter
                .filter(sample * FACTOR as f32, &self.coefficients);
            output[output_index + 1] = self.up_filter.filter(0.0, &self.coefficients);
            output[output_index + 2] = self.up_filter.filter(0.0, &self.coefficients);
        }
    }

    /// Clear both FIR histories at an externally declared discontinuity.
    pub(super) fn reset(&mut self) {
        self.down_filter.reset();
        self.up_filter.reset();
    }
}

fn make_coefficients() -> [f32; TAPS] {
    let mut coefficients = [0.0; TAPS];
    let centre = GROUP_DELAY as f64;
    // Cycles per 48-kHz sample.  Keeping this below the 8-kHz Nyquist limit
    // gives a usable transition region for image and alias rejection.
    let cutoff = CUTOFF_HZ / SAMPLE_RATE_HZ;
    let mut sum = 0.0_f64;

    for (tap, coefficient) in coefficients.iter_mut().enumerate() {
        let offset = tap as f64 - centre;
        let sinc = if offset == 0.0 {
            2.0 * cutoff
        } else {
            (2.0 * core::f64::consts::PI * cutoff * offset).sin() / (core::f64::consts::PI * offset)
        };
        // Blackman window: about 74 dB sidelobe rejection without widening
        // the filter enough to compromise the 7.2-kHz intended passband.
        let phase = 2.0 * core::f64::consts::PI * tap as f64 / (TAPS - 1) as f64;
        let window = 0.42 - 0.5 * phase.cos() + 0.08 * (2.0 * phase).cos();
        let value = sinc * window;
        *coefficient = value as f32;
        sum += value;
    }
    for coefficient in &mut coefficients {
        *coefficient /= sum as f32;
    }
    coefficients
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
    }

    #[test]
    fn impulse_has_declared_combined_delay() {
        let mut converter = Converter::new();
        let mut input = [0.0; 480];
        input[0] = 1.0;
        let down = converter.down(&input);
        let mut output = [0.0; 480];
        converter.up(&down, &mut output);
        let peak = output
            .iter()
            .enumerate()
            .max_by(|(_, left), (_, right)| left.abs().partial_cmp(&right.abs()).unwrap())
            .unwrap()
            .0;
        assert_eq!(peak, DELAY_FRAMES_48K);
        assert_eq!(DELAY_FRAMES_48K, GROUP_DELAY * 2);
    }

    #[test]
    fn reset_removes_history() {
        let mut converter = Converter::new();
        let input = [1.0; 480];
        let _ = converter.down(&input);
        let mut output = [0.0; 480];
        converter.up(&[1.0; 160], &mut output);
        converter.reset();
        assert!(
            converter
                .down(&[0.0; 480])
                .iter()
                .all(|&sample| sample == 0.0)
        );
        converter.up(&[0.0; 160], &mut output);
        assert!(output.iter().all(|&sample| sample == 0.0));
    }

    #[test]
    fn passes_in_band_and_rejects_alias_and_images() {
        let mut converter = Converter::new();
        let mut retained = Vec::new();
        let mut rejected = Vec::new();
        let mut image = Vec::new();
        for frame in 0..12 {
            let mut low = [0.0; 480];
            for (index, sample) in low.iter_mut().enumerate() {
                let time = (frame * 480 + index) as f32;
                *sample = (2.0 * core::f32::consts::PI * 1_000.0 * time / 48_000.0).sin();
            }
            let down_low = converter.down(&low);
            let mut up_low = [0.0; 480];
            converter.up(&down_low, &mut up_low);
            if frame >= 2 {
                retained.extend_from_slice(&up_low);
            }
        }
        converter.reset();
        for frame in 0..12 {
            let mut high = [0.0; 480];
            for (index, sample) in high.iter_mut().enumerate() {
                let time = (frame * 480 + index) as f32;
                *sample = (2.0 * core::f32::consts::PI * 12_000.0 * time / 48_000.0).sin();
            }
            let down_high = converter.down(&high);
            if frame >= 2 {
                rejected.extend_from_slice(&down_high);
            }
        }
        // A 2-kHz 16-kHz input creates replicas around 16 kHz when upsampled;
        // measure the 14-kHz image directly by correlating after warm-up.
        converter.reset();
        for frame in 0..12 {
            let mut low = [0.0; 160];
            for (index, sample) in low.iter_mut().enumerate() {
                let time = (frame * 160 + index) as f32;
                *sample = (2.0 * core::f32::consts::PI * 2_000.0 * time / 16_000.0).sin();
            }
            let mut up = [0.0; 480];
            converter.up(&low, &mut up);
            if frame >= 2 {
                for (index, sample) in up.into_iter().enumerate() {
                    let time = (frame * 480 + index) as f32;
                    image.push(
                        sample * (2.0 * core::f32::consts::PI * 14_000.0 * time / 48_000.0).sin(),
                    );
                }
            }
        }
        assert!(rms(&retained) > 0.65, "in-band tone was attenuated");
        assert!(
            rms(&rejected) < 0.002,
            "12-kHz alias was insufficiently rejected"
        );
        // Twice the correlation is the sinusoid amplitude; the remaining image
        // must be at least 45 dB under the unit-amplitude desired signal.
        let image_amplitude = image.iter().sum::<f32>().abs() * 2.0 / image.len() as f32;
        assert!(
            image_amplitude < 0.006,
            "14-kHz interpolation image leaked: {image_amplitude}"
        );
    }
}
