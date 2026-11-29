//! Complementary subband split, halfband multirate resampling, and pre/de-emphasis.
//!
//! Linear-phase odd-length windowed-sinc FIR (47 taps) provides 2:1 decimation and
//! interpolation with integer group delay `M = 23` high-rate samples (~0.48 ms at
//! 48 kHz). Persistent resampling phase keeps block sizes independent of the 2/4
//! ratio. Complementary high band is formed by delayed-input minus reconstructed
//! low band so `low + high == input[n - d]` within floating-point rounding.
//!
//! The F0 quarter-rate path uses a dedicated steeper lowpass (95 taps, cutoff
//! `0.15` at the half rate) so the alias band just above 6 kHz is rejected by
//! more than 40 dB while 70–1000 Hz stays flat.
//!
//! Callers beyond unit tests arrive in later AW-SB-LPPSOLA stages.
#![allow(dead_code)]

use std::f64::consts::{PI, TAU};

/// Odd FIR length for the primary 2:1 halfband; group delay `M = (FIR_TAPS - 1) / 2`.
const FIR_TAPS: usize = 47;
pub(crate) const FIR_RADIUS: usize = (FIR_TAPS - 1) / 2;
/// Cutoff as a fraction of the stage sample rate: `0.45 * fs_out / fs_in` for 2:1.
const FIR_CUTOFF: f64 = 0.225;
/// Low-rate history length for the polyphase interpolator.
const INTERP_HIST: usize = FIR_TAPS.div_ceil(2);

/// Dedicated F0 (24 kHz → 12 kHz) anti-alias FIR: longer + lower cutoff.
const F0_FIR_TAPS: usize = 95;
const F0_FIR_RADIUS: usize = (F0_FIR_TAPS - 1) / 2;
/// Cutoff as a fraction of the half-rate sample rate (~3.6 kHz at 24 kHz).
const F0_FIR_CUTOFF: f64 = 0.15;

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SubbandFrame {
    /// Delay-aligned low-band reconstruction at full rate: `x_L[n] = U(D(x))[n]`.
    pub low_full_rate: f64,
    /// Complementary high-band residual at full rate: `x_H[n] = x[n - d] - x_L[n]`.
    pub high_full_rate: f64,
    /// Emitted every 2 full-rate samples (24 kHz for 48 kHz input).
    pub low_half_rate: Option<f64>,
    /// Emitted every 4 full-rate samples (12 kHz for 48 kHz input) for coarse F0 estimation.
    pub f0_quarter_rate: Option<f64>,
}

/// Designs a causal odd-length symmetric windowed-sinc lowpass.
///
/// After Blackman windowing, even-indexed taps are scaled to sum exactly `0.5` and
/// odd-indexed taps to sum exactly `0.5` (total DC gain 1). That keeps linear-phase
/// symmetry around the center tap while giving each polyphase arm exact half-band
/// DC weight so a 2× interpolator recovers unity gain on both output phases.
fn design_lowpass_taps(n_taps: usize, cutoff: f64) -> Box<[f64]> {
    assert!(
        n_taps >= 3 && n_taps % 2 == 1,
        "FIR length must be odd and >= 3"
    );
    assert!(
        cutoff.is_finite() && cutoff > 0.0 && cutoff < 0.5,
        "cutoff must be in (0, 0.5)"
    );
    let radius = (n_taps - 1) / 2;
    let mut taps = vec![0.0; n_taps];
    let radius_f = radius as f64;
    for (i, tap) in taps.iter_mut().enumerate() {
        let distance = i as f64 - radius_f;
        let normalized = distance / radius_f;
        let window = if normalized.abs() <= 1.0 {
            0.42 + 0.5 * (PI * normalized).cos() + 0.08 * (TAU * normalized).cos()
        } else {
            0.0
        };
        let sinc = if distance.abs() < 1e-15 {
            2.0 * cutoff
        } else {
            (TAU * cutoff * distance).sin() / (PI * distance)
        };
        *tap = window * sinc;
    }
    // Enforce exact symmetry before gain splits.
    for i in 0..radius {
        let mean = 0.5 * (taps[i] + taps[n_taps - 1 - i]);
        taps[i] = mean;
        taps[n_taps - 1 - i] = mean;
    }
    let mut even_sum = 0.0;
    let mut odd_sum = 0.0;
    for (i, &tap) in taps.iter().enumerate() {
        if i % 2 == 0 {
            even_sum += tap;
        } else {
            odd_sum += tap;
        }
    }
    debug_assert!(even_sum > 0.0 && odd_sum > 0.0);
    for (i, tap) in taps.iter_mut().enumerate() {
        if i % 2 == 0 {
            *tap *= 0.5 / even_sum;
        } else {
            *tap *= 0.5 / odd_sum;
        }
    }
    taps.into_boxed_slice()
}

/// Linear-phase FIR 2:1 decimator with persistent phase across arbitrary block sizes.
pub(crate) struct HalfbandDecimator {
    taps: Box<[f64]>,
    hist: Box<[f64]>,
    /// Next write index into `hist` (circular).
    write: usize,
    /// `0` = waiting for the first of a pair; `1` = next push emits.
    phase: u8,
    radius: usize,
}

impl HalfbandDecimator {
    /// Primary halfband anti-alias (cutoff near `0.45 * fs_low`).
    pub(crate) fn new() -> Self {
        Self::with_design(FIR_TAPS, FIR_CUTOFF)
    }

    /// F0-path anti-alias: lower cutoff so content above the quarter-rate Nyquist
    /// (6 kHz at 48 kHz / 5.5125 kHz at 44.1 kHz) is rejected by > 40 dB.
    pub(crate) fn new_f0() -> Self {
        Self::with_design(F0_FIR_TAPS, F0_FIR_CUTOFF)
    }

    fn with_design(n_taps: usize, cutoff: f64) -> Self {
        let taps = design_lowpass_taps(n_taps, cutoff);
        let hist = vec![0.0; n_taps].into_boxed_slice();
        Self {
            radius: (n_taps - 1) / 2,
            taps,
            hist,
            write: 0,
            phase: 0,
        }
    }

    /// Group delay of the anti-alias FIR in this stage's input-rate samples.
    pub(crate) fn delay_high_samples(&self) -> usize {
        self.radius
    }

    /// Consumes one input-rate sample; emits one decimated sample every two inputs.
    pub(crate) fn push_sample(&mut self, x: f64) -> Option<f64> {
        let n = self.hist.len();
        self.hist[self.write] = x;
        self.write += 1;
        if self.write == n {
            self.write = 0;
        }
        if self.phase == 0 {
            self.phase = 1;
            None
        } else {
            self.phase = 0;
            Some(self.convolve())
        }
    }

    fn convolve(&self) -> f64 {
        // Newest sample sits at `write - 1`; tap `k` reads `x[n - k]`.
        let n = self.hist.len();
        let mut sum = 0.0;
        let mut idx = if self.write == 0 {
            n - 1
        } else {
            self.write - 1
        };
        for &tap in self.taps.iter() {
            sum += tap * self.hist[idx];
            idx = if idx == 0 { n - 1 } else { idx - 1 };
        }
        sum
    }

    pub(crate) fn reset(&mut self) {
        self.hist.fill(0.0);
        self.write = 0;
        self.phase = 0;
    }
}

/// Linear-phase FIR 2:1 interpolator; one low-rate sample produces two high-rate samples.
///
/// Even/odd polyphase arms are normalized to sum `0.5` each; outputs are scaled by 2 so
/// both phases have exact unity DC gain after zero-insertion upsampling.
pub(crate) struct HalfbandInterpolator {
    taps: Box<[f64]>,
    hist: [f64; INTERP_HIST],
    write: usize,
}

impl HalfbandInterpolator {
    pub(crate) fn new() -> Self {
        Self {
            taps: design_lowpass_taps(FIR_TAPS, FIR_CUTOFF),
            hist: [0.0; INTERP_HIST],
            write: 0,
        }
    }

    /// Group delay of the interpolation FIR in high-rate samples (`M`).
    pub(crate) fn delay_high_samples(&self) -> usize {
        FIR_RADIUS
    }

    /// Upsamples one low-rate sample to two high-rate samples with unity DC gain.
    pub(crate) fn push_low_sample(&mut self, x_low: f64) -> [f64; 2] {
        self.hist[self.write] = x_low;
        self.write += 1;
        if self.write == INTERP_HIST {
            self.write = 0;
        }
        // Polyphase: y[2m] uses even taps, y[2m+1] uses odd taps; gain 2 for zero-insert.
        let even = 2.0 * self.dot_phase(0);
        let odd = 2.0 * self.dot_phase(1);
        [even, odd]
    }

    fn dot_phase(&self, phase: usize) -> f64 {
        // `hist` newest at write-1 → x[m], x[m-1], ...
        let mut sum = 0.0;
        let mut hist_idx = if self.write == 0 {
            INTERP_HIST - 1
        } else {
            self.write - 1
        };
        let mut tap = phase;
        while tap < self.taps.len() {
            sum += self.taps[tap] * self.hist[hist_idx];
            tap += 2;
            hist_idx = if hist_idx == 0 {
                INTERP_HIST - 1
            } else {
                hist_idx - 1
            };
        }
        sum
    }

    pub(crate) fn reset(&mut self) {
        self.hist.fill(0.0);
        self.write = 0;
    }
}

/// Fixed-length delay line allocated at construction; no streaming heap use.
///
/// A zero-length line is a pure bypass (`push` returns the input unchanged).
struct DelayLine {
    buf: Box<[f64]>,
    write: usize,
}

impl DelayLine {
    fn new(delay: usize) -> Self {
        Self {
            buf: vec![0.0; delay].into_boxed_slice(),
            write: 0,
        }
    }

    fn push(&mut self, x: f64) -> f64 {
        if self.buf.is_empty() {
            return x;
        }
        let out = self.buf[self.write];
        self.buf[self.write] = x;
        self.write += 1;
        if self.write == self.buf.len() {
            self.write = 0;
        }
        out
    }

    fn reset(&mut self) {
        self.buf.fill(0.0);
        self.write = 0;
    }
}

/// Complementary analysis splitter: full-rate low/high plus half/quarter-rate taps.
pub(crate) struct SubbandSplitter {
    decim: HalfbandDecimator,
    interp: HalfbandInterpolator,
    f0_decim: HalfbandDecimator,
    input_delay: DelayLine,
    /// Second high-rate sample from the previous interpolator call, if any.
    pending_low_full: Option<f64>,
    total_delay: usize,
}

impl SubbandSplitter {
    /// Builds a splitter for 44.1 kHz or 48 kHz mono input.
    pub(crate) fn new(sample_rate: u32) -> Result<Self, &'static str> {
        if sample_rate != 44_100 && sample_rate != 48_000 {
            return Err("sample rate must be 44100 or 48000 Hz");
        }
        let decim = HalfbandDecimator::new();
        let interp = HalfbandInterpolator::new();
        let total_delay = decim.delay_high_samples() + interp.delay_high_samples();
        Ok(Self {
            decim,
            interp,
            f0_decim: HalfbandDecimator::new_f0(),
            input_delay: DelayLine::new(total_delay),
            pending_low_full: None,
            total_delay,
        })
    }

    /// Exact fixed full-rate delay `d` shared by `low_full_rate` and `high_full_rate`.
    pub(crate) fn delay_samples(&self) -> usize {
        self.total_delay
    }

    /// Group delay of `low_half_rate` expressed in full-rate samples.
    pub(crate) fn low_half_rate_delay_samples(&self) -> usize {
        self.decim.delay_high_samples()
    }

    /// End-to-end full-rate delay when unmodified `low_half_rate` is passed through a
    /// matching [`SubbandRecombiner`] (`high_extra_delay = 0`) and summed with the
    /// splitter's already delay-aligned `high_full_rate`.
    ///
    /// Equals [`Self::delay_samples`] (`d = 2M` high-rate samples).
    pub(crate) fn end_to_end_recombine_delay_samples(&self) -> usize {
        self.total_delay
    }

    pub(crate) fn push(&mut self, sample: f64) -> SubbandFrame {
        let delayed = self.input_delay.push(sample);

        let low_half_rate = self.decim.push_sample(sample);
        let mut f0_quarter_rate = None;

        let low_full_rate = if let Some(low) = low_half_rate {
            f0_quarter_rate = self.f0_decim.push_sample(low);
            let [y0, y1] = self.interp.push_low_sample(low);
            debug_assert!(self.pending_low_full.is_none());
            self.pending_low_full = Some(y1);
            y0
        } else {
            // Warm-up before the first decimated sample: FIR histories are zero.
            self.pending_low_full.take().unwrap_or(0.0)
        };

        let high_full_rate = delayed - low_full_rate;
        SubbandFrame {
            low_full_rate,
            high_full_rate,
            low_half_rate,
            f0_quarter_rate,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.decim.reset();
        self.interp.reset();
        self.f0_decim.reset();
        self.input_delay.reset();
        self.pending_low_full = None;
    }
}

/// Upsamples processed 24 kHz low-band samples back to full rate and optionally
/// delay-aligns a high-band residual before summing.
///
/// # Call order / parity
///
/// - [`Self::push_frame`] is the production streaming entry point: call **once per
///   full-rate sample** in lockstep with [`SubbandSplitter::push`]. On samples where
///   `low_half_rate` is `Some`, the even-phase upsample is emitted immediately and the
///   odd-phase value is held for the next call (where `low_half_rate` is `None`). This
///   matches the splitter's emit schedule (first sample has no low; second emits low).
/// - [`Self::push_low`] is the raw 2:1 upsample. Do **not** interleave it with
///   `push_frame` without [`Self::reset`]. When using it manually: on each splitter
///   `Some(low)` take both returned samples, use `[0]` for that full-rate index and
///   `[1]` for the following index.
///
/// End-to-end transparency delay with `high_extra_delay = 0` and unmodified low equals
/// [`SubbandSplitter::end_to_end_recombine_delay_samples`] (`2M` samples).
pub(crate) struct SubbandRecombiner {
    interp: HalfbandInterpolator,
    pending_up: Option<f64>,
    high_delay: DelayLine,
    high_extra_delay: usize,
}

impl SubbandRecombiner {
    /// `high_extra_delay` additional full-rate samples applied to `high_full_rate`
    /// before summing (use `0` when the high band is already aligned by the splitter).
    pub(crate) fn new(high_extra_delay: usize) -> Self {
        Self {
            interp: HalfbandInterpolator::new(),
            pending_up: None,
            high_delay: DelayLine::new(high_extra_delay),
            high_extra_delay,
        }
    }

    /// Production recombination: one full-rate output per full-rate input step.
    pub(crate) fn push_frame(&mut self, low_half_rate: Option<f64>, high_full_rate: f64) -> f64 {
        let low_up = if let Some(low) = low_half_rate {
            let [y0, y1] = self.interp.push_low_sample(low);
            debug_assert!(self.pending_up.is_none());
            self.pending_up = Some(y1);
            y0
        } else {
            self.pending_up.take().unwrap_or(0.0)
        };
        let high = self.high_delay.push(high_full_rate);
        low_up + high
    }

    /// Raw 2:1 upsample without pending-phase or high-band management.
    ///
    /// See the type-level docs for call-order constraints relative to [`Self::push_frame`].
    pub(crate) fn push_low(&mut self, low_sample: f64) -> [f64; 2] {
        self.interp.push_low_sample(low_sample)
    }

    /// Interpolator group delay in full-rate samples (`M`), excluding `high_extra_delay`.
    pub(crate) fn delay_samples(&self) -> usize {
        self.interp.delay_high_samples()
    }

    /// Extra high-band delay configured at construction.
    pub(crate) fn high_extra_delay_samples(&self) -> usize {
        self.high_extra_delay
    }

    pub(crate) fn reset(&mut self) {
        self.interp.reset();
        self.pending_up = None;
        self.high_delay.reset();
    }
}

/// First-order pre-emphasis: `x_p[n] = x[n] - μ x[n-1]`.
pub(crate) struct PreEmphasis {
    mu: f64,
    x1: f64,
}

impl PreEmphasis {
    pub(crate) fn new(mu: f64) -> Result<Self, &'static str> {
        validate_mu(mu)?;
        Ok(Self { mu, x1: 0.0 })
    }

    /// Non-finite inputs are sanitized to `0.0` (same policy as
    /// `PitchShifter::process_block`) so a single `NaN`/`Inf` cannot permanently
    /// poison recursive state that later feeds [`DeEmphasis`].
    pub(crate) fn process(&mut self, x: f64) -> f64 {
        let x = if x.is_finite() { x } else { 0.0 };
        let y = x - self.mu * self.x1;
        self.x1 = x;
        y
    }

    pub(crate) fn reset(&mut self) {
        self.x1 = 0.0;
    }
}

/// First-order de-emphasis: `y[n] = y_p[n] + μ y[n-1]`.
pub(crate) struct DeEmphasis {
    mu: f64,
    y1: f64,
}

impl DeEmphasis {
    pub(crate) fn new(mu: f64) -> Result<Self, &'static str> {
        validate_mu(mu)?;
        Ok(Self { mu, y1: 0.0 })
    }

    /// Non-finite inputs are sanitized to `0.0` (same policy as
    /// `PitchShifter::process_block`) so a single `NaN`/`Inf` cannot permanently
    /// poison the recursive `y[n-1]` state.
    pub(crate) fn process(&mut self, y_p: f64) -> f64 {
        let y_p = if y_p.is_finite() { y_p } else { 0.0 };
        let y = y_p + self.mu * self.y1;
        self.y1 = y;
        y
    }

    pub(crate) fn reset(&mut self) {
        self.y1 = 0.0;
    }
}

fn validate_mu(mu: f64) -> Result<(), &'static str> {
    if mu.is_finite() && (0.0..1.0).contains(&mu) {
        Ok(())
    } else {
        Err("emphasis coefficient mu must be finite and in [0, 1)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FS48: u32 = 48_000;
    const FS441: u32 = 44_100;
    const TOL: f64 = 1e-12;
    const EXPECTED_SINE_RMS: f64 = std::f64::consts::FRAC_1_SQRT_2;

    fn process_all(splitter: &mut SubbandSplitter, input: &[f64]) -> Vec<SubbandFrame> {
        input.iter().map(|&x| splitter.push(x)).collect()
    }

    fn complementary_error(sample_rate: u32, input: &[f64]) -> f64 {
        let mut splitter = SubbandSplitter::new(sample_rate).unwrap();
        let d = splitter.delay_samples();
        let frames = process_all(&mut splitter, input);
        let mut max_err = 0.0_f64;
        for (n, frame) in frames.iter().enumerate() {
            if n < d {
                continue;
            }
            let expected = input[n - d];
            let reconstructed = frame.low_full_rate + frame.high_full_rate;
            assert!(
                reconstructed.is_finite() && expected.is_finite(),
                "non-finite at {n}"
            );
            let err = (reconstructed - expected).abs();
            assert!(err.is_finite(), "err non-finite at {n}");
            if err > max_err {
                max_err = err;
            }
        }
        max_err
    }

    #[test]
    fn complementary_reconstruction_impulse_tones_chirp_noise() {
        for &fs in &[FS48, FS441] {
            let n = 8192;
            let impulse: Vec<f64> = (0..n).map(|i| if i == 64 { 1.0 } else { 0.0 }).collect();
            let err = complementary_error(fs, &impulse);
            assert!(err < TOL, "impulse err {err} at {fs}");

            let multi_tone: Vec<f64> = (0..n)
                .map(|i| {
                    let t = i as f64 / fs as f64;
                    0.4 * (TAU * 220.0 * t).sin()
                        + 0.3 * (TAU * 880.0 * t).sin()
                        + 0.2 * (TAU * 3500.0 * t).sin()
                })
                .collect();
            let err = complementary_error(fs, &multi_tone);
            assert!(err < TOL, "multi-tone err {err} at {fs}");

            let chirp: Vec<f64> = (0..n)
                .map(|i| {
                    let t = i as f64 / fs as f64;
                    let f0 = 100.0;
                    let f1 = 8000.0;
                    let phase = TAU * (f0 * t + 0.5 * (f1 - f0) / (n as f64 / fs as f64) * t * t);
                    0.5 * phase.sin()
                })
                .collect();
            let err = complementary_error(fs, &chirp);
            assert!(err < TOL, "chirp err {err} at {fs}");

            let mut state = 0xC0FFEE_u64;
            let noise: Vec<f64> = (0..n)
                .map(|_| {
                    state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                    ((state >> 33) as f64 / (1u64 << 31) as f64) * 2.0 - 1.0
                })
                .collect();
            let err = complementary_error(fs, &noise);
            assert!(err < TOL, "noise err {err} at {fs}");
        }
    }

    #[test]
    fn round_trip_split_recombine_matches_delayed_input() {
        for &fs in &[FS48, FS441] {
            let n = 4096;
            let input: Vec<f64> = (0..n)
                .map(|i| {
                    let t = i as f64 / fs as f64;
                    0.35 * (TAU * 180.0 * t).sin()
                        + 0.25 * (TAU * 1500.0 * t).sin()
                        + 0.15 * (TAU * 9000.0 * t).sin()
                })
                .collect();

            let mut splitter = SubbandSplitter::new(fs).unwrap();
            let mut recombiner = SubbandRecombiner::new(0);
            let total_delay = splitter.end_to_end_recombine_delay_samples();
            assert_eq!(total_delay, splitter.delay_samples());
            assert_eq!(
                total_delay,
                splitter.low_half_rate_delay_samples() + recombiner.delay_samples()
            );

            let mut max_err = 0.0_f64;
            for (n_idx, &sample) in input.iter().enumerate() {
                let frame = splitter.push(sample);
                let y = recombiner.push_frame(frame.low_half_rate, frame.high_full_rate);
                assert!(y.is_finite(), "non-finite recombine at {n_idx}");
                let complementary = frame.low_full_rate + frame.high_full_rate;
                assert!(
                    (complementary - y).abs() < TOL,
                    "push_frame should match complementary sum at {n_idx}"
                );
                if n_idx >= total_delay {
                    let expected = input[n_idx - total_delay];
                    assert!(expected.is_finite());
                    let err = (y - expected).abs();
                    assert!(err.is_finite());
                    if err > max_err {
                        max_err = err;
                    }
                }
            }
            assert!(
                max_err < TOL,
                "round-trip max err {max_err} (delay {total_delay}) at {fs}"
            );
        }
    }

    #[test]
    fn impulse_alignment_even_and_odd_indices() {
        const D: usize = 2 * FIR_RADIUS; // 46
        assert_eq!(D, 46);
        for impulse_at in [100usize, 101] {
            let n = 512;
            let input: Vec<f64> = (0..n)
                .map(|i| if i == impulse_at { 1.0 } else { 0.0 })
                .collect();
            let mut splitter = SubbandSplitter::new(FS48).unwrap();
            let mut recombiner = SubbandRecombiner::new(0);
            assert_eq!(splitter.delay_samples(), D);

            let mut low_peak_n = 0usize;
            let mut low_peak = 0.0_f64;
            for (i, &sample) in input.iter().enumerate() {
                let frame = splitter.push(sample);
                let y = recombiner.push_frame(frame.low_half_rate, frame.high_full_rate);
                assert!(y.is_finite() && frame.low_full_rate.is_finite());
                let expected = if i >= D { input[i - D] } else { 0.0 };
                assert!(
                    (y - expected).abs() < TOL,
                    "impulse@{impulse_at}: y[{i}]={} != expected {expected}",
                    y
                );
                if frame.low_full_rate.abs() > low_peak.abs() {
                    low_peak = frame.low_full_rate;
                    low_peak_n = i;
                }
            }
            assert_eq!(
                low_peak_n,
                impulse_at + D,
                "low-band reconstruction center must sit at n + {D} (impulse@{impulse_at})"
            );
        }
    }

    #[test]
    fn block_boundaries_are_bit_identical() {
        let n = 2048;
        let input: Vec<f64> = (0..n)
            .map(|i| {
                let t = i as f64 / FS48 as f64;
                0.5 * (TAU * 440.0 * t).sin() + 0.2 * (TAU * 5000.0 * t).sin()
            })
            .collect();

        let contiguous = {
            let mut s = SubbandSplitter::new(FS48).unwrap();
            process_all(&mut s, &input)
        };

        for block in [1usize, 3, 7, 127, 512] {
            let mut s = SubbandSplitter::new(FS48).unwrap();
            let mut out = Vec::with_capacity(n);
            for chunk in input.chunks(block) {
                out.extend(process_all(&mut s, chunk));
            }
            assert_eq!(out.len(), contiguous.len());
            for (i, (a, b)) in out.iter().zip(contiguous.iter()).enumerate() {
                assert_eq!(
                    a.low_full_rate.to_bits(),
                    b.low_full_rate.to_bits(),
                    "low_full mismatch at {i} block {block}"
                );
                assert_eq!(
                    a.high_full_rate.to_bits(),
                    b.high_full_rate.to_bits(),
                    "high_full mismatch at {i} block {block}"
                );
                assert_eq!(
                    a.low_half_rate.map(f64::to_bits),
                    b.low_half_rate.map(f64::to_bits),
                    "low_half mismatch at {i} block {block}"
                );
                assert_eq!(
                    a.f0_quarter_rate.map(f64::to_bits),
                    b.f0_quarter_rate.map(f64::to_bits),
                    "f0 mismatch at {i} block {block}"
                );
            }
        }
    }

    fn tone_rms_splitter(sample_rate: u32, freq: f64, use_low_full: bool, use_f0: bool) -> f64 {
        let n = 16384;
        let skip = 4096;
        let mut splitter = SubbandSplitter::new(sample_rate).unwrap();
        let mut energy = 0.0;
        let mut count = 0usize;
        for i in 0..n {
            let x = (TAU * freq * i as f64 / sample_rate as f64).sin();
            let frame = splitter.push(x);
            if i < skip {
                continue;
            }
            let y = if use_f0 {
                match frame.f0_quarter_rate {
                    Some(v) => v,
                    None => continue,
                }
            } else if use_low_full {
                frame.low_full_rate
            } else {
                match frame.low_half_rate {
                    Some(v) => v,
                    None => continue,
                }
            };
            assert!(y.is_finite(), "non-finite tone sample");
            energy += y * y;
            count += 1;
        }
        assert!(count > 0);
        (energy / count as f64).sqrt()
    }

    fn tone_db(rms: f64) -> f64 {
        assert!(rms.is_finite() && rms >= 0.0);
        if rms == 0.0 {
            return f64::NEG_INFINITY;
        }
        20.0 * (rms / EXPECTED_SINE_RMS).log10()
    }

    #[test]
    fn frequency_selectivity_lowpass_and_f0_band_both_rates() {
        for &fs in &[FS48, FS441] {
            let pass_db = tone_db(tone_rms_splitter(fs, 4000.0, true, false));
            assert!(
                pass_db.abs() < 0.5,
                "4 kHz passband ripple {pass_db} dB at {fs}"
            );

            let pass8_db = tone_db(tone_rms_splitter(fs, 8000.0, true, false));
            assert!(
                pass8_db.abs() < 0.5,
                "8 kHz passband ripple {pass8_db} dB at {fs}"
            );

            let stop_db = tone_db(tone_rms_splitter(fs, 14_000.0, true, false));
            assert!(stop_db < -40.0, "14 kHz stopband only {stop_db} dB at {fs}");
        }
    }

    #[test]
    fn f0_quarter_rate_passband_and_alias_rejection() {
        // Passband flatness across the F0 search range.
        for &fs in &[FS48, FS441] {
            for freq in [70.0, 200.0, 500.0, 1000.0] {
                let db = tone_db(tone_rms_splitter(fs, freq, false, true));
                assert!(
                    db.abs() < 0.1,
                    "f0 pass {freq} Hz ripple {db} dB at {fs} (need < 0.1 dB)"
                );
            }
        }

        // Alias band starting right above quarter-rate Nyquist.
        for &(fs, freqs) in &[
            (FS48, &[6001.0, 6100.0, 7000.0][..]),
            (FS441, &[5513.0, 5600.0][..]),
        ] {
            for &freq in freqs {
                let db = tone_db(tone_rms_splitter(fs, freq, false, true));
                assert!(
                    db < -40.0,
                    "f0 alias {freq} Hz only {db} dB at {fs} (need > 40 dB atten)"
                );
            }
        }
    }

    /// Hann-weighted coherent amplitude via sin/cos correlation (`2|X|/∑w`).
    fn coherent_amplitude(signal: &[f64], sample_rate: f64, freq: f64) -> f64 {
        assert!(!signal.is_empty());
        let n = signal.len();
        let mut re = 0.0_f64;
        let mut im = 0.0_f64;
        let mut w_sum = 0.0_f64;
        for (i, &x) in signal.iter().enumerate() {
            assert!(x.is_finite());
            let w = 0.5 - 0.5 * (TAU * i as f64 / n as f64).cos();
            let phase = TAU * freq * i as f64 / sample_rate;
            re += w * x * phase.cos();
            im += w * x * phase.sin();
            w_sum += w;
        }
        assert!(w_sum > 0.0);
        2.0 * (re * re + im * im).sqrt() / w_sum
    }

    fn amplitude_db(amplitude: f64) -> f64 {
        assert!(amplitude.is_finite() && amplitude >= 0.0);
        if amplitude == 0.0 {
            f64::NEG_INFINITY
        } else {
            20.0 * amplitude.log10()
        }
    }

    fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
        while b != 0 {
            let t = b;
            b = a % b;
            a = t;
        }
        a
    }

    /// Length covering an integer number of cycles at `freq`, at least `min_samples`.
    fn integer_cycle_len(sample_rate: f64, freq: f64, min_samples: usize) -> usize {
        let fs = sample_rate.round() as u64;
        let f = freq.round() as u64;
        assert!(fs > 0 && f > 0);
        let g = gcd_u64(fs, f);
        // n*f = k*fs with gcd(f/g, fs/g)=1 ⇒ n is a multiple of fs/g.
        let step = (fs / g) as usize;
        let m = min_samples.div_ceil(step).max(1);
        m * step
    }

    fn standalone_decimator_coherent_db(freq: f64, sample_rate: f64) -> f64 {
        let out_rate = sample_rate / 2.0;
        // After 2:1 decimation, content above the output Nyquist folds: f → out_rate - f.
        let measure_freq = if freq > out_rate / 2.0 {
            out_rate - freq
        } else {
            freq
        };
        let settle = 2048;
        let measure = integer_cycle_len(out_rate, measure_freq, 4096);
        let mut dec = HalfbandDecimator::new();
        let mut out = Vec::with_capacity(settle + measure);
        let total_in = 2 * (settle + measure);
        for i in 0..total_in {
            let x = (TAU * freq * i as f64 / sample_rate).sin();
            if let Some(y) = dec.push_sample(x) {
                out.push(y);
            }
        }
        assert!(out.len() >= settle + measure);
        let slice = &out[settle..settle + measure];
        amplitude_db(coherent_amplitude(slice, out_rate, measure_freq))
    }

    fn standalone_interpolator_desired_and_image_db(freq: f64, high_rate: f64) -> (f64, f64, f64) {
        let low_rate = high_rate / 2.0;
        let image = low_rate - freq;
        let settle = 1024;
        // Use a length that is an integer number of cycles for both desired and image.
        let len =
            integer_cycle_len(high_rate, freq, 8192).max(integer_cycle_len(high_rate, image, 8192));
        let low_samples = settle + len.div_ceil(2);
        let mut interp = HalfbandInterpolator::new();
        let mut out = Vec::with_capacity(2 * low_samples);
        for i in 0..low_samples {
            let x = (TAU * freq * i as f64 / low_rate).sin();
            let up = interp.push_low_sample(x);
            out.push(up[0]);
            out.push(up[1]);
        }
        let start = 2 * settle;
        assert!(out.len() >= start + len);
        let slice = &out[start..start + len];
        let desired_amp = coherent_amplitude(slice, high_rate, freq);
        let image_amp = coherent_amplitude(slice, high_rate, image);
        (amplitude_db(desired_amp), amplitude_db(image_amp), image)
    }

    #[test]
    fn standalone_decimator_and_interpolator_frequency_response() {
        for &fs in &[FS48, FS441] {
            let fs_f = fs as f64;

            // Decimator anti-alias at both rates: passband near unity, stopband > 40 dB.
            for &pass_hz in &[4_000.0, 8_000.0] {
                let pass_db = standalone_decimator_coherent_db(pass_hz, fs_f);
                assert!(
                    pass_db.abs() < 0.5,
                    "standalone decim {pass_hz} Hz ripple {pass_db} dB at {fs}"
                );
            }
            let stop_db = standalone_decimator_coherent_db(14_000.0, fs_f);
            assert!(
                stop_db < -40.0,
                "standalone decim 14 kHz only {stop_db} dB at {fs}"
            );

            // Interpolator: measure desired tone and its 2× zero-insert image separately.
            // Image sits at fs_low - f = fs_high/2 - f.
            let cases: &[(f64, f64)] = if fs == FS48 {
                &[(4_000.0, 20_000.0), (8_000.0, 16_000.0)]
            } else {
                &[(4_000.0, 18_050.0), (7_500.0, 14_550.0)]
            };
            for &(freq, expect_image) in cases {
                let (desired_db, image_db, image_hz) =
                    standalone_interpolator_desired_and_image_db(freq, fs_f);
                assert!(
                    (image_hz - expect_image).abs() < 1e-9,
                    "image freq {image_hz} != {expect_image} at {fs}"
                );
                assert!(
                    desired_db.abs() < 0.5,
                    "standalone interp desired {freq} Hz gain {desired_db} dB at {fs}"
                );
                assert!(
                    image_db < -40.0 || image_db - desired_db < -40.0,
                    "standalone interp image {image_hz} Hz only {image_db} dB \
                     (desired {desired_db} dB) at {fs}"
                );
            }
        }
    }

    #[test]
    fn pre_de_emphasis_round_trip_recurrence_and_nonfinite() {
        for &mu in &[0.0, 0.5, 0.97, 0.999] {
            let mut pre = PreEmphasis::new(mu).unwrap();
            let mut de = DeEmphasis::new(mu).unwrap();
            let mut x1 = 0.0_f64;
            let mut y1 = 0.0_f64;
            let mut max_err = 0.0_f64;
            for i in 0..2048 {
                let x = (TAU * 337.0 * i as f64 / FS48 as f64).sin() * 0.7;
                assert!(x.is_finite());

                let xp_expected = x - mu * x1;
                let xp = pre.process(x);
                assert!(xp.is_finite());
                assert!(
                    (xp - xp_expected).abs() < TOL,
                    "pre recurrence mismatch at {i}"
                );
                x1 = x;

                let y_expected = xp + mu * y1;
                let y = de.process(xp);
                assert!(y.is_finite());
                assert!(
                    (y - y_expected).abs() < TOL,
                    "de recurrence mismatch at {i}"
                );
                y1 = y;

                let err = (y - x).abs();
                assert!(err.is_finite());
                if err > max_err {
                    max_err = err;
                }
            }
            assert!(max_err < TOL, "mu={mu} round-trip err {max_err}");
        }

        for mu in [f64::NAN, -0.1, 1.0, 1.5] {
            assert!(PreEmphasis::new(mu).is_err(), "pre should reject {mu}");
            assert!(DeEmphasis::new(mu).is_err(), "de should reject {mu}");
        }

        // Non-finite input must not poison subsequent finite samples.
        let mut pre = PreEmphasis::new(0.97).unwrap();
        let mut de = DeEmphasis::new(0.97).unwrap();
        let _ = pre.process(0.5);
        let _ = de.process(0.5);
        let poisoned_pre = pre.process(f64::NAN);
        let poisoned_de = de.process(f64::INFINITY);
        assert!(poisoned_pre.is_finite());
        assert!(poisoned_de.is_finite());
        let recovered_pre = pre.process(0.25);
        let recovered_de = de.process(0.25);
        assert!(recovered_pre.is_finite());
        assert!(recovered_de.is_finite());
        // Fresh filters fed the sanitized sequence [0.5, 0.0, 0.25] must match.
        let mut pre2 = PreEmphasis::new(0.97).unwrap();
        let mut de2 = DeEmphasis::new(0.97).unwrap();
        let _ = pre2.process(0.5);
        let _ = de2.process(0.5);
        let _ = pre2.process(0.0);
        let _ = de2.process(0.0);
        assert_eq!(recovered_pre.to_bits(), pre2.process(0.25).to_bits());
        assert_eq!(recovered_de.to_bits(), de2.process(0.25).to_bits());
    }

    #[test]
    fn splitter_rejects_invalid_sample_rate() {
        assert!(SubbandSplitter::new(0).is_err());
        assert!(SubbandSplitter::new(16_000).is_err());
        assert!(SubbandSplitter::new(FS48).is_ok());
        assert!(SubbandSplitter::new(FS441).is_ok());
    }

    #[test]
    fn delays_match_fir_radius_budget() {
        let splitter = SubbandSplitter::new(FS48).unwrap();
        let recombiner = SubbandRecombiner::new(0);
        assert_eq!(splitter.low_half_rate_delay_samples(), FIR_RADIUS);
        assert_eq!(recombiner.delay_samples(), FIR_RADIUS);
        assert_eq!(recombiner.high_extra_delay_samples(), 0);
        assert_eq!(splitter.delay_samples(), 2 * FIR_RADIUS);
        assert_eq!(F0_FIR_RADIUS, 47);
        assert!((FIR_RADIUS as f64) / FS48 as f64 * 1000.0 < 0.5);
    }

    #[test]
    fn decimator_interpolator_dc_unity_and_reset() {
        let mut dec = HalfbandDecimator::new();
        let mut interp = HalfbandInterpolator::new();
        let mut last_low = 0.0;
        for i in 0..512 {
            if let Some(y) = dec.push_sample(1.0) {
                last_low = y;
                let up = interp.push_low_sample(y);
                if i > 128 {
                    assert!(y.is_finite() && up[0].is_finite() && up[1].is_finite());
                    assert!((y - 1.0).abs() < TOL, "dec DC {y}");
                    assert!((up[0] - 1.0).abs() < TOL, "interp even {}", up[0]);
                    assert!((up[1] - 1.0).abs() < TOL, "interp odd {}", up[1]);
                }
            }
        }
        assert!((last_low - 1.0).abs() < TOL);

        // Direct DC into the interpolator: both phases exactly 1 within 1e-12.
        let mut interp_dc = HalfbandInterpolator::new();
        for i in 0..256 {
            let up = interp_dc.push_low_sample(1.0);
            if i > 64 {
                assert!((up[0] - 1.0).abs() < TOL, "even phase DC {}", up[0]);
                assert!((up[1] - 1.0).abs() < TOL, "odd phase DC {}", up[1]);
            }
        }

        dec.reset();
        interp.reset();
        let mut fresh_dec = HalfbandDecimator::new();
        let mut fresh_interp = HalfbandInterpolator::new();
        for x in [0.0, 1.0, -0.5, 0.25, 0.0, 0.0] {
            let a = dec.push_sample(x);
            let b = fresh_dec.push_sample(x);
            assert_eq!(a.map(f64::to_bits), b.map(f64::to_bits));
            if let (Some(la), Some(lb)) = (a, b) {
                let ua = interp.push_low_sample(la);
                let ub = fresh_interp.push_low_sample(lb);
                assert_eq!(ua[0].to_bits(), ub[0].to_bits());
                assert_eq!(ua[1].to_bits(), ub[1].to_bits());
            }
        }

        let mut splitter = SubbandSplitter::new(FS48).unwrap();
        let mut recombiner = SubbandRecombiner::new(0);
        for _ in 0..32 {
            let frame = splitter.push(0.25);
            let _ = recombiner.push_frame(frame.low_half_rate, frame.high_full_rate);
        }
        splitter.reset();
        recombiner.reset();
        let mut fresh = SubbandSplitter::new(FS48).unwrap();
        for x in [0.0, 1.0, -0.25] {
            let a = splitter.push(x);
            let b = fresh.push(x);
            assert_eq!(a.low_full_rate.to_bits(), b.low_full_rate.to_bits());
            assert_eq!(a.high_full_rate.to_bits(), b.high_full_rate.to_bits());
        }

        let mut pre = PreEmphasis::new(0.97).unwrap();
        let mut de = DeEmphasis::new(0.97).unwrap();
        for _ in 0..16 {
            let y = de.process(pre.process(0.5));
            assert!(y.is_finite());
        }
        pre.reset();
        de.reset();
        assert_eq!(pre.process(1.0).to_bits(), 1.0_f64.to_bits());
        assert_eq!(de.process(1.0).to_bits(), 1.0_f64.to_bits());
    }
}
