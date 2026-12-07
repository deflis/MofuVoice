//! Streaming PVSOLA time stretching followed by pitch-rate resampling.
//!
//! The phase vocoder advances by a fixed synthesis hop while its analysis hop
//! follows the requested time scale. Every few frames the current analysis and
//! synthesis spectra are cross-correlated at length 2N per Kraft et al.
//! (DAFx-12 §3.1 eqs. 14–18), with window-autocorrelation compensation and
//! drift-steered selection, so the phase reset matches the paper rather than
//! Moinet’s temporary-lookahead correlation. Formant correction stays on the
//! cepstral path. All storage is allocated at construction; the audio callback
//! does no I/O.
use crate::dsp::{complex::Complex, fft::Fft, formant_math, phase, window::hann};
use std::f64::consts::{PI, TAU};

use crate::dsp::sinc::{fill_kernels, select_dot, Dot as ResampleDot, PHASES as RESAMPLE_PHASES};

const FRAME: usize = 1024;
const HOP: usize = FRAME / 4;
const RESET_EVERY: usize = 4;
/// Kraft §3.1 asymmetric shift limits: Tl = -2 Rs, Th = +Rs.
const SHIFT_NEG: usize = 2 * HOP;
const SHIFT_POS: usize = HOP;
const RESAMPLE_RADIUS: usize = 32;
const RESAMPLE_TAPS: usize = 2 * RESAMPLE_RADIUS + 1;
const KERNEL_STRIDE: usize = (RESAMPLE_PHASES + 1) * RESAMPLE_TAPS;
/// Precomputed anti-alias tables for ratio 1.0..=2.0. Pitch-down shares index 0.
/// Built at construction so smooth pitch ramps never rebuild sincs in the callback.
const CUTOFF_TABLES: usize = 33;
/// Zero-padded 2N FFT for linear correlation of length-N frames (Kraft eq. 14).
const CORRELATION_SIZE: usize = 2 * FRAME;
const RING: usize = 16384;
const CEPSTRUM_CUTOFF: usize = 48;
/// Buffer depth required for Kraft §3.1 correctness: at ratio=0.5 the reader
/// must stay behind the full negative search skirt (`SHIFT_NEG`), one synthesis
/// hop, the resampler radius, and one extra hop of margin after the 2×
/// input/output conversion. Sized so `Δn` search stays accurate, not to minimize delay.
pub(crate) const LATENCY: usize = FRAME + 2 * (SHIFT_NEG + HOP + RESAMPLE_RADIUS) + 2 * HOP;
const _: () = assert!(LATENCY == 3136);
const _: () = assert!(LATENCY >= FRAME + 2 * (SHIFT_NEG + HOP + RESAMPLE_RADIUS));
const _: () = assert!(CORRELATION_SIZE == 2048);
/// Steady-state Hann^2 COLA weight at 75% overlap (`HOP = FRAME/4`).
const COLA_WEIGHT: f64 = 1.5;

pub(crate) struct PvsOla {
    fft: Fft,
    correlation_fft: Fft,
    vector_math: bool,
    math_precision: crate::pitch::MathPrecision,
    correlation_output: Box<[Complex; CORRELATION_SIZE]>,
    correlation_input: Box<[Complex; CORRELATION_SIZE]>,
    /// K(m) = max(Zw(m), Zw(N/3)) window-autocorrelation compensation (Kraft eqs. 15–16).
    window_norm: Box<[f64; CORRELATION_SIZE]>,
    /// Last vocoded time-domain frame yc, kept for §3.1 spectral correlation.
    synthesis_frame: Box<[f64; FRAME]>,
    input: Box<[f64; RING]>,
    output: Box<[f64; RING]>,
    weight: Box<[f64; RING]>,
    /// `output / weight` for samples with coverage; zeros elsewhere. Lets the
    /// pitch-rate read avoid a division on every sinc tap.
    normalized: Box<[f64; RING]>,
    window: Box<[f64; FRAME]>,
    /// Pre-reset Hann^2 overlap sum e(n) = sum_{k=1..3} w^2(n + k*HOP),
    /// matching Moinet & Dutoit (DAFx-2011) so old frames fade smoothly to 0 at FRAME - HOP.
    reset_envelope: Box<[f64; FRAME]>,
    frame: Box<[Complex; FRAME]>,
    previous_phase: Box<[f64; FRAME]>,
    synthesis_phase: Box<[f64; FRAME]>,
    magnitude: Box<[f64; FRAME]>,
    current_phase: Box<[f64; FRAME]>,
    envelope: Box<[f64; FRAME]>,
    /// Polyphase windowed-sinc kernels for every cutoff table. Filled once at
    /// construction; the callback only swaps the active table index.
    kernels: Box<[f64]>,
    kernel_table: usize,
    resample_dot: ResampleDot,
    preserve_formants: bool,
    formant_ratio: f64,
    previous_valid: bool,
    previous_analysis_position: f64,
    input_clock: usize,
    analysis_position: f64,
    synthesis_position: usize,
    frames_since_reset: usize,
    /// Cumulated synthesis drift ΔT relative to the unshifted timeline (Kraft §3.1).
    synthesis_offset: f64,
    reset_target: Option<usize>,
    reset_input_position: f64,
    reset_nominal_position: f64,
    ratio: f64,
    read_position: f64,
    delayed_samples: usize,
    clear_until: usize,
}

impl PvsOla {
    pub fn set_math_precision(&mut self, precision: crate::pitch::MathPrecision) {
        self.math_precision = precision;
    }
    pub fn new(ratio: f64, preserve_formants: bool, formant_ratio: f64) -> Self {
        assert!(ratio.is_finite() && (0.5..=2.0).contains(&ratio));
        let window = Box::new(std::array::from_fn(|i| hann(i, FRAME)));
        let reset_envelope = Box::new(std::array::from_fn(|i| {
            let mut sum = 0.0;
            let mut shift = HOP;
            while shift < FRAME {
                if i + shift < FRAME {
                    let w = window[i + shift];
                    sum += w * w;
                }
                shift += HOP;
            }
            sum
        }));
        let correlation_fft = Fft::new(CORRELATION_SIZE);
        let window_norm = {
            let mut spectrum = [Complex::default(); CORRELATION_SIZE];
            for i in 0..FRAME {
                spectrum[i].re = window[i];
            }
            correlation_fft.forward(&mut spectrum);
            for bin in &mut spectrum {
                let power = bin.re * bin.re + bin.im * bin.im;
                *bin = Complex { re: power, im: 0.0 };
            }
            correlation_fft.inverse(&mut spectrum);
            let floor = spectrum[FRAME / 3].re;
            Box::new(std::array::from_fn(|i| spectrum[i].re.max(floor)))
        };
        let mut kernels = vec![0.0; CUTOFF_TABLES * KERNEL_STRIDE].into_boxed_slice();
        for table in 0..CUTOFF_TABLES {
            fill_resample_kernels(
                &mut kernels[table * KERNEL_STRIDE..(table + 1) * KERNEL_STRIDE],
                cutoff_for_table(table),
            );
        }
        Self {
            math_precision: crate::pitch::MathPrecision::Standard,
            fft: Fft::new(FRAME),
            vector_math: {
                #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
                {
                    std::is_x86_feature_detected!("avx2")
                }
                #[cfg(target_arch = "aarch64")]
                {
                    std::arch::is_aarch64_feature_detected!("neon")
                }
                #[cfg(not(any(
                    target_arch = "x86",
                    target_arch = "x86_64",
                    target_arch = "aarch64"
                )))]
                {
                    false
                }
            },
            correlation_fft,
            correlation_output: Box::new([Complex::default(); CORRELATION_SIZE]),
            correlation_input: Box::new([Complex::default(); CORRELATION_SIZE]),
            window_norm,
            synthesis_frame: Box::new([0.0; FRAME]),
            input: Box::new([0.0; RING]),
            output: Box::new([0.0; RING]),
            weight: Box::new([0.0; RING]),
            normalized: Box::new([0.0; RING]),
            window,
            reset_envelope,
            frame: Box::new([Complex::default(); FRAME]),
            previous_phase: Box::new([0.0; FRAME]),
            synthesis_phase: Box::new([0.0; FRAME]),
            magnitude: Box::new([0.0; FRAME]),
            current_phase: Box::new([0.0; FRAME]),
            envelope: Box::new([0.0; FRAME]),
            kernels,
            kernel_table: cutoff_table_index(ratio),
            resample_dot: select_dot(),
            preserve_formants,
            formant_ratio,
            previous_valid: false,
            previous_analysis_position: 0.0,
            input_clock: 0,
            analysis_position: 0.0,
            synthesis_position: 0,
            frames_since_reset: 0,
            synthesis_offset: 0.0,
            reset_target: None,
            reset_input_position: 0.0,
            reset_nominal_position: 0.0,
            ratio,
            read_position: 0.0,
            delayed_samples: 0,
            clear_until: 0,
        }
    }

    /// Discard queued audio when returning to the exact neutral bypass.
    /// Reuse the allocated buffers so reactivation never allocates in a callback.
    pub fn reset(&mut self) {
        if self.input_clock == 0 {
            return;
        }
        self.input.fill(0.0);
        self.output.fill(0.0);
        self.weight.fill(0.0);
        self.normalized.fill(0.0);
        self.synthesis_frame.fill(0.0);
        self.previous_valid = false;
        self.previous_analysis_position = 0.0;
        self.input_clock = 0;
        self.analysis_position = 0.0;
        self.synthesis_position = 0;
        self.frames_since_reset = 0;
        self.synthesis_offset = 0.0;
        self.reset_target = None;
        self.reset_input_position = 0.0;
        self.reset_nominal_position = 0.0;
        self.read_position = 0.0;
        self.delayed_samples = 0;
        self.clear_until = 0;
    }

    pub fn ready(&self) -> bool {
        self.delayed_samples >= LATENCY
    }

    pub fn push(
        &mut self,
        sample: f64,
        ratio: f64,
        preserve_formants: bool,
        formant_ratio: f64,
    ) -> f64 {
        assert!(ratio.is_finite() && (0.5..=2.0).contains(&ratio));
        assert!(formant_ratio.is_finite() && (0.5..=2.0).contains(&formant_ratio));
        self.ratio = ratio;
        self.preserve_formants = preserve_formants;
        self.formant_ratio = formant_ratio;
        self.kernel_table = cutoff_table_index(ratio);
        self.input[self.input_clock % RING] = sample;
        self.input_clock += 1;
        self.generate_available_frames();

        if self.delayed_samples < LATENCY {
            self.delayed_samples += 1;
            return 0.0;
        }
        let position = self.read_position;
        self.read_position += self.ratio;
        let output = self.resample(position);
        let safe_until = (position.floor() as usize).saturating_sub(RESAMPLE_RADIUS);
        while self.clear_until < safe_until {
            let index = self.clear_until % RING;
            self.output[index] = 0.0;
            self.weight[index] = 0.0;
            self.normalized[index] = 0.0;
            self.clear_until += 1;
        }
        output
    }

    #[inline(always)]
    fn refresh_normalized(&mut self, index: usize) {
        // Floor the divisor at the steady COLA weight so incomplete startup
        // overlaps (tiny w^2 at the frame edges) cannot amplify leakage into
        // huge normalized samples before the overlap sum reaches 1.5.
        let weight = self.weight[index].max(COLA_WEIGHT);
        self.normalized[index] = if self.weight[index] > 1e-12 {
            self.output[index] / weight
        } else {
            0.0
        };
    }

    fn generate_available_frames(&mut self) {
        loop {
            if self.analysis_position.ceil() as usize + FRAME > self.input_clock {
                return;
            }
            let frame_synthesis = self.synthesis_position;
            let frame_analysis = self.analysis_position;
            self.vocode_frame(frame_synthesis);
            for i in 0..FRAME {
                self.synthesis_frame[i] = self.frame[i].re;
            }
            self.analysis_position += HOP as f64 / self.ratio;
            self.synthesis_position += HOP;
            self.frames_since_reset += 1;
            if self.frames_since_reset < RESET_EVERY {
                continue;
            }
            // Kraft §3.1: tc is the actual synthesis origin of yc. Track the
            // unshifted timeline separately as ΔT = synthesis_offset.
            self.reset_nominal_position = frame_synthesis as f64 - self.synthesis_offset;
            self.reset_target = Some(frame_synthesis);
            self.reset_input_position = frame_analysis;
            if self.reset_from_input_frame() {
                self.frames_since_reset = 0;
            }
            // If postponed, keep frames_since_reset >= RESET_EVERY and retry
            // on the next vocoded frame (Kraft §3.1).
        }
    }

    // Both regular frames and correlation resets use the same spectral analysis.
    // Dispatch is detected once at construction; buffers are reused in callbacks.
    fn analyze_spectrum(&mut self) {
        phase::angles(
            &self.frame[..],
            &mut self.current_phase[..],
            self.vector_math && self.math_precision == crate::pitch::MathPrecision::Standard,
        );
        Complex::magnitudes(&self.frame[..], &mut self.magnitude[..]);
    }

    // Reuse the envelope buffer as log-magnitude scratch; no callback allocation.
    // Regular frames and correlation resets use the same formant analysis.
    fn analyze_envelope(&mut self, vector: bool) {
        if self.preserve_formants && (self.ratio != 1.0 || self.formant_ratio != 1.0) {
            formant_math::log(
                &self.magnitude[..],
                &mut self.envelope[..],
                vector && self.math_precision == crate::pitch::MathPrecision::Standard,
            );
            for bin in 0..FRAME {
                self.frame[bin] = Complex {
                    re: self.envelope[bin],
                    im: 0.0,
                };
            }
            self.fft.inverse(&mut self.frame[..]);
            self.frame[CEPSTRUM_CUTOFF + 1..FRAME - CEPSTRUM_CUTOFF].fill(Complex::default());
            self.fft.forward(&mut self.frame[..]);
            for bin in 0..FRAME {
                self.envelope[bin] = self.frame[bin].re;
            }
        } else {
            self.envelope.fill(0.0);
        }
    }

    fn vocode_frame(&mut self, output_start: usize) {
        for i in 0..FRAME {
            let position = self.analysis_position + i as f64;
            let base = position.floor() as usize;
            let fraction = position - base as f64;
            let a = self.input[base % RING];
            let b = self.input[(base + 1) % RING];
            self.frame[i] = Complex {
                re: (a + (b - a) * fraction) * self.window[i],
                im: 0.0,
            };
        }
        self.fft.forward(&mut self.frame[..]);
        // The previous frame scheduled this position before the live ratio
        // changed. Estimate frequency from the actual distance between frames.
        let alpha = if self.previous_valid {
            self.analysis_position - self.previous_analysis_position
        } else {
            HOP as f64 / self.ratio
        };
        let stretch = HOP as f64 / alpha;
        self.analyze_spectrum();
        self.analyze_envelope(self.vector_math);
        // Advance only positive-frequency phases. Using FRAME-k for the
        // negative bin adds whole turns at fractional analysis hops and breaks
        // conjugate symmetry, discarding signal energy in the inverse FFT.
        for bin in 0..=FRAME / 2 {
            let phase = self.current_phase[bin];
            let omega = std::f64::consts::TAU * bin as f64 / FRAME as f64;
            if self.previous_valid {
                let delta = wrap(phase - self.previous_phase[bin] - omega * alpha);
                self.synthesis_phase[bin] += omega * HOP as f64 + delta * stretch;
            } else {
                self.synthesis_phase[bin] = phase;
            }
            self.previous_phase[bin] = phase;
            let raw_bin = if bin <= FRAME / 2 { bin } else { FRAME - bin };
            let target_bin =
                (raw_bin as f64 * self.ratio / self.formant_ratio).clamp(0.0, FRAME as f64 / 2.0);
            let lower = target_bin.floor() as usize;
            let upper = (lower + 1).min(FRAME / 2);
            let fraction = target_bin - lower as f64;
            let target_envelope =
                self.envelope[lower] * (1.0 - fraction) + self.envelope[upper] * fraction;
            let formant_gain = if self.preserve_formants {
                (target_envelope - self.envelope[raw_bin])
                    .clamp(-2.0, 2.0)
                    .exp()
            } else {
                1.0
            };
            self.frame[bin] = Complex::polar(
                self.magnitude[bin] * formant_gain,
                self.synthesis_phase[bin],
            );
        }
        self.frame[0].im = 0.0;
        self.frame[FRAME / 2].im = 0.0;
        for bin in 1..FRAME / 2 {
            self.frame[FRAME - bin] = Complex {
                re: self.frame[bin].re,
                im: -self.frame[bin].im,
            };
        }
        self.previous_analysis_position = self.analysis_position;
        self.previous_valid = true;
        self.fft.inverse(&mut self.frame[..]);
        for i in 0..FRAME {
            let index = (output_start + i) % RING;
            let window = self.window[i];
            self.output[index] += self.frame[i].re * window;
            self.weight[index] += window * window;
            self.refresh_normalized(index);
        }
    }

    /// Build the (optionally formant-corrected) reset frame in `self.frame`
    /// while leaving vocoder phases untouched until a valid offset is chosen.
    fn prepare_reset_frame(&mut self, input_start: usize) {
        for i in 0..FRAME {
            self.frame[i] = Complex {
                re: self.input[(input_start + i) % RING] * self.window[i],
                im: 0.0,
            };
        }
        self.fft.forward(&mut self.frame[..]);
        self.analyze_spectrum();
        self.analyze_envelope(self.vector_math);
        for bin in 0..=FRAME / 2 {
            let target_bin =
                (bin as f64 * self.ratio / self.formant_ratio).clamp(0.0, FRAME as f64 / 2.0);
            let lower = target_bin.floor() as usize;
            let upper = (lower + 1).min(FRAME / 2);
            let fraction = target_bin - lower as f64;
            let target = self.envelope[lower] * (1.0 - fraction) + self.envelope[upper] * fraction;
            let gain = if self.preserve_formants {
                (target - self.envelope[bin]).clamp(-2.0, 2.0).exp()
            } else {
                1.0
            };
            let phase = self.current_phase[bin];
            self.frame[bin] = Complex::polar(self.magnitude[bin] * gain, phase);
        }
        self.frame[0].im = 0.0;
        self.frame[FRAME / 2].im = 0.0;
        for bin in 1..FRAME / 2 {
            self.frame[FRAME - bin] = Complex {
                re: self.frame[bin].re,
                im: -self.frame[bin].im,
            };
        }
        self.fft.inverse(&mut self.frame[..]);
    }

    #[inline]
    fn correlation_lag_index(lag: isize) -> usize {
        if lag >= 0 {
            lag as usize
        } else {
            (CORRELATION_SIZE as isize + lag) as usize
        }
    }

    /// Kraft §3.1 eq. (14)–(18): 2N spectral cross-correlation of xc and yc,
    /// compensated by K(m) and biased with a drift-tracking sine window.
    fn correlate_reset_spectra(&mut self) {
        self.correlation_input.fill(Complex::default());
        self.correlation_output.fill(Complex::default());
        for i in 0..FRAME {
            self.correlation_input[i].re = self.frame[i].re;
            self.correlation_output[i].re = self.synthesis_frame[i];
        }
        self.correlation_fft
            .forward(&mut self.correlation_input[..]);
        self.correlation_fft
            .forward(&mut self.correlation_output[..]);
        for i in 0..CORRELATION_SIZE {
            let x = self.correlation_input[i];
            self.correlation_output[i] = self.correlation_output[i].mul(Complex {
                re: x.re,
                im: -x.im,
            });
        }
        self.correlation_fft
            .inverse(&mut self.correlation_output[..]);
    }

    fn biased_correlation_score(&self, lag: isize) -> f64 {
        // Sine-window bounds already encode ΔT ∈ (Tl, Th) via
        // kl = ΔT0 - L/2 - ΔT and kh = ΔT0 + L/2 - ΔT (Kraft eqs. 17–18).
        let drift = self.synthesis_offset;
        let drift_target = -0.5 * HOP as f64;
        let length = (SHIFT_NEG + SHIFT_POS) as f64;
        let kl = drift_target - length * 0.5 - drift;
        let kh = drift_target + length * 0.5 - drift;
        let lag_f = lag as f64;
        if lag_f <= kl || lag_f >= kh {
            return f64::NEG_INFINITY;
        }
        let index = Self::correlation_lag_index(lag);
        let compensated = self.correlation_output[index].re / self.window_norm[index];
        // A negative compensated score times a near-zero sine-window edge can
        // beat a more-negative center score and pin Δn at Tl/Th; drop negatives.
        if compensated <= 0.0 {
            return f64::NEG_INFINITY;
        }
        let window = ((lag_f - kl) * PI / length).sin();
        compensated * window
    }

    /// Kraft eq. (18): plain argmax of the drift-steered score.
    /// Exact numeric ties prefer the sine-window center (ΔT0 − ΔT), not lag 0.
    fn find_reset_offset(&self, minimum_absolute_start: usize, target: usize) -> Option<isize> {
        let preferred_lag = -0.5 * HOP as f64 - self.synthesis_offset;
        let mut best_offset = 0_isize;
        let mut best_score = f64::NEG_INFINITY;
        let mut found = false;
        for offset in -(SHIFT_NEG as isize)..=SHIFT_POS as isize {
            if target as isize + offset < minimum_absolute_start as isize {
                continue;
            }
            let score = self.biased_correlation_score(offset);
            if !score.is_finite() {
                continue;
            }
            let closer_to_preferred =
                (offset as f64 - preferred_lag).abs() < (best_offset as f64 - preferred_lag).abs();
            if !found
                || score > best_score + 1e-12
                || ((score - best_score).abs() <= 1e-12 && closer_to_preferred)
            {
                best_score = score;
                best_offset = offset;
                found = true;
            }
        }
        if found && best_score > 0.0 {
            Some(best_offset)
        } else {
            None
        }
    }

    /// Returns `true` when a reset was applied. `false` means postpone (Kraft).
    fn reset_from_input_frame(&mut self) -> bool {
        let target = match self.reset_target {
            Some(target) => target,
            None => return false,
        };
        let input_start = self.reset_input_position.round() as usize;
        // Samples through the previous fractional read's kernel support have
        // already contributed to emitted audio and cannot be replaced.
        let minimum_start = if self.read_position > 0.0 {
            (self.read_position + RESAMPLE_RADIUS as f64).ceil() as usize
        } else {
            0
        };
        self.prepare_reset_frame(input_start);
        self.correlate_reset_spectra();
        let best_offset = match self.find_reset_offset(minimum_start, target) {
            Some(offset) => offset,
            None => {
                // Postpone: keep yc and retry on the next frame.
                return false;
            }
        };
        self.reset_target = None;
        let start = (target as isize + best_offset).max(0) as usize;
        // Discard any synthesis past the reset COLA span (yc tail beyond the
        // retained e(n) region), including when the previous attempt postponed.
        let clear_end = self.synthesis_position + FRAME - HOP;
        for absolute in start + FRAME - HOP..clear_end {
            let index = absolute % RING;
            self.output[index] = 0.0;
            self.weight[index] = 0.0;
            self.normalized[index] = 0.0;
        }
        for bin in 0..=FRAME / 2 {
            let phase = self.current_phase[bin];
            self.previous_phase[bin] = phase;
            self.synthesis_phase[bin] = phase;
        }
        for i in 0..FRAME {
            let index = (start + i) % RING;
            let old_weight = self.reset_envelope[i];
            let w2 = self.window[i] * self.window[i];
            let input = self.frame[i].re * self.window[i];
            // Retain only the pre-reset overlap envelope e(n) before adding the
            // reset frame, keeping total COLA weight constant at 1.5 and fading
            // old content smoothly to 0 at `start + FRAME - HOP`.
            // Use the true weight here (Kraft §3.1 e(n) > 1e-3 guard): the
            // COLA floor in `refresh_normalized` protects the resampler, but
            // would under-estimate incomplete yc tails when Δn ≥ 0.
            let (old_output, retained_weight) = if old_weight > 0.0 && self.weight[index] > 1e-3 {
                (
                    (self.output[index] / self.weight[index]) * old_weight,
                    old_weight,
                )
            } else {
                (0.0, 0.0)
            };
            self.output[index] = old_output + input;
            self.weight[index] = retained_weight + w2;
            self.refresh_normalized(index);
        }
        self.previous_analysis_position = input_start as f64;
        self.analysis_position = input_start as f64 + HOP as f64 / self.ratio;
        self.synthesis_position = start + HOP;
        // Keep the displacement from the nominal timeline, including the
        // fractional analysis position rounded to the inserted input frame.
        let rounding = input_start as f64 - self.reset_input_position;
        self.synthesis_offset =
            start as f64 - (self.reset_nominal_position + rounding * self.ratio);

        self.previous_valid = true;
        true
    }

    fn resample(&self, position: f64) -> f64 {
        let center = position.floor() as isize;
        let phase = (position - center as f64) * RESAMPLE_PHASES as f64;
        let index = phase.floor() as usize;
        let fraction = phase - index as f64;
        let base = self.kernel_table * KERNEL_STRIDE;
        let lower = &self.kernels[base + index * RESAMPLE_TAPS..base + (index + 1) * RESAMPLE_TAPS];
        let upper =
            &self.kernels[base + (index + 1) * RESAMPLE_TAPS..base + (index + 2) * RESAMPLE_TAPS];
        let first = center - RESAMPLE_RADIUS as isize;
        if first < 0 {
            let mut value = 0.0;
            for tap in 0..RESAMPLE_TAPS {
                let sample_position = first + tap as isize;
                if sample_position < 0 {
                    continue;
                }
                let kernel = lower[tap] + fraction * (upper[tap] - lower[tap]);
                value += kernel * self.normalized[sample_position as usize % RING];
            }
            return value;
        }
        let start = first as usize % RING;
        if start + RESAMPLE_TAPS <= RING {
            (self.resample_dot)(
                &self.normalized[start..start + RESAMPLE_TAPS],
                lower,
                upper,
                fraction,
            )
        } else {
            let head = RING - start;
            (self.resample_dot)(
                &self.normalized[start..],
                &lower[..head],
                &upper[..head],
                fraction,
            ) + (self.resample_dot)(
                &self.normalized[..RESAMPLE_TAPS - head],
                &lower[head..],
                &upper[head..],
                fraction,
            )
        }
    }
}

fn cutoff_table_index(ratio: f64) -> usize {
    if ratio <= 1.0 {
        0
    } else {
        let t = ((ratio - 1.0) / 1.0).clamp(0.0, 1.0);
        (t * (CUTOFF_TABLES - 1) as f64).round() as usize
    }
}

fn cutoff_for_table(index: usize) -> f64 {
    let ratio = 1.0 + index as f64 / (CUTOFF_TABLES - 1) as f64;
    0.45 / ratio
}

fn fill_resample_kernels(kernels: &mut [f64], cutoff: f64) {
    fill_kernels(
        kernels,
        RESAMPLE_RADIUS,
        RESAMPLE_RADIUS as f64 + 1.0,
        cutoff,
    );
}

fn wrap(phase: f64) -> f64 {
    (phase + PI).rem_euclid(TAU) - PI
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "manual release benchmark"]
    fn benchmark_formant_analysis() {
        use std::{hint::black_box, time::Instant};
        for semitones in [-12.0, -3.0, 0.0, 3.0, 7.0, 12.0] {
            let ratio = 2.0_f64.powf(semitones / 12.0);
            let mut dsp = PvsOla::new(ratio, true, 1.1);
            for (i, value) in dsp.magnitude.iter_mut().enumerate() {
                *value = 0.001 + (i as f64 * 0.17).sin().abs();
            }
            let mut times = [Vec::new(), Vec::new()];
            for round in 0..9 {
                for mode in [round % 2, 1 - round % 2] {
                    let start = Instant::now();
                    for _ in 0..2000 {
                        let vector = mode == 1 && dsp.vector_math;
                        black_box(&mut dsp).analyze_envelope(vector);
                    }
                    times[mode].push(start.elapsed().as_secs_f64() * 1e6 / 2000.0);
                }
            }
            for values in &mut times {
                values.sort_by(f64::total_cmp);
            }
            eprintln!("PVSOLA envelope pitch={semitones:+}: scalar_log={:.2}us vector_log={:.2}us speedup={:.2}x", times[0][4], times[1][4], times[0][4] / times[1][4]);
        }
    }

    #[test]
    fn accurate_envelope_uses_scalar_log_even_with_simd_available() {
        let mut scalar = PvsOla::new(1.3, true, 1.1);
        let mut accurate = PvsOla::new(1.3, true, 1.1);
        accurate.set_math_precision(crate::pitch::MathPrecision::Accurate);
        for i in 0..FRAME {
            let magnitude = [0.0, 1e-15, 0.1, 1.0, 100.0][i % 5];
            scalar.magnitude[i] = magnitude;
            accurate.magnitude[i] = magnitude;
        }
        scalar.analyze_envelope(false);
        accurate.analyze_envelope(accurate.vector_math);
        for (expected, actual) in scalar.envelope.iter().zip(accurate.envelope.iter()) {
            assert_eq!(actual.to_bits(), expected.to_bits());
        }
    }

    #[test]
    fn shared_analysis_matches_scalar_for_regular_frames_and_resets() {
        for ratio in [0.5, 0.83, 1.3, 2.0] {
            for preserve in [false, true] {
                let mut scalar = PvsOla::new(ratio, preserve, 1.1);
                scalar.vector_math = false;
                let mut vector = PvsOla::new(ratio, preserve, 1.1);
                for i in 0..24000 {
                    let input = 0.1 * (i as f64 * 0.071).sin() + 0.03 * (i as f64 * 0.213).cos();
                    let expected = scalar.push(input, ratio, preserve, 1.1);
                    let actual = vector.push(input, ratio, preserve, 1.1);
                    assert!(
                        (actual - expected).abs() < 1e-10,
                        "ratio={ratio}, preserve={preserve}, sample={i}: {actual} != {expected}"
                    );
                }
                assert!(vector.previous_valid);
            }
        }
    }

    #[test]
    fn fractional_analysis_hops_keep_the_vocoder_frame_real() {
        for ratio in [0.5, 0.83, 1.3, 1.5, 2.0] {
            let mut dsp = PvsOla::new(ratio, false, 1.0);
            for i in 0..RING {
                dsp.input[i] = 0.1 * (i as f64 * 0.071).sin();
            }
            dsp.vocode_frame(0);
            dsp.analysis_position += HOP as f64 / ratio;
            dsp.vocode_frame(HOP);
            let imaginary = dsp.frame.iter().map(|x| x.im * x.im).sum::<f64>();
            let real = dsp.frame.iter().map(|x| x.re * x.re).sum::<f64>();
            assert!(
                imaginary < 1e-20 * real,
                "ratio={ratio}, imaginary/real={}",
                imaginary / real
            );
        }
    }
    #[test]
    fn sustained_audio_keeps_unread_synthesis_inside_the_ring() {
        for ratio in [0.5, 0.83, 1.3, 2.0] {
            let mut dsp = PvsOla::new(ratio, false, 1.0);
            for i in 0..480000 {
                let phase = std::f64::consts::TAU * 113.0 * i as f64 / 48000.0;
                dsp.push(
                    0.1 * phase.sin() + 0.03 * (3.0 * phase).cos(),
                    ratio,
                    false,
                    1.0,
                );
                if i > LATENCY * 2 {
                    let timeline_error =
                        dsp.synthesis_position as f64 - dsp.analysis_position * ratio;
                    assert!(
                        timeline_error.abs() <= SHIFT_NEG as f64 + 2.0,
                        "timeline drift: ratio={ratio}, sample={i}, error={timeline_error}"
                    );
                    let read = dsp.read_position as usize;
                    assert!(
                        dsp.synthesis_position + FRAME < read + RING - RESAMPLE_RADIUS,
                        "ratio={ratio}, sample={i}, synthesis={}, read={read}",
                        dsp.synthesis_position
                    );
                    assert!(
                        dsp.synthesis_position > read + RESAMPLE_RADIUS,
                        "output underrun: ratio={ratio}, sample={i}, synthesis={}, read={read}",
                        dsp.synthesis_position
                    );
                }
            }
        }
    }
    #[test]
    fn spectral_correlation_matches_zero_padded_time_domain_dot_products() {
        let mut dsp = PvsOla::new(1.3, false, 1.0);
        let mut seed = 11_u32;
        for i in 0..FRAME {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            dsp.synthesis_frame[i] = seed as f64 / u32::MAX as f64 - 0.5;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            dsp.input[i] = seed as f64 / u32::MAX as f64 - 0.5;
        }
        dsp.prepare_reset_frame(0);
        dsp.correlate_reset_spectra();
        for lag in -(SHIFT_NEG as isize)..=SHIFT_POS as isize {
            let mut expected = 0.0;
            for n in 0..FRAME {
                let y_index = n as isize + lag;
                if (0..FRAME as isize).contains(&y_index) {
                    expected += dsp.frame[n].re * dsp.synthesis_frame[y_index as usize];
                }
            }
            let actual = dsp.correlation_output[PvsOla::correlation_lag_index(lag)].re;
            assert!(
                (actual - expected).abs() < 1e-9,
                "lag={lag}, expected={expected}, actual={actual}"
            );
        }
    }

    #[test]
    fn window_norm_matches_max_of_window_autocorrelation() {
        let dsp = PvsOla::new(1.0, false, 1.0);
        let floor_lag = FRAME / 3;
        let mut floor = 0.0;
        for n in 0..FRAME {
            let m = n + floor_lag;
            if m < FRAME {
                floor += dsp.window[n] * dsp.window[m];
            }
        }
        for lag in 0..=SHIFT_NEG {
            let mut zw = 0.0;
            for n in 0..FRAME {
                let m = n + lag;
                if m < FRAME {
                    zw += dsp.window[n] * dsp.window[m];
                }
            }
            let expected = zw.max(floor);
            let actual = dsp.window_norm[lag];
            assert!(
                (actual - expected).abs() < 1e-9,
                "lag={lag}, expected={expected}, actual={actual}"
            );
        }
    }

    #[test]
    fn reset_discards_synthesis_past_the_reset_cola_span() {
        for target in [2048, RING - 512] {
            let mut dsp = PvsOla::new(1.0, false, 1.0);
            for i in 0..RING {
                dsp.input[i] = 0.25;
            }
            dsp.output.fill(0.25);
            dsp.weight.fill(1.0);
            dsp.normalized.fill(0.25);
            dsp.synthesis_frame.fill(0.25);
            dsp.reset_target = Some(target);
            dsp.reset_nominal_position = target as f64;
            dsp.reset_input_position = target as f64;
            let clear_end = target + FRAME;
            dsp.synthesis_position = target + HOP;
            dsp.synthesis_offset = 0.0;
            assert!(dsp.reset_from_input_frame());
            let start = dsp.synthesis_position - HOP;
            // Samples past the reset frame itself must stay cleared; the OLA
            // span [start, start+FRAME) is allowed to hold the new frame.
            for i in start + FRAME..clear_end {
                assert_eq!(dsp.output[i % RING], 0.0, "stale output at {i}");
                assert_eq!(dsp.weight[i % RING], 0.0, "stale weight at {i}");
            }
            if clear_end > start + FRAME {
                assert_eq!(dsp.output[clear_end % RING], 0.25);
            }
        }
    }

    #[test]
    fn phase_propagation_keeps_a_stationary_tone_stable_when_ratio_changes() {
        let bin = 17.0;
        let omega = std::f64::consts::TAU * bin / FRAME as f64;
        for (old_ratio, new_ratio) in [(1.3, 2.0), (2.0, 0.5), (0.83, 1.7)] {
            let mut dsp = PvsOla::new(old_ratio, false, 1.0);
            for i in 0..RING {
                dsp.input[i] = 0.1 * (omega * i as f64).cos();
            }
            dsp.vocode_frame(0);
            let phase = dsp.synthesis_phase[bin as usize];
            dsp.analysis_position = HOP as f64 / old_ratio;
            dsp.ratio = new_ratio;
            dsp.vocode_frame(HOP);
            let error = wrap(dsp.synthesis_phase[bin as usize] - phase - omega * HOP as f64);
            assert!(
                error.abs() < 0.002,
                "old={old_ratio}, new={new_ratio}, phase error={error}"
            );
        }
    }

    #[test]
    fn reset_never_rewrites_samples_already_used_by_the_resampler() {
        let mut dsp = PvsOla::new(0.5, false, 1.0);
        for i in 0..RING {
            dsp.input[i] = 0.25;
        }
        dsp.output.fill(0.25);
        dsp.weight.fill(1.0);
        dsp.normalized.fill(0.25);
        dsp.synthesis_frame.fill(0.25);
        dsp.reset_target = Some(1024);
        dsp.reset_nominal_position = 1024.0;
        dsp.reset_input_position = 2048.0;
        dsp.synthesis_position = 1024 + HOP;
        dsp.synthesis_offset = 0.0;
        // Push the reader past Th so every Kraft candidate is already emitted.
        dsp.read_position = (1024 + SHIFT_POS + RESAMPLE_RADIUS + 1) as f64;
        assert!(!dsp.reset_from_input_frame());
        let protected = dsp.read_position as usize + RESAMPLE_RADIUS;
        for i in 0..protected {
            assert_eq!(dsp.output[i], 0.25, "read audio rewritten at {i}");
            assert_eq!(dsp.weight[i], 1.0);
        }
    }

    #[test]
    fn polyphase_resampler_matches_direct_windowed_sinc() {
        for ratio in [0.5, 0.83, 1.0, 1.3, 2.0] {
            let mut dsp = PvsOla::new(ratio, false, 1.0);
            for i in 0..RING {
                dsp.output[i] = (i as f64 * 0.137).sin() * 0.4;
                dsp.weight[i] = 0.7 + (i % 5) as f64;
                dsp.refresh_normalized(i);
            }
            for position in [0.0, 12.31, 128.9, 2047.37, 4096.01, 8000.63] {
                let actual = dsp.resample(position);
                let center = position.floor() as isize;
                let fraction = position - center as f64;
                let cutoff = cutoff_for_table(cutoff_table_index(ratio));
                let mut raw = [0.0; RESAMPLE_TAPS];
                for (i, tap) in raw.iter_mut().enumerate() {
                    let distance = i as f64 - RESAMPLE_RADIUS as f64 - fraction;
                    let normalized = distance / (RESAMPLE_RADIUS as f64 + 1.0);
                    let window =
                        0.42 + 0.5 * (PI * normalized).cos() + 0.08 * (TAU * normalized).cos();
                    let sinc = if distance.abs() < 1e-12 {
                        2.0 * cutoff
                    } else {
                        (TAU * cutoff * distance).sin() / (PI * distance)
                    };
                    *tap = window * sinc;
                }
                let sum: f64 = raw.iter().sum();
                for tap in &mut raw {
                    *tap /= sum;
                }
                let mut expected = 0.0;
                for (tap, &kernel) in raw.iter().enumerate() {
                    let sample_position = center - RESAMPLE_RADIUS as isize + tap as isize;
                    if sample_position >= 0 {
                        expected += kernel * dsp.normalized[sample_position as usize % RING];
                    }
                }
                assert!(
                    (actual - expected).abs() < 2e-4,
                    "ratio={ratio}, position={position}, actual={actual}, expected={expected}"
                );
            }
        }
    }

    #[test]
    fn pitch_ramps_only_swap_precomputed_kernel_tables() {
        let mut dsp = PvsOla::new(1.0, false, 1.0);
        let fingerprint: Vec<u64> = dsp.kernels.iter().map(|x| x.to_bits()).collect();
        let start = std::time::Instant::now();
        for i in 0..960 {
            let ratio = 1.0 + i as f64 / 959.0;
            dsp.push(0.01 * (i as f64 * 0.11).sin(), ratio, false, 1.0);
        }
        assert!(
            start.elapsed().as_secs_f64() < 0.02,
            "pitch ramp spent {} ms rebuilding kernels in the callback",
            start.elapsed().as_secs_f64() * 1000.0
        );
        assert_eq!(dsp.kernel_table, CUTOFF_TABLES - 1);
        assert!(dsp
            .kernels
            .iter()
            .zip(fingerprint)
            .all(|(&value, bits)| value.to_bits() == bits));
        dsp.push(0.0, 0.75, false, 1.0);
        assert_eq!(dsp.kernel_table, 0);
    }

    #[test]
    fn reset_envelope_preserves_exact_cola_and_smooth_boundary() {
        let mut dsp = PvsOla::new(1.0, false, 1.0);
        for i in 0..RING {
            dsp.input[i] = 0.25;
            dsp.output[i] = 1.5 * 0.25;
            dsp.weight[i] = 1.5;
            dsp.refresh_normalized(i);
        }
        dsp.synthesis_frame.fill(0.25);
        let target = 2048;
        dsp.reset_target = Some(target);
        dsp.reset_nominal_position = target as f64;
        dsp.reset_input_position = target as f64;
        dsp.synthesis_position = target + HOP;
        dsp.synthesis_offset = 0.0;
        assert!(dsp.reset_from_input_frame());
        let start = dsp.synthesis_position - HOP;
        // Advance four subsequent frames so the entire reset span is covered.
        for k in 0..4 {
            dsp.vocode_frame(start + (k + 1) * HOP);
            dsp.analysis_position += HOP as f64;
        }
        for i in 0..FRAME {
            let idx = (start + i) % RING;
            assert!(
                (dsp.weight[idx] - 1.5).abs() < 1e-12,
                "COLA weight broken at rel={i}: {}",
                dsp.weight[idx]
            );
            assert!(
                (dsp.normalized[idx] - 0.25).abs() < 1e-10,
                "level discontinuity at rel={i}: {}",
                dsp.normalized[idx]
            );
        }
    }

    #[test]
    fn reset_preserves_dc_level_when_overlap_weight_is_incomplete() {
        // Bias the sine window toward Th=+HOP so the reset lands on the
        // incomplete yc tail (weight < COLA_WEIGHT) that must use true
        // output/weight, not the floored resampler normalized buffer.
        let mut dsp = PvsOla::new(1.0, false, 1.0);
        for i in 0..RING {
            dsp.input[i] = 1.0;
            dsp.output[i] = COLA_WEIGHT;
            dsp.weight[i] = COLA_WEIGHT;
            dsp.refresh_normalized(i);
        }
        let target = 2048;
        for i in HOP..FRAME {
            let idx = (target + i) % RING;
            dsp.weight[idx] = 0.75;
            dsp.output[idx] = 0.75;
            dsp.refresh_normalized(idx);
            assert!((dsp.normalized[idx] - 0.5).abs() < 1e-12);
        }
        dsp.synthesis_frame.fill(1.0);
        dsp.reset_target = Some(target);
        dsp.reset_nominal_position = target as f64;
        dsp.reset_input_position = target as f64;
        dsp.synthesis_position = target + HOP;
        dsp.synthesis_offset = -1.5 * HOP as f64;
        assert!(dsp.reset_from_input_frame());
        let start = dsp.synthesis_position - HOP;
        assert_eq!(start, target + HOP);
        let mut min_level = f64::INFINITY;
        for i in 0..FRAME {
            let idx = (start + i) % RING;
            if dsp.weight[idx] > 1e-12 {
                min_level = min_level.min(dsp.output[idx] / dsp.weight[idx]);
            }
        }
        assert!(
            min_level > 0.99,
            "incomplete-weight reset dipped DC level to {min_level}"
        );
    }

    #[test]
    fn kraft_argmax_follows_true_peak_instead_of_zero_lag_tiebreak() {
        // A 110 Hz peak is wide enough that a 1e-3 relative zero-lag tie-break
        // pulls Δn toward 0 by 1–3 samples. Align the Kraft sine-window center
        // on the true peak so the test isolates that policy, not drift steering.
        let true_lag = 5_isize;
        let omega = TAU * 110.0 / 48_000.0;
        let mut dsp = PvsOla::new(1.0, false, 1.0);
        for i in 0..FRAME {
            // xc[n] = yc[n + true_lag] ⇒ linear correlation peaks at m = true_lag.
            dsp.synthesis_frame[i] = (omega * i as f64).sin() * dsp.window[i];
            dsp.frame[i] = Complex {
                re: (omega * (i as isize + true_lag) as f64).sin() * dsp.window[i],
                im: 0.0,
            };
        }
        dsp.correlate_reset_spectra();
        dsp.synthesis_offset = -0.5 * HOP as f64 - true_lag as f64;
        let preferred = -0.5 * HOP as f64 - dsp.synthesis_offset;
        assert!((preferred - true_lag as f64).abs() < 1e-9);

        // Show the previous 1e-3 |offset|-toward-0 policy would miss the peak.
        let mut zero_biased = 0_isize;
        let mut best = f64::NEG_INFINITY;
        let mut found = false;
        for offset in -(SHIFT_NEG as isize)..=SHIFT_POS as isize {
            let score = dsp.biased_correlation_score(offset);
            if !score.is_finite() {
                continue;
            }
            let tie = if found {
                1e-3 * best.abs().max(score.abs())
            } else {
                0.0
            };
            if !found
                || score > best + tie
                || ((score - best).abs() <= tie && offset.abs() < zero_biased.abs())
            {
                best = score;
                zero_biased = offset;
                found = true;
            }
        }
        assert_ne!(
            zero_biased, true_lag,
            "fixture must expose the 1e-3 zero-lag bias (got {zero_biased})"
        );

        // target = SHIFT_NEG keeps every lag in [Tl, Th] past absolute start 0.
        assert_eq!(
            dsp.find_reset_offset(0, SHIFT_NEG),
            Some(true_lag),
            "Kraft argmax must keep the true peak; zero-biased picked {zero_biased}"
        );
    }

    #[test]
    fn low_male_pitch_keeps_drift_inside_kraft_search_skirts() {
        // Kraft §5: one period should fit the steered search window. Check
        // 90–110 Hz speech-like tones stay within [Tl, Th] without underrun.
        for &f0 in &[90.0, 100.0, 110.0] {
            let mut dsp = PvsOla::new(1.0, false, 1.0);
            for i in 0..96_000 {
                let sample = 0.1 * (TAU * f0 * i as f64 / 48_000.0).sin();
                dsp.push(sample, 1.0, false, 1.0);
                if i <= LATENCY * 2 {
                    continue;
                }
                assert!(
                    dsp.synthesis_offset >= -(SHIFT_NEG as f64) - 1.0
                        && dsp.synthesis_offset <= SHIFT_POS as f64 + 1.0,
                    "f0={f0} drift {} left [Tl, Th] at sample {i}",
                    dsp.synthesis_offset
                );
                let read = (dsp.read_position + RESAMPLE_RADIUS as f64).ceil() as isize;
                assert!(
                    dsp.synthesis_position as isize - read >= 0,
                    "f0={f0} underrun at sample {i}"
                );
            }
        }
    }

    #[test]
    fn formant_preservation_clamps_extreme_spectral_gains() {
        // Log-envelope gains are clamped to ±2 (≈ e^2). With COLA-weight flooring
        // in refresh_normalized, a 0.1 amplitude probe must stay below unity.
        let mut dsp = PvsOla::new(0.5, true, 1.0);
        for i in 0..16000 {
            let sample = 0.1 * (TAU * 440.0 * i as f64 / 48000.0).sin();
            let out = dsp.push(sample, 0.5, true, 1.0);
            assert!(
                out.is_finite() && out.abs() < 1.0,
                "formant gain exploded at sample {i}: {out}"
            );
        }
    }

    #[test]
    fn ratio_half_keeps_negative_kraft_search_ahead_of_the_reader() {
        let mut dsp = PvsOla::new(0.5, false, 1.0);
        let mut min_lead = usize::MAX;
        for i in 0..96_000 {
            let sample = 0.1 * (TAU * 170.0 * i as f64 / 48000.0).sin();
            dsp.push(sample, 0.5, false, 1.0);
            if !dsp.ready() {
                continue;
            }
            let read = (dsp.read_position + RESAMPLE_RADIUS as f64).ceil() as isize;
            let lead = dsp.synthesis_position as isize - read;
            assert!(
                lead >= SHIFT_NEG as isize,
                "ratio=0.5 underruns Kraft Tl at sample {i}: lead={lead}"
            );
            min_lead = min_lead.min(lead as usize);
        }
        assert!(
            min_lead >= SHIFT_NEG,
            "minimum reader lead {min_lead} < SHIFT_NEG"
        );
    }
}
