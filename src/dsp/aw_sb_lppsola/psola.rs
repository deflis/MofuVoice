//! Continuous-phase pitch clock, adaptive asymmetric pitch-synchronous windowing,
//! and residual-domain PSOLA / localized pulse relocation OLA engine for AW-SB-LPPSOLA.
//!
//! All DSP state (ring buffers, mark queues, and Method B scratch buffers) is preallocated
//! in [`ResidualPsolaEngine::new`] so streaming methods perform zero heap allocations.

#![allow(dead_code)]

use std::f64::consts::FRAC_PI_2;

/// Power-of-two ring buffer capacity in low-rate samples (~341 ms at 24 kHz).
pub(crate) const RING_SIZE: usize = 8192;
const RING_MASK: usize = RING_SIZE - 1;

/// Maximum preallocated grain length for single-pass Method B pulse extraction.
const MAX_GRAIN_LEN: usize = RING_SIZE / 2;

/// Fixed capacity of the causal source GCI mark queue.
pub(crate) const MAX_MARKS: usize = 128;

/// Maximum exact low-rate timestamp supported while preserving sub-sample `f64` resolution
/// (2^48 samples > 370 years at 24 kHz, with 1 ULP <= 0.0625 samples).
const MAX_EXACT_TIMESTAMP: u64 = 1u64 << 48;

/// Supported low-rate sample rate bounds (Hz), matching the 16/22.05/24 kHz low-band design
/// so 70-1000 Hz fundamental periods always fit comfortably inside the ring buffer.
const MIN_LOW_SAMPLE_RATE: f64 = 16_000.0;
const MAX_LOW_SAMPLE_RATE: f64 = 26_000.0;

/// Supported fundamental frequency range with margin around 70-1000 Hz (Hz).
const MIN_SUPPORTED_F0_HZ: f64 = 40.0;
const MAX_SUPPORTED_F0_HZ: f64 = 2_000.0;

/// Independent finite bounds for [`ContinuousPitchClock::advance`].
const MIN_CLOCK_PERIOD: f64 = 1.0;
const MAX_CLOCK_PERIOD: f64 = (RING_SIZE / 2) as f64;
const MIN_CLOCK_RATIO: f64 = 0.125;
const MAX_CLOCK_RATIO: f64 = 8.0;

/// Maximum per-sample phase increment allowed in [`ContinuousPitchClock::advance`].
const MAX_PHASE_STEP: f64 = 4.0;

/// Number of synthesis grains used for the bounded complementary `set_modes` crossfade ramp.
const MODE_TRANSITION_GRAINS: u8 = 4;

/// Maximum consecutive causal Method A bridging grains inserted between scheduled marks
/// on abrupt pitch-ratio drops while ensuring end-of-stream silence flushes cleanly to zero.
const MAX_CONSECUTIVE_BRIDGES: u8 = 2;

/// Supported pitch ratio bounds (covering +-24 semitones).
const MIN_PITCH_RATIO: f64 = 0.25;
const MAX_PITCH_RATIO: f64 = 4.0;

/// Adaptive asymmetric window parameter bounds (Design doc Section 8).
const MIN_ASYM_ALPHA: f64 = 0.6;
const MAX_ASYM_ALPHA: f64 = 1.0;
const MIN_ASYM_BETA: f64 = 0.2;
const MAX_ASYM_BETA: f64 = 0.5;

/// Per-cycle slew limits for adaptive window flank parameters.
const MAX_ALPHA_SLEW: f64 = 0.08;
const MAX_BETA_SLEW: f64 = 0.05;

/// Proactive Method A span factor relative to `synth_period` so consecutive grains keep
/// uninterrupted overlap even at `-12` semitones and under moderate period/ratio drift.
const METHOD_A_SPAN_FACTOR: f64 = 1.25;

/// Minimum accumulated OLA weight to consider an output sample covered.
const WEIGHT_COVERAGE_THRESHOLD: f64 = 1e-4;

/// Weight threshold above which exact `1.0 / weight` normalization is used;
/// below this threshold, normalization smoothly tapers to zero to prevent noise blowup.
const WEIGHT_EXACT_NORM_THRESHOLD: f64 = 0.05;

/// Pitch-synchronous window shape mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowMode {
    /// Reference symmetric Hann window (alpha = 1.0, beta = 1.0).
    SymmetricHann,
    /// Adaptive asymmetric window (alpha in [0.6, 1.0], beta in [0.2, 0.5]).
    AdaptiveAsymmetric,
}

/// Residual-domain synthesis strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SynthesisMode {
    /// Method A: Asymmetric/symmetric windowed residual PSOLA with safe OLA weight normalization.
    WindowedPsola,
    /// Method B: Localized glottal excitation pulse relocation with energy compensation and optional pulse blending.
    LocalizedPulseRelocation,
    /// Smooth hybrid selecting/blending between A and B based on pulse localization, confidence,
    /// pitch ratio, and realized causal/coverage viability.
    AdaptiveHybrid,
}

/// Confirmed causal glottal closure instant (GCI) pulse mark in low-rate sample coordinates.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SourcePulseMark {
    /// Fractional GCI timestamp in low-rate samples.
    pub time: f64,
    /// Previous cycle period in low-rate samples.
    pub period_prev: f64,
    /// Predicted/measured next cycle period in low-rate samples.
    pub period_next: f64,
    /// GCI confidence in [0.0, 1.0].
    pub confidence: f64,
    /// Residual pulse localization sharpness in [0.0, 1.0] (1.0 = sharp impulse-like, 0.0 = diffuse/falsetto).
    pub localization: f64,
}

/// Scheduled synthesis pitch mark, shareable with the high-band processor.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SynthesisMark {
    /// Target synthesis output timestamp in input-aligned low-rate coordinates (before adding fixed_delay_low).
    pub target_time: f64,
    /// Corresponding output buffer timestamp (= target_time + fixed_delay_low as f64).
    pub output_time: f64,
    /// Selected causal source GCI timestamp.
    pub source_time: f64,
    /// Source period used.
    pub source_period: f64,
    /// Synthesis period at this mark (source_period / pitch_ratio).
    pub synthesis_period: f64,
    /// Effective pitch ratio at this mark.
    pub pitch_ratio: f64,
}

/// Error-free Knuth TwoSum transformation: `a + b == s + err` exactly.
#[inline]
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    let err = (a - (s - bb)) + (b - bb);
    (s, err)
}

/// Error-free FMA TwoProd transformation: `a * b == p + err` exactly.
#[inline]
fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    let err = a.mul_add(b, -p);
    (p, err)
}

/// Double-double sum `(a_hi, a_lo) + (b_hi, b_lo)`.
#[inline]
fn dd_add(a_hi: f64, a_lo: f64, b_hi: f64, b_lo: f64) -> (f64, f64) {
    let (s_hi, s_err) = two_sum(a_hi, b_hi);
    let (t_hi, t_err) = two_sum(a_lo, b_lo);
    let (u_hi, u_err) = two_sum(s_hi, s_err + t_hi);
    two_sum(u_hi, u_err + t_err)
}

/// Double-double product `(a_hi, a_lo) * b` for an exact scalar `b`.
#[inline]
fn dd_mul_scalar(a_hi: f64, a_lo: f64, b: f64) -> (f64, f64) {
    let (p_hi, p_err) = two_prod(a_hi, b);
    let (q_hi, q_err) = two_prod(a_lo, b);
    let (u_hi, u_err) = two_sum(p_hi, p_err + q_hi);
    two_sum(u_hi, u_err + q_err)
}

/// Double-double quotient `(a_hi, a_lo) / b` for a positive finite scalar `b`.
#[inline]
fn dd_div_scalar(a_hi: f64, a_lo: f64, b: f64) -> (f64, f64) {
    let q_hi = a_hi / b;
    let (p_hi, p_lo) = two_prod(q_hi, b);
    let (r_hi, r_lo) = dd_add(a_hi, a_lo, -p_hi, -p_lo);
    let q_lo = (r_hi + r_lo) / b;
    two_sum(q_hi, q_lo)
}

/// Continuous-phase synthesis pitch clock implementing `Phi[n+1] = Phi[n] + r[n] / T0[n]`.
///
/// Tracks an exact double-double scaled phase numerator `(scaled_hi, scaled_lo)` in units of
/// `tracked_period` so constant-period runs (e.g. `period = 50, 100, 3`) land bit-exact on
/// integer cycle boundaries without epsilon snapping, while converting cleanly through
/// normalized `(phase, phase_comp)` when `period_low` changes or on [`Self::resync`].
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct ContinuousPitchClock {
    /// High-order fractional cycle phase kept strictly in `[0.0, 1.0)`.
    phase: f64,
    /// Low-order compensated error term for normalized cycle phase.
    phase_comp: f64,
    /// Active period for exact scaled-remainder tracking (`0.0` when untracked).
    tracked_period: f64,
    /// High-order scaled phase numerator in `[0.0, tracked_period)`.
    scaled_hi: f64,
    /// Low-order compensated term for the scaled phase numerator.
    scaled_lo: f64,
}

impl ContinuousPitchClock {
    /// Creates a new pitch clock initialized at phase `0.0`.
    pub(crate) fn new() -> Self {
        Self {
            phase: 0.0,
            phase_comp: 0.0,
            tracked_period: 0.0,
            scaled_hi: 0.0,
            scaled_lo: 0.0,
        }
    }

    /// Advances phase by one sample and interpolates exact fractional boundary crossing times
    /// strictly inside `[sample_time as f64, (sample_time + 1) as f64)`.
    ///
    /// Enforces independent finite bounds on `period_low` (`1.0..=MAX_CLOCK_PERIOD`) and
    /// `pitch_ratio` (`0.125..=8.0`) before dividing, rejecting invalid arguments with zero
    /// phase mutation. Returns the number of marks written to `out_marks` (zero heap allocation).
    pub(crate) fn advance(
        &mut self,
        sample_time: u64,
        period_low: f64,
        pitch_ratio: f64,
        out_marks: &mut [f64],
    ) -> usize {
        if sample_time >= MAX_EXACT_TIMESTAMP
            || !(MIN_CLOCK_PERIOD..=MAX_CLOCK_PERIOD).contains(&period_low)
            || !(MIN_CLOCK_RATIO..=MAX_CLOCK_RATIO).contains(&pitch_ratio)
        {
            return 0;
        }

        let delta = pitch_ratio / period_low;
        if !delta.is_finite() || delta <= 0.0 || delta > MAX_PHASE_STEP {
            return 0;
        }

        let (prev_s_hi, prev_s_lo) = if self.tracked_period == period_low {
            (self.scaled_hi, self.scaled_lo)
        } else if self.phase == 0.0 && self.phase_comp == 0.0 {
            (0.0, 0.0)
        } else {
            let (mul_hi, mul_lo) = dd_mul_scalar(self.phase, self.phase_comp, period_low);
            let (d_hi, d_lo) = dd_add(mul_hi, mul_lo, -period_low, 0.0);
            if d_hi > 0.0 || (d_hi == 0.0 && d_lo >= 0.0) {
                (f64::from_bits(period_low.to_bits() - 1), 0.0)
            } else {
                (mul_hi, mul_lo)
            }
        };

        let (next_s_hi, next_s_lo) = dd_add(prev_s_hi, prev_s_lo, pitch_ratio, 0.0);

        let base_time = sample_time as f64;
        let next_time = (sample_time + 1) as f64;
        // Largest representable f64 strictly less than `next_time` (safe because
        // `sample_time < MAX_EXACT_TIMESTAMP` guarantees `next_time >= 1.0` and exact).
        let max_strict_time = f64::from_bits(next_time.to_bits() - 1);
        let mut written = 0usize;

        // Emit crossings for every integer boundary `k` strictly below `(next_s_hi, next_s_lo) / period_low`.
        let mut k = if prev_s_hi == 0.0 && prev_s_lo == 0.0 {
            0u64
        } else {
            1u64
        };

        loop {
            let (k_hi, k_lo) = two_prod(k as f64, period_low);
            let (rem_hi, rem_lo) = dd_add(next_s_hi, next_s_lo, -k_hi, -k_lo);
            let strictly_above = rem_hi > 0.0 || (rem_hi == 0.0 && rem_lo > 0.0);
            if !strictly_above {
                break;
            }
            let (num_hi, num_lo) = dd_add(k_hi, k_lo, -prev_s_hi, -prev_s_lo);
            let frac = (num_hi + num_lo) / pitch_ratio;
            let raw_t = base_time + frac.clamp(0.0, 1.0);
            let clamped_t = if raw_t >= next_time {
                max_strict_time
            } else {
                raw_t
            };
            if written < out_marks.len() {
                out_marks[written] = clamped_t;
                written += 1;
            }
            k += 1;
        }

        // Exact scaled-remainder reduction modulo `period_low` (at most 4 iterations since delta <= 4).
        let (mut rem_hi, mut rem_lo) = (next_s_hi, next_s_lo);
        loop {
            let (d_hi, d_lo) = dd_add(rem_hi, rem_lo, -period_low, 0.0);
            if d_hi > 0.0 || (d_hi == 0.0 && d_lo >= 0.0) {
                rem_hi = d_hi;
                rem_lo = d_lo;
            } else {
                break;
            }
        }

        if rem_hi == 0.0 && rem_lo == 0.0 {
            self.phase = 0.0;
            self.phase_comp = 0.0;
        } else {
            let (w_hi, w_lo) = dd_div_scalar(rem_hi, rem_lo, period_low);
            if w_hi >= 1.0 {
                // Only possible when exact phase is within 0.5 ULP below 1.0 (`w_hi == 1.0, w_lo < 0`).
                let one_minus_ulp = f64::from_bits(1.0_f64.to_bits() - 1);
                self.phase = one_minus_ulp;
                self.phase_comp = (1.0 - one_minus_ulp) + w_lo;
            } else if w_hi < 0.0 || !w_hi.is_finite() {
                self.phase = 0.0;
                self.phase_comp = 0.0;
            } else {
                self.phase = w_hi;
                self.phase_comp = w_lo;
            }
        }
        self.tracked_period = period_low;
        self.scaled_hi = rem_hi;
        self.scaled_lo = rem_lo;

        written
    }

    /// Resynchronizes the clock's fractional phase into `[0.0, 1.0)`.
    pub(crate) fn resync(&mut self, phase: f64) {
        if !phase.is_finite() {
            return;
        }
        let wrapped = phase.rem_euclid(1.0);
        self.phase = if !(0.0..1.0).contains(&wrapped) {
            0.0
        } else {
            wrapped
        };
        self.phase_comp = 0.0;
        self.tracked_period = 0.0;
        self.scaled_hi = 0.0;
        self.scaled_lo = 0.0;
    }

    /// Returns the current fractional cycle phase in `[0.0, 1.0)`.
    pub(crate) fn phase(&self) -> f64 {
        self.phase
    }
}

/// Evaluates the adaptive asymmetric raised-cosine window at offset `tau`:
/// - `-left_len < tau < 0`: `cos^2(pi * tau / (2 * left_len))`
/// - `tau == 0`: `1.0` (if either flank is positive)
/// - `0 < tau < right_len`: `cos^2(pi * tau / (2 * right_len))`
/// - at or outside `[-left_len, right_len]`: exact `0.0`
#[inline]
pub(crate) fn asymmetric_window_value(tau: f64, left_len: f64, right_len: f64) -> f64 {
    if !tau.is_finite() {
        return 0.0;
    }
    if tau < 0.0 {
        if !left_len.is_finite() || left_len <= 0.0 || tau <= -left_len {
            return 0.0;
        }
        let c = (FRAC_PI_2 * (tau / left_len)).cos();
        c * c
    } else if tau == 0.0 {
        if (left_len.is_finite() && left_len > 0.0) || (right_len.is_finite() && right_len > 0.0) {
            1.0
        } else {
            0.0
        }
    } else {
        if !right_len.is_finite() || right_len <= 0.0 || tau >= right_len {
            return 0.0;
        }
        let c = (FRAC_PI_2 * (tau / right_len)).cos();
        c * c
    }
}

/// Chooses pitch-synchronous window flanks `(left_len, right_len, alpha, beta)`.
///
/// - `SymmetricHann`: `alpha = 1.0`, `beta = 1.0`.
/// - `AdaptiveAsymmetric`: strictly preserves `alpha in [0.6, 1.0]`, `beta in [0.2, 0.5]`,
///   and per-cycle slew limits from `(prev_alpha, prev_beta)`. Sharp localized pulses use
///   shorter flanks (`alpha ~ 0.65`, `beta ~ 0.25`); diffuse/falsetto pulses use wider flanks
///   (`alpha ~ 0.95`, `beta ~ 0.48`), expanded within `[0.6, 1.0] x [0.2, 0.5]` when
///   `pitch_ratio < 1.0`.
pub(crate) fn choose_window_flanks(
    mode: WindowMode,
    period_prev: f64,
    period_next: f64,
    localization: f64,
    pitch_ratio: f64,
    prev_alpha: f64,
    prev_beta: f64,
) -> (f64, f64, f64, f64) {
    let t_prev = if period_prev.is_finite() {
        period_prev.max(1.0)
    } else {
        1.0
    };
    let t_next = if period_next.is_finite() {
        period_next.max(1.0)
    } else {
        1.0
    };

    match mode {
        WindowMode::SymmetricHann => (t_prev, t_next, 1.0, 1.0),
        WindowMode::AdaptiveAsymmetric => {
            let loc = if localization.is_finite() {
                localization.clamp(0.0, 1.0)
            } else {
                0.5
            };
            let ratio = if pitch_ratio.is_finite() && pitch_ratio > 0.0 {
                pitch_ratio.clamp(MIN_PITCH_RATIO, MAX_PITCH_RATIO)
            } else {
                1.0
            };

            let mut target_alpha = 0.95 - 0.30 * loc;
            let mut target_beta = 0.48 - 0.23 * loc;

            // When lowering pitch, widen flanks within the asymmetric budget to assist coverage
            // while strictly honoring `alpha <= 1.0`, `beta <= 0.5`, and slew limits.
            if ratio < 1.0 {
                let desired_sum = (1.12 / ratio).min(MAX_ASYM_ALPHA + MAX_ASYM_BETA);
                if target_alpha + target_beta < desired_sum {
                    target_alpha = (desired_sum - target_beta).min(MAX_ASYM_ALPHA);
                    if target_alpha + target_beta < desired_sum {
                        target_beta = (desired_sum - target_alpha).min(MAX_ASYM_BETA);
                    }
                }
            }

            let alpha = if prev_alpha.is_finite() && prev_alpha > 0.0 {
                let base = prev_alpha.clamp(MIN_ASYM_ALPHA, MAX_ASYM_ALPHA);
                (base + (target_alpha - base).clamp(-MAX_ALPHA_SLEW, MAX_ALPHA_SLEW))
                    .clamp(MIN_ASYM_ALPHA, MAX_ASYM_ALPHA)
            } else {
                target_alpha.clamp(MIN_ASYM_ALPHA, MAX_ASYM_ALPHA)
            };

            let beta = if prev_beta.is_finite() && prev_beta > 0.0 {
                let base = prev_beta.clamp(MIN_ASYM_BETA, MAX_ASYM_BETA);
                (base + (target_beta - base).clamp(-MAX_BETA_SLEW, MAX_BETA_SLEW))
                    .clamp(MIN_ASYM_BETA, MAX_ASYM_BETA)
            } else {
                target_beta.clamp(MIN_ASYM_BETA, MAX_ASYM_BETA)
            };

            (alpha * t_prev, beta * t_next, alpha, beta)
        }
    }
}

/// First integer output index strictly inside `(-left_len, right_len)` around `output_time`.
#[inline]
fn first_active_out_index(output_time: f64, left_len: f64) -> i64 {
    (output_time - left_len).floor() as i64 + 1
}

/// Last integer output index strictly inside `(-left_len, right_len)` around `output_time`.
#[inline]
fn last_active_out_index(output_time: f64, right_len: f64) -> i64 {
    (output_time + right_len).ceil() as i64 - 1
}

/// Explicit classification of how a grain's left flank satisfied the output cursor deadline.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LeftFlankFallback {
    /// Nominal adaptive/symmetric `base_left` fits without clipping `next_output_time`.
    Nominal,
    /// Explicit deadline fallback: left flank was clamped into `[min_feasible_left, avail_out_left]`
    /// to avoid clipping already-emitted samples.
    DeadlineClamped,
}

/// Minimum feasible left flank. For long periods, reserve up to 16 ticks
/// between the synthesis-clock crossing and the start of the shortened grain.
pub(super) fn adaptive_left_budget(period: f64, delay: usize) -> f64 {
    (MIN_ASYM_ALPHA * period).min(delay.saturating_sub(16).max(1) as f64)
}

/// Resolves a feasible left flank against `emitted_i64` without silent truncation.
/// Returns `None` if even `min_feasible_left` would clip already-emitted output.
#[inline]
fn resolve_feasible_left_flank(
    output_time: f64,
    emitted_i64: i64,
    avail_out_left: f64,
    base_left: f64,
    min_feasible_left: f64,
) -> Option<(f64, LeftFlankFallback)> {
    if first_active_out_index(output_time, min_feasible_left) < emitted_i64 {
        return None;
    }
    if first_active_out_index(output_time, base_left) >= emitted_i64 {
        return Some((base_left, LeftFlankFallback::Nominal));
    }
    let clamped = avail_out_left.clamp(min_feasible_left, base_left);
    if first_active_out_index(output_time, clamped) < emitted_i64 {
        return None;
    }
    Some((clamped, LeftFlankFallback::DeadlineClamped))
}

/// Splits `source_time - output_time` into an exact integer sample shift `i64` and a constant
/// fractional offset in `[0.0, 1.0)` so unmapped cubic reads never suffer per-sample ULP drift.
#[inline]
fn split_shift(source_time: f64, output_time: f64) -> (i64, f64) {
    let shift = source_time - output_time;
    let int_part = shift.floor();
    let frac_part = shift - int_part;
    if frac_part >= 1.0 {
        (int_part as i64 + 1, 0.0)
    } else {
        (int_part as i64, frac_part.max(0.0))
    }
}

/// Maps an output grain offset `tau in (-win_left, win_right)` into a causal, single-period,
/// ghost-free source offset `src_tau` for Method A continuous-coverage fallback:
/// - When `win_left <= period_prev`, the past flank is 1:1 (`src_tau = tau`).
/// - When `win_left > period_prev`, `tau < -0.5 * period_prev` maps continuously into the
///   inter-pulse past tail `(-0.85 * period_prev, -0.5 * period_prev]` (never touching the
///   previous GCI at `-period_prev`).
/// - When `win_right <= base_right`, the future flank is 1:1 (`src_tau = tau`).
/// - When `win_right > base_right`, `tau > base_right` maps continuously back into the causal
///   post-closure tail `(0.5 * base_right, base_right]` (never reading past `base_right` and
///   never returning to the GCI peak at `0`).
#[inline]
fn map_windowed_source_tau(
    tau: f64,
    base_right: f64,
    win_left: f64,
    win_right: f64,
    period_prev: f64,
) -> f64 {
    if tau < 0.0 {
        if win_left <= period_prev {
            tau
        } else {
            let anchor = 0.5 * period_prev;
            if tau >= -anchor {
                tau
            } else {
                let u = ((-anchor - tau) / (win_left - anchor)).clamp(0.0, 1.0);
                (-anchor - u * (0.35 * period_prev)).max(-0.85 * period_prev)
            }
        }
    } else if win_right <= base_right || tau <= base_right {
        tau
    } else {
        let u = ((tau - base_right) / (win_right - base_right)).clamp(0.0, 1.0);
        (base_right * (1.0 - 0.5 * u)).min(base_right)
    }
}

#[inline]
fn smoothstep(edge0: f64, edge1: f64, x: f64) -> f64 {
    if edge1 <= edge0 {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn safe_inv_weight(weight: f64) -> f64 {
    if weight >= WEIGHT_EXACT_NORM_THRESHOLD {
        1.0 / weight
    } else if weight > WEIGHT_COVERAGE_THRESHOLD {
        let u = weight / WEIGHT_EXACT_NORM_THRESHOLD;
        (u * u * (3.0 - 2.0 * u)) / WEIGHT_EXACT_NORM_THRESHOLD
    } else {
        0.0
    }
}

/// Zero-allocation streaming residual PSOLA / localized pulse relocation OLA engine.
///
/// Stream-start interpolation policy:
/// - For `src_pos < 0.0`, the residual is defined as `0.0` (causal pre-roll silence, valid only
///   while sample `0` remains resident in the input ring).
/// - For `0.0 <= src_pos < 1.0` with a fractional offset, 4-point Catmull-Rom uses bounded
///   pre-roll `y0 = 0.0` together with resident integer taps `{0, 1, 2}`.
pub(crate) struct ResidualPsolaEngine {
    low_sample_rate: f64,
    fixed_delay_low: usize,
    min_period: f64,
    max_period: f64,
    window_mode: WindowMode,
    synthesis_mode: SynthesisMode,

    // Preallocated input periodic residual ring buffer and exact per-slot timestamp tags.
    periodic_ring: Vec<f64>,
    periodic_time_ring: Vec<u64>,
    has_non_contiguous_push: bool,

    // Preallocated OLA output accumulators with per-slot timestamp tags.
    // Method A uses (ola_win_ring, ola_weight_ring, ola_win_mix_ring);
    // Method B uses (ola_pulse_ring, ola_pulse_cov_ring).
    ola_time_ring: Vec<u64>,
    ola_win_ring: Vec<f64>,
    ola_weight_ring: Vec<f64>,
    ola_win_mix_ring: Vec<f64>,
    ola_pulse_ring: Vec<f64>,
    ola_pulse_cov_ring: Vec<f64>,

    // Preallocated scratch buffers for single-pass Method B pulse extraction.
    pulse_scratch_val: Vec<f64>,
    pulse_scratch_win: Vec<f64>,

    // Fixed-capacity circular queue of causal source GCI marks.
    marks: Vec<SourcePulseMark>,
    mark_write_idx: usize,
    mark_count: usize,

    // Streaming cursors & adaptive state.
    next_output_time: u64,
    latest_pushed_time: Option<u64>,
    prev_alpha: f64,
    prev_beta: f64,
    prev_hybrid_blend: f64,
    last_pulse_blend: f64,
    mode_ramp_start: f64,
    mode_ramp_step: u8,
    mode_ramp_total: u8,
    last_source_time: f64,
    prev_win_out_time: Option<f64>,
    prev_win_right: f64,
    consecutive_bridges: u8,
    pulse_energy_guard: f64,

    // Smooth RMS energy compensation state for Method A (isolated from Method B / live set_modes).
    rms_alpha: f64,
    gain_smooth_alpha: f64,
    in_power_ema: f64,
    out_power_ema: f64,
    rms_comp_gain: f64,
}

impl ResidualPsolaEngine {
    /// Creates a new engine with all ring buffers, mark queues, and scratch buffers preallocated.
    ///
    /// Fails fast if `low_sample_rate` is outside `[16000, 26000] Hz` (or non-finite) or if
    /// `fixed_delay_low` is outside `1..(RING_SIZE / 2)`.
    pub(crate) fn new(
        low_sample_rate: f64,
        fixed_delay_low: usize,
        window_mode: WindowMode,
        synthesis_mode: SynthesisMode,
    ) -> Result<Self, &'static str> {
        if !(MIN_LOW_SAMPLE_RATE..=MAX_LOW_SAMPLE_RATE).contains(&low_sample_rate) {
            return Err("low_sample_rate must be finite and in 16000..=26000 Hz");
        }
        if !(1..RING_SIZE / 2).contains(&fixed_delay_low) {
            return Err("fixed_delay_low must be in 1..(RING_SIZE / 2)");
        }

        let min_period = (low_sample_rate / MAX_SUPPORTED_F0_HZ).max(2.0);
        let max_period = (low_sample_rate / MIN_SUPPORTED_F0_HZ).min((RING_SIZE / 4) as f64);
        if min_period >= max_period {
            return Err("derived supported period range is empty for low_sample_rate");
        }

        let (init_alpha, init_beta) = match window_mode {
            WindowMode::SymmetricHann => (1.0, 1.0),
            WindowMode::AdaptiveAsymmetric => (0.80, 0.35),
        };
        let init_pulse_blend = match synthesis_mode {
            SynthesisMode::WindowedPsola => 0.0,
            SynthesisMode::LocalizedPulseRelocation => 1.0,
            SynthesisMode::AdaptiveHybrid => 0.5,
        };

        // ~30 ms RMS window and ~20 ms gain smoothing at low_sample_rate.
        let rms_alpha = 1.0 - (-1.0 / (0.030 * low_sample_rate)).exp();
        let gain_smooth_alpha = 1.0 - (-1.0 / (0.020 * low_sample_rate)).exp();

        Ok(Self {
            low_sample_rate,
            fixed_delay_low,
            min_period,
            max_period,
            window_mode,
            synthesis_mode,
            periodic_ring: vec![0.0; RING_SIZE],
            periodic_time_ring: vec![u64::MAX; RING_SIZE],
            has_non_contiguous_push: false,
            ola_time_ring: vec![u64::MAX; RING_SIZE],
            ola_win_ring: vec![0.0; RING_SIZE],
            ola_weight_ring: vec![0.0; RING_SIZE],
            ola_win_mix_ring: vec![0.0; RING_SIZE],
            ola_pulse_ring: vec![0.0; RING_SIZE],
            ola_pulse_cov_ring: vec![0.0; RING_SIZE],
            pulse_scratch_val: vec![0.0; MAX_GRAIN_LEN],
            pulse_scratch_win: vec![0.0; MAX_GRAIN_LEN],
            marks: vec![SourcePulseMark::default(); MAX_MARKS],
            mark_write_idx: 0,
            mark_count: 0,
            next_output_time: 0,
            latest_pushed_time: None,
            prev_alpha: init_alpha,
            prev_beta: init_beta,
            prev_hybrid_blend: 0.5,
            last_pulse_blend: init_pulse_blend,
            mode_ramp_start: init_pulse_blend,
            mode_ramp_step: 0,
            mode_ramp_total: 0,
            last_source_time: f64::NAN,
            prev_win_out_time: None,
            prev_win_right: 0.0,
            consecutive_bridges: 0,
            pulse_energy_guard: 1.0,
            rms_alpha,
            gain_smooth_alpha,
            in_power_ema: 0.0,
            out_power_ema: 0.0,
            rms_comp_gain: 1.0,
        })
    }

    /// Stores a periodic input residual sample at low-rate timestamp `time`.
    /// Rejects out-of-range timestamps (`>= MAX_EXACT_TIMESTAMP`) and non-finite samples
    /// without mutating state.
    pub(crate) fn push_periodic_sample(&mut self, time: u64, sample: f64) {
        if time >= MAX_EXACT_TIMESTAMP || !sample.is_finite() {
            return;
        }
        match self.latest_pushed_time {
            None => {
                if time > 0 {
                    self.has_non_contiguous_push = true;
                }
                self.latest_pushed_time = Some(time);
            }
            Some(prev) => {
                if time != prev.saturating_add(1) {
                    self.has_non_contiguous_push = true;
                }
                if time > prev {
                    self.latest_pushed_time = Some(time);
                }
            }
        }
        let slot = (time as usize) & RING_MASK;
        self.periodic_ring[slot] = sample;
        self.periodic_time_ring[slot] = time;
    }

    /// Stores a confirmed causal source GCI mark in the circular mark queue.
    /// Rejects non-finite or out-of-range timestamps/periods without mutating state.
    pub(crate) fn push_source_mark(&mut self, mark: SourcePulseMark) {
        if !(0.0..MAX_EXACT_TIMESTAMP as f64).contains(&mark.time)
            || !(self.min_period..=self.max_period).contains(&mark.period_prev)
            || !(self.min_period..=self.max_period).contains(&mark.period_next)
            || !mark.confidence.is_finite()
            || !mark.localization.is_finite()
        {
            return;
        }
        let sanitized = SourcePulseMark {
            time: mark.time,
            period_prev: mark.period_prev,
            period_next: mark.period_next,
            confidence: mark.confidence.clamp(0.0, 1.0),
            localization: mark.localization.clamp(0.0, 1.0),
        };
        self.marks[self.mark_write_idx] = sanitized;
        self.mark_write_idx = (self.mark_write_idx + 1) % MAX_MARKS;
        if self.mark_count < MAX_MARKS {
            self.mark_count += 1;
        }
    }

    /// Schedules a synthesis grain at input-aligned `synth_time` (written to
    /// `output_time = synth_time + fixed_delay_low as f64`), strictly enforcing:
    /// - valid finite inputs within supported pitch-ratio/timestamp bounds,
    /// - exact per-tap 4-point cubic residency and `<= latest_input_time` input causality,
    /// - exact output-cursor deadline for the effective grain support (no silent left clipping).
    pub(crate) fn schedule_at(
        &mut self,
        synth_time: f64,
        pitch_ratio: f64,
        latest_input_time: u64,
    ) -> Option<SynthesisMark> {
        let max_sched_time = (MAX_EXACT_TIMESTAMP - RING_SIZE as u64) as f64;
        if !(0.0..max_sched_time).contains(&synth_time)
            || !(MIN_PITCH_RATIO..=MAX_PITCH_RATIO).contains(&pitch_ratio)
            || latest_input_time >= MAX_EXACT_TIMESTAMP
            || self.mark_count == 0
        {
            return None;
        }

        let output_time = synth_time + self.fixed_delay_low as f64;
        if output_time < self.next_output_time as f64 {
            return None;
        }

        let max_output_horizon = self.next_output_time.saturating_add((RING_SIZE - 4) as u64);
        if output_time >= max_output_horizon as f64 {
            return None;
        }

        let pushed = self.latest_pushed_time?;
        let causal_input_limit = latest_input_time.min(pushed);

        let selected = self.select_causal_mark(
            synth_time,
            output_time,
            pitch_ratio,
            causal_input_limit,
            max_output_horizon,
        )?;

        let mark = selected.mark;
        let source_period = 0.5 * (mark.period_prev + mark.period_next);
        let synthesis_period = source_period / pitch_ratio;

        // Compute realized Method A vs Method B blend (`0.0` = pure A, `1.0` = pure B)
        // before mutating any internal adaptive state.
        let ramp_active = self.mode_ramp_step < self.mode_ramp_total;
        let (target_blend, next_hybrid_blend) = match self.synthesis_mode {
            SynthesisMode::WindowedPsola => {
                if !ramp_active {
                    selected.path_a?;
                }
                (0.0, self.prev_hybrid_blend)
            }
            SynthesisMode::LocalizedPulseRelocation => {
                if !ramp_active {
                    selected.path_b?;
                }
                (1.0, self.prev_hybrid_blend)
            }
            SynthesisMode::AdaptiveHybrid => match (selected.path_a, selected.path_b) {
                (Some(path_a), Some(_)) => {
                    let pitch_bias = 0.15 * (1.0 - pitch_ratio).clamp(0.0, 0.5);
                    let loc_in = (mark.localization + pitch_bias).min(1.0);
                    let loc_score = smoothstep(0.25, 0.80, loc_in);
                    // Low GCI confidence favors wider Method A over isolated pulse placement.
                    let conf_gate = smoothstep(0.25, 0.75, mark.confidence);
                    let mut target = loc_score * conf_gate;
                    if !path_a.covers_prev_gap {
                        target = target.max(0.75 * conf_gate);
                    }
                    let step = (target - self.prev_hybrid_blend).clamp(-0.20, 0.20);
                    let updated = (self.prev_hybrid_blend + step).clamp(0.0, 1.0);
                    (updated, updated)
                }
                (Some(_), None) => (0.0, (self.prev_hybrid_blend - 0.25).max(0.0)),
                (None, Some(_)) => (1.0, (self.prev_hybrid_blend + 0.25).min(1.0)),
                (None, None) => return None,
            },
        };

        let (pulse_blend, next_ramp_step) = if ramp_active {
            let next_step = self.mode_ramp_step.saturating_add(1);
            let frac = next_step as f64 / self.mode_ramp_total as f64;
            let ramped = self.mode_ramp_start + frac * (target_blend - self.mode_ramp_start);
            let resolved = match (selected.path_a, selected.path_b) {
                (Some(_), Some(_)) => ramped.clamp(0.0, 1.0),
                (Some(_), None) => 0.0,
                (None, Some(_)) => 1.0,
                (None, None) => return None,
            };
            (resolved, next_step)
        } else {
            (target_blend, self.mode_ramp_step)
        };

        let mix_a = 1.0 - pulse_blend;
        let clamped = LeftFlankFallback::DeadlineClamped;
        let mut deadline_clamped_left = None;
        if let Some(pa) = selected.path_a {
            if mix_a > 1e-6 && pa.left_fallback == clamped {
                deadline_clamped_left = Some(pa.deadline_left);
            }
        }
        if deadline_clamped_left.is_none() {
            if let Some(pb) = selected.path_b {
                if pulse_blend > 1e-6 && pb.left_fallback == clamped {
                    deadline_clamped_left = Some(pb.pulse_left);
                }
            }
        }

        // Preserve stored adaptive alpha slew limits; when an explicit deadline-clamped fallback
        // shrinks the effective left flank, slew `prev_alpha` smoothly toward the realized alpha.
        self.prev_alpha = match (self.window_mode, deadline_clamped_left) {
            (WindowMode::AdaptiveAsymmetric, Some(clamped_left)) => {
                let raw_alpha = clamped_left / mark.period_prev;
                let target_eff = raw_alpha.clamp(MIN_ASYM_ALPHA, MAX_ASYM_ALPHA);
                let step = (target_eff - self.prev_alpha).clamp(-MAX_ALPHA_SLEW, MAX_ALPHA_SLEW);
                (self.prev_alpha + step).clamp(MIN_ASYM_ALPHA, MAX_ASYM_ALPHA)
            }
            _ => selected.alpha,
        };
        self.prev_beta = selected.beta;
        self.prev_hybrid_blend = next_hybrid_blend;
        self.last_pulse_blend = pulse_blend;
        self.mode_ramp_step = next_ramp_step;

        if let Some(path_a) = selected.path_a.filter(|_| mix_a > 1e-6) {
            if !path_a.covers_prev_gap {
                self.try_bridge_future_gap(
                    mark,
                    output_time,
                    path_a.win_left,
                    path_a.base_right,
                    mix_a,
                    causal_input_limit,
                    max_output_horizon,
                );
            }
            self.overlap_add_windowed(WindowedGrainParams {
                source_time: mark.time,
                output_time,
                base_right: path_a.base_right,
                win_left: path_a.win_left,
                win_right: path_a.win_right,
                period_prev: mark.period_prev,
                mix_scale: mix_a,
                causal_input_limit,
                start_idx: path_a.start_idx,
                end_idx: path_a.end_idx,
                left_mapped: path_a.left_mapped,
                right_mapped: path_a.right_mapped,
                min_src_pos: path_a.min_src_pos,
                max_src_pos: path_a.max_src_pos,
            });
            self.prev_win_out_time = Some(output_time);
            self.prev_win_right = path_a.win_right;
            self.consecutive_bridges = 0;
        } else {
            // Pure Method B covered this cycle; clear stale Method A overlap tracking.
            self.prev_win_out_time = None;
            self.prev_win_right = 0.0;
            self.consecutive_bridges = 0;
        }

        if let Some(path_b) = selected.path_b.filter(|_| pulse_blend > 1e-6) {
            let neighbor = if pitch_ratio > 1.0 {
                self.find_causal_neighbor_mark(
                    selected.queue_offset,
                    mark,
                    output_time,
                    path_b.start_idx,
                    path_b.end_idx,
                    causal_input_limit,
                )
            } else {
                None
            };
            self.overlap_add_localized_pulse(LocalizedGrainParams {
                mark,
                neighbor,
                output_time,
                left_len: path_b.pulse_left,
                right_len: path_b.pulse_right,
                source_period,
                pitch_ratio,
                mix_scale: pulse_blend,
                causal_input_limit,
                start_idx: path_b.start_idx,
                end_idx: path_b.end_idx,
            });
        }

        self.last_source_time = mark.time;

        Some(SynthesisMark {
            target_time: synth_time,
            output_time,
            source_time: mark.time,
            source_period,
            synthesis_period,
            pitch_ratio,
        })
    }

    /// Reads and finalizes the output sample at `output_time`, clears the ring slot,
    /// advances the emitted cursor, and returns `(sample, has_coverage)`.
    ///
    /// Rejects backward (`output_time < next_output_time`) or out-of-range timestamps
    /// without reading or clearing any live ring buffer slot.
    pub(crate) fn pop_output(&mut self, output_time: u64) -> (f64, bool) {
        if !(self.next_output_time..MAX_EXACT_TIMESTAMP).contains(&output_time) {
            return (0.0, false);
        }

        // Clear any skipped slots whose tag matches the skipped timestamp so stale OLA data
        // never survives a ring wrap while never touching live future slots.
        if output_time > self.next_output_time {
            let gap = (output_time - self.next_output_time).min(RING_SIZE as u64);
            for offset in 0..gap {
                let skipped_time = self.next_output_time.saturating_add(offset);
                let slot = (skipped_time as usize) & RING_MASK;
                if self.ola_time_ring[slot] == skipped_time {
                    self.clear_ola_slot(slot);
                }
            }
        }

        // If an active Method A stream is about to run past its previously queued right flank
        // (e.g. after an abrupt `1.0 -> 0.5` pitch-ratio drop) while real-time input is still
        // arriving, insert a causal bridging grain before an uncovered gap opens.
        let under_bridge_cap = self.consecutive_bridges < MAX_CONSECUTIVE_BRIDGES;
        if self.is_method_a_bridge_eligible() && under_bridge_cap {
            let pair = (self.prev_win_out_time, self.latest_pushed_time);
            if let (Some(prev_t), Some(pushed)) = pair {
                let prev_edge = prev_t + self.prev_win_right;
                let raw_margin = (0.35 * self.prev_win_right).clamp(6.0, 48.0);
                let bridge_margin = raw_margin.min(0.6 * self.prev_win_right);
                let out_f = output_time as f64;
                let near_edge = out_f < prev_edge && out_f + bridge_margin >= prev_edge;
                if pushed >= output_time && near_edge {
                    self.try_render_causal_bridge(output_time);
                }
            }
        }

        let slot = (output_time as usize) & RING_MASK;
        let (ola_win, weight, ola_win_mix, ola_pulse, pulse_cov) =
            if self.ola_time_ring[slot] == output_time {
                let vals = (
                    self.ola_win_ring[slot],
                    self.ola_weight_ring[slot],
                    self.ola_win_mix_ring[slot],
                    self.ola_pulse_ring[slot],
                    self.ola_pulse_cov_ring[slot],
                );
                self.clear_ola_slot(slot);
                vals
            } else {
                (0.0, 0.0, 0.0, 0.0, 0.0)
            };

        self.next_output_time = output_time.saturating_add(1);

        let has_win = weight > WEIGHT_COVERAGE_THRESHOLD && ola_win_mix > WEIGHT_COVERAGE_THRESHOLD;
        let has_pulse = pulse_cov > WEIGHT_COVERAGE_THRESHOLD;
        let has_coverage = has_win || has_pulse;

        // Include concurrent Method B coverage in the denominator when separate A and B grains
        // overlap (e.g. live `set_modes` or single-path switches) so A smoothly crossfades out
        // instead of dividing by a vanishing tail weight.
        let win_denom = weight.max(ola_win_mix + pulse_cov);
        let win_raw = if has_win {
            ola_win * safe_inv_weight(win_denom)
        } else {
            0.0
        };

        // Per-channel gain policy: Method A's RMS tracker updates strictly from Method A's
        // unmixed waveform and scales only `win_raw`, while Method B's `ola_pulse` carries
        // its own schedule-time `1/sqrt(r)` energy compensation. Live `set_modes` transitions
        // therefore never corrupt already-queued OLA samples.
        if has_win
            && ola_win_mix >= WEIGHT_EXACT_NORM_THRESHOLD
            && output_time >= self.fixed_delay_low as u64
        {
            let aligned_in_time = output_time - self.fixed_delay_low as u64;
            let in_slot = (aligned_in_time as usize) & RING_MASK;
            if self.periodic_time_ring[in_slot] == aligned_in_time {
                let out_a = ola_win / ola_win_mix;
                let in_s = self.periodic_ring[in_slot];
                let a = self.rms_alpha;
                self.in_power_ema = (1.0 - a) * self.in_power_ema + a * (in_s * in_s);
                self.out_power_ema = (1.0 - a) * self.out_power_ema + a * (out_a * out_a);

                let target_gain = if self.out_power_ema > 1e-12 && self.in_power_ema > 1e-12 {
                    (self.in_power_ema / self.out_power_ema)
                        .sqrt()
                        .clamp(0.5, 2.0)
                } else {
                    1.0
                };
                let g_a = self.gain_smooth_alpha;
                self.rms_comp_gain = (1.0 - g_a) * self.rms_comp_gain + g_a * target_gain;
            }
        }

        let out_sample = win_raw * self.rms_comp_gain + ola_pulse;
        let finite_out = if out_sample.is_finite() {
            out_sample
        } else {
            0.0
        };
        (finite_out, has_coverage)
    }

    /// Updates window and synthesis modes without reallocating buffers or disrupting
    /// already-queued OLA samples. Synthesis mode changes initiate an explicit bounded
    /// complementary crossfade ramp over [`MODE_TRANSITION_GRAINS`] newly scheduled grains.
    pub(crate) fn set_modes(&mut self, window_mode: WindowMode, synthesis_mode: SynthesisMode) {
        if synthesis_mode != self.synthesis_mode {
            self.mode_ramp_start = self.last_pulse_blend;
            self.mode_ramp_step = 0;
            self.mode_ramp_total = MODE_TRANSITION_GRAINS;
        }
        self.window_mode = window_mode;
        self.synthesis_mode = synthesis_mode;
        match window_mode {
            WindowMode::SymmetricHann => {
                self.prev_alpha = 1.0;
                self.prev_beta = 1.0;
            }
            WindowMode::AdaptiveAsymmetric => {
                self.prev_alpha = self.prev_alpha.clamp(MIN_ASYM_ALPHA, MAX_ASYM_ALPHA);
                self.prev_beta = self.prev_beta.clamp(MIN_ASYM_BETA, MAX_ASYM_BETA);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn realized_pulse_blend(&self) -> f64 {
        self.last_pulse_blend
    }

    #[cfg(test)]
    pub(super) fn bridge_count(&self) -> u8 {
        self.consecutive_bridges
    }

    /// Resets all ring buffers, mark queues, and adaptive state without heap allocation.
    pub(crate) fn reset(&mut self) {
        self.periodic_ring.fill(0.0);
        self.periodic_time_ring.fill(u64::MAX);
        self.has_non_contiguous_push = false;
        self.ola_time_ring.fill(u64::MAX);
        self.ola_win_ring.fill(0.0);
        self.ola_weight_ring.fill(0.0);
        self.ola_win_mix_ring.fill(0.0);
        self.ola_pulse_ring.fill(0.0);
        self.ola_pulse_cov_ring.fill(0.0);
        self.pulse_scratch_val.fill(0.0);
        self.pulse_scratch_win.fill(0.0);
        self.marks.fill(SourcePulseMark::default());
        self.mark_write_idx = 0;
        self.mark_count = 0;
        self.next_output_time = 0;
        self.latest_pushed_time = None;
        let (init_alpha, init_beta) = match self.window_mode {
            WindowMode::SymmetricHann => (1.0, 1.0),
            WindowMode::AdaptiveAsymmetric => (0.80, 0.35),
        };
        let init_pulse_blend = match self.synthesis_mode {
            SynthesisMode::WindowedPsola => 0.0,
            SynthesisMode::LocalizedPulseRelocation => 1.0,
            SynthesisMode::AdaptiveHybrid => 0.5,
        };
        self.prev_alpha = init_alpha;
        self.prev_beta = init_beta;
        self.prev_hybrid_blend = 0.5;
        self.last_pulse_blend = init_pulse_blend;
        self.mode_ramp_start = init_pulse_blend;
        self.mode_ramp_step = 0;
        self.mode_ramp_total = 0;
        self.last_source_time = f64::NAN;
        self.prev_win_out_time = None;
        self.prev_win_right = 0.0;
        self.consecutive_bridges = 0;
        self.pulse_energy_guard = 1.0;
        self.in_power_ema = 0.0;
        self.out_power_ema = 0.0;
        self.rms_comp_gain = 1.0;
        let _ = self.low_sample_rate;
    }

    #[inline]
    fn is_method_a_bridge_eligible(&self) -> bool {
        match self.synthesis_mode {
            SynthesisMode::WindowedPsola => true,
            SynthesisMode::LocalizedPulseRelocation => {
                self.mode_ramp_step < self.mode_ramp_total && self.last_pulse_blend < 0.99
            }
            SynthesisMode::AdaptiveHybrid => self.last_pulse_blend < 0.85,
        }
    }

    #[inline]
    fn clear_ola_slot(&mut self, slot: usize) {
        self.ola_time_ring[slot] = u64::MAX;
        self.ola_win_ring[slot] = 0.0;
        self.ola_weight_ring[slot] = 0.0;
        self.ola_win_mix_ring[slot] = 0.0;
        self.ola_pulse_ring[slot] = 0.0;
        self.ola_pulse_cov_ring[slot] = 0.0;
    }

    fn select_causal_mark(
        &self,
        synth_time: f64,
        output_time: f64,
        pitch_ratio: f64,
        causal_input_limit: u64,
        max_output_horizon: u64,
    ) -> Option<SelectedMark> {
        let start = (self.mark_write_idx + MAX_MARKS - self.mark_count) % MAX_MARKS;
        let avail_out_left = output_time - self.next_output_time as f64;

        let mut best: Option<SelectedMark> = None;
        let mut best_dist = f64::INFINITY;

        for offset in 0..self.mark_count {
            let idx = (start + offset) % MAX_MARKS;
            let mark = self.marks[idx];
            let source_period = 0.5 * (mark.period_prev + mark.period_next);
            let synth_period = source_period / pitch_ratio;

            let (base_left, base_right, alpha, beta) = choose_window_flanks(
                self.window_mode,
                mark.period_prev,
                mark.period_next,
                mark.localization,
                pitch_ratio,
                self.prev_alpha,
                self.prev_beta,
            );

            let min_feasible_left = match self.window_mode {
                WindowMode::SymmetricHann => mark.period_prev,
                WindowMode::AdaptiveAsymmetric => {
                    adaptive_left_budget(mark.period_prev, self.fixed_delay_low)
                }
            };

            let ramp_active = self.mode_ramp_step < self.mode_ramp_total;
            let need_a = ramp_active
                || matches!(
                    self.synthesis_mode,
                    SynthesisMode::WindowedPsola | SynthesisMode::AdaptiveHybrid
                );
            let need_b = ramp_active
                || matches!(
                    self.synthesis_mode,
                    SynthesisMode::LocalizedPulseRelocation | SynthesisMode::AdaptiveHybrid
                );

            let path_a = if need_a {
                self.evaluate_path_a(
                    mark,
                    output_time,
                    avail_out_left,
                    base_left,
                    base_right,
                    min_feasible_left,
                    synth_period,
                    causal_input_limit,
                    max_output_horizon,
                )
            } else {
                None
            };

            let path_b = if need_b {
                self.evaluate_path_b(
                    mark,
                    output_time,
                    avail_out_left,
                    base_left,
                    base_right,
                    min_feasible_left,
                    causal_input_limit,
                    max_output_horizon,
                )
            } else {
                None
            };

            let viable = if ramp_active {
                path_a.is_some() || path_b.is_some()
            } else {
                match self.synthesis_mode {
                    SynthesisMode::WindowedPsola => path_a.is_some(),
                    SynthesisMode::LocalizedPulseRelocation => path_b.is_some(),
                    SynthesisMode::AdaptiveHybrid => path_a.is_some() || path_b.is_some(),
                }
            };
            if !viable {
                continue;
            }

            let dist = (mark.time - synth_time).abs();
            let both_viable = path_a.is_some() && path_b.is_some();
            let better = match best {
                None => true,
                Some(prev_best) => {
                    let prev_both = prev_best.path_a.is_some() && prev_best.path_b.is_some();
                    if (dist - best_dist).abs() > 1e-9 {
                        dist < best_dist
                    } else if both_viable != prev_both {
                        both_viable
                    } else if (mark.confidence - prev_best.mark.confidence).abs() > 1e-6 {
                        mark.confidence > prev_best.mark.confidence
                    } else {
                        mark.time > prev_best.mark.time
                    }
                }
            };

            if better {
                best_dist = dist;
                best = Some(SelectedMark {
                    mark,
                    queue_offset: offset,
                    path_a,
                    path_b,
                    alpha,
                    beta,
                });
            }
        }

        best
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_path_a(
        &self,
        mark: SourcePulseMark,
        output_time: f64,
        avail_out_left: f64,
        base_left: f64,
        base_right: f64,
        min_feasible_left: f64,
        synth_period: f64,
        causal_input_limit: u64,
        max_output_horizon: u64,
    ) -> Option<PathASupport> {
        let emitted_i64 = self.next_output_time as i64;
        let (deadline_left, left_fallback) = resolve_feasible_left_flank(
            output_time,
            emitted_i64,
            avail_out_left,
            base_left,
            min_feasible_left,
        )?;
        let mut win_left = deadline_left;

        // Check actual separation from the previous Method A grain (`prev_right + curr_left`).
        if let Some(prev_t) = self.prev_win_out_time {
            if output_time > prev_t {
                let sep = output_time - prev_t;
                let prev_right_edge = prev_t + self.prev_win_right;
                // Target `prev_right + curr_left >= 1.15 * sep` (and >= 4 samples overlap) so the
                // equal-weight crossing stays above `WEIGHT_EXACT_NORM_THRESHOLD`.
                let min_overlap_left = (output_time - prev_right_edge) + 4.0;
                let needed_left = (1.15 * sep - self.prev_win_right).max(min_overlap_left);
                if needed_left > win_left {
                    let max_allowed_left = avail_out_left.min((RING_SIZE / 4) as f64);
                    let extended = needed_left.min(max_allowed_left);
                    if extended > win_left
                        && first_active_out_index(output_time, extended) >= emitted_i64
                    {
                        win_left = extended;
                    }
                }
            }
        }

        let covers_prev_gap = match self.prev_win_out_time {
            Some(prev_t) if output_time > prev_t => {
                let sep = output_time - prev_t;
                let total_flank = self.prev_win_right + win_left;
                if sep >= total_flank || total_flank <= 0.0 {
                    false
                } else {
                    let c = (FRAC_PI_2 * (sep / total_flank)).cos();
                    2.0 * c * c >= WEIGHT_EXACT_NORM_THRESHOLD
                }
            }
            _ => true,
        };

        // Proactively extend output right flank so the next mark's feasible left flank is
        // covered without zero-weight gaps even at `-12` semitones or tight delay budgets.
        // Source reads remain strictly bounded by `base_right` via `map_windowed_source_tau`.
        let expected_next_left = base_left.min(avail_out_left.max(min_feasible_left));
        let target_span = METHOD_A_SPAN_FACTOR * synth_period;
        let win_right = (target_span - expected_next_left)
            .max(base_right)
            .min((MAX_GRAIN_LEN - 8) as f64);

        let start_i64 = first_active_out_index(output_time, win_left);
        let end_i64 = last_active_out_index(output_time, win_right);
        if start_i64 < emitted_i64 || !(start_i64..max_output_horizon as i64).contains(&end_i64) {
            return None;
        }
        let start_idx = start_i64 as u64;
        let end_idx = end_i64 as u64;

        // Compute exact source tap interval actually read by `map_windowed_source_tau`.
        let left_mapped = win_left > mark.period_prev;
        let right_mapped = win_right > base_right;
        let min_src_pos = if left_mapped {
            mark.time - 0.85 * mark.period_prev
        } else {
            mark.time + (start_idx as f64 - output_time)
        };
        let max_src_pos = if right_mapped {
            mark.time + base_right
        } else {
            mark.time + (end_idx as f64 - output_time)
        };

        let resident = if !left_mapped && !right_mapped {
            self.is_unmapped_stencil_resident(
                mark.time,
                output_time,
                start_idx,
                end_idx,
                causal_input_limit,
            )
        } else {
            self.is_stencil_resident(min_src_pos, max_src_pos, true, causal_input_limit)
        };
        if !resident {
            return None;
        }

        Some(PathASupport {
            base_right,
            deadline_left,
            left_fallback,
            win_left,
            win_right,
            start_idx,
            end_idx,
            covers_prev_gap,
            left_mapped,
            right_mapped,
            min_src_pos,
            max_src_pos,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_path_b(
        &self,
        mark: SourcePulseMark,
        output_time: f64,
        avail_out_left: f64,
        base_left: f64,
        base_right: f64,
        min_feasible_left: f64,
        causal_input_limit: u64,
        max_output_horizon: u64,
    ) -> Option<PathBSupport> {
        let emitted_i64 = self.next_output_time as i64;
        let (pulse_left, left_fallback) = resolve_feasible_left_flank(
            output_time,
            emitted_i64,
            avail_out_left,
            base_left,
            min_feasible_left,
        )?;
        let pulse_right = base_right;

        let start_i64 = first_active_out_index(output_time, pulse_left);
        let end_i64 = last_active_out_index(output_time, pulse_right);
        if start_i64 < emitted_i64 || !(start_i64..max_output_horizon as i64).contains(&end_i64) {
            return None;
        }
        let start_idx = start_i64 as u64;
        let end_idx = end_i64 as u64;
        if (end_idx - start_idx + 1) as usize > MAX_GRAIN_LEN {
            return None;
        }

        if !self.is_unmapped_stencil_resident(
            mark.time,
            output_time,
            start_idx,
            end_idx,
            causal_input_limit,
        ) {
            return None;
        }

        Some(PathBSupport {
            pulse_left,
            pulse_right,
            left_fallback,
            start_idx,
            end_idx,
        })
    }

    /// Inserts a causal Method A bridging grain ahead of `output_time` when an active stream
    /// approaches the end of its previously queued right flank (e.g. after an abrupt `1.0 -> 0.5`
    /// ratio drop). Uses strict `causal_input_limit = output_time` and never mutates adaptive
    /// window/hybrid state.
    fn try_render_causal_bridge(&mut self, output_time: u64) {
        if self.mark_count == 0 {
            return;
        }
        let causal_input_limit = output_time;
        let max_out_i64 = self.next_output_time.saturating_add((RING_SIZE - 4) as u64) as i64;
        let emitted_i64 = output_time as i64;
        let target_synth = (output_time as f64 - self.fixed_delay_low as f64).max(0.0);
        let start = (self.mark_write_idx + MAX_MARKS - self.mark_count) % MAX_MARKS;

        let mut best_params: Option<WindowedGrainParams> = None;
        let mut best_dist = f64::INFINITY;

        for offset in 0..self.mark_count {
            let idx = (start + offset) % MAX_MARKS;
            let mark = self.marks[idx];
            let source_period = 0.5 * (mark.period_prev + mark.period_next);
            let dist = (mark.time - target_synth).abs();
            if dist > 2.5 * source_period || dist >= best_dist {
                continue;
            }

            let (_, base_right, _, _) = choose_window_flanks(
                self.window_mode,
                mark.period_prev,
                mark.period_next,
                mark.localization,
                1.0,
                self.prev_alpha,
                self.prev_beta,
            );
            let bridge_left = match self.window_mode {
                WindowMode::SymmetricHann => mark.period_prev,
                WindowMode::AdaptiveAsymmetric => MIN_ASYM_ALPHA * mark.period_prev,
            };
            let bridge_out = output_time as f64 + bridge_left;
            let bridge_right = (METHOD_A_SPAN_FACTOR * source_period)
                .max(base_right)
                .min((MAX_GRAIN_LEN - 8) as f64);

            let start_i64 = first_active_out_index(bridge_out, bridge_left);
            let end_i64 = last_active_out_index(bridge_out, bridge_right);
            if start_i64 < emitted_i64 || !(start_i64..max_out_i64).contains(&end_i64) {
                continue;
            }
            let start_idx = start_i64 as u64;
            let end_idx = end_i64 as u64;
            let right_mapped = bridge_right > base_right;
            let min_src_pos = mark.time + (start_idx as f64 - bridge_out);
            let max_src_pos = if right_mapped {
                mark.time + base_right
            } else {
                mark.time + (end_idx as f64 - bridge_out)
            };

            let resident = if !right_mapped {
                self.is_unmapped_stencil_resident(
                    mark.time,
                    bridge_out,
                    start_idx,
                    end_idx,
                    causal_input_limit,
                )
            } else {
                self.is_stencil_resident(min_src_pos, max_src_pos, true, causal_input_limit)
            };
            if !resident {
                continue;
            }

            let mix_scale = (1.0 - self.last_pulse_blend).clamp(0.25, 1.0);
            best_dist = dist;
            best_params = Some(WindowedGrainParams {
                source_time: mark.time,
                output_time: bridge_out,
                base_right,
                win_left: bridge_left,
                win_right: bridge_right,
                period_prev: mark.period_prev,
                mix_scale,
                causal_input_limit,
                start_idx,
                end_idx,
                left_mapped: false,
                right_mapped,
                min_src_pos,
                max_src_pos,
            });
        }

        if let Some(params) = best_params {
            let bridge_out = params.output_time;
            let bridge_right = params.win_right;
            self.overlap_add_windowed(params);
            self.prev_win_out_time = Some(bridge_out);
            self.prev_win_right = bridge_right;
            self.consecutive_bridges = self.consecutive_bridges.saturating_add(1);
        }
    }

    /// Inserts causal bridging grain(s) when `schedule_at` detects a future uncovered gap
    /// between `prev_win_out_time + prev_win_right` and `output_time - curr_win_left`.
    #[allow(clippy::too_many_arguments)]
    fn try_bridge_future_gap(
        &mut self,
        mark: SourcePulseMark,
        output_time: f64,
        curr_win_left: f64,
        base_right: f64,
        mix_scale: f64,
        causal_input_limit: u64,
        max_output_horizon: u64,
    ) {
        let Some(prev_t) = self.prev_win_out_time else {
            return;
        };
        if output_time <= prev_t {
            return;
        }
        let emitted_i64 = self.next_output_time as i64;
        let target_left_edge = output_time - curr_win_left;
        let mut cur_edge = prev_t + self.prev_win_right;
        if cur_edge < self.next_output_time as f64 {
            return;
        }

        let bridge_left = match self.window_mode {
            WindowMode::SymmetricHann => mark.period_prev,
            WindowMode::AdaptiveAsymmetric => MIN_ASYM_ALPHA * mark.period_prev,
        };
        let overlap = (0.25 * bridge_left).clamp(16.0, 40.0);

        for _ in 0..MAX_CONSECUTIVE_BRIDGES {
            if cur_edge >= target_left_edge + 8.0 {
                break;
            }
            let min_center = self.next_output_time as f64 + bridge_left;
            let bridge_out = (cur_edge - overlap + bridge_left).max(min_center);
            if bridge_out >= output_time - 4.0 {
                break;
            }
            let bridge_right = (target_left_edge - bridge_out + overlap)
                .max(base_right)
                .min((MAX_GRAIN_LEN - 8) as f64);

            let start_i64 = first_active_out_index(bridge_out, bridge_left);
            let end_i64 = last_active_out_index(bridge_out, bridge_right);
            let max_out_i64 = max_output_horizon as i64;
            if start_i64 < emitted_i64 || !(start_i64..max_out_i64).contains(&end_i64) {
                break;
            }
            let start_idx = start_i64 as u64;
            let end_idx = end_i64 as u64;
            let right_mapped = bridge_right > base_right;
            let min_src_pos = mark.time + (start_idx as f64 - bridge_out);
            let max_src_pos = if right_mapped {
                mark.time + base_right
            } else {
                mark.time + (end_idx as f64 - bridge_out)
            };

            let resident = if !right_mapped {
                self.is_unmapped_stencil_resident(
                    mark.time,
                    bridge_out,
                    start_idx,
                    end_idx,
                    causal_input_limit,
                )
            } else {
                self.is_stencil_resident(min_src_pos, max_src_pos, true, causal_input_limit)
            };
            if !resident {
                break;
            }

            self.overlap_add_windowed(WindowedGrainParams {
                source_time: mark.time,
                output_time: bridge_out,
                base_right,
                win_left: bridge_left,
                win_right: bridge_right,
                period_prev: mark.period_prev,
                mix_scale,
                causal_input_limit,
                start_idx,
                end_idx,
                left_mapped: false,
                right_mapped,
                min_src_pos,
                max_src_pos,
            });
            cur_edge = bridge_out + bridge_right;
        }
    }

    fn find_causal_neighbor_mark(
        &self,
        selected_offset: usize,
        selected_mark: SourcePulseMark,
        output_time: f64,
        start_idx: u64,
        end_idx: u64,
        causal_input_limit: u64,
    ) -> Option<SourcePulseMark> {
        if selected_offset == 0 || self.mark_count < 2 {
            return None;
        }
        let start = (self.mark_write_idx + MAX_MARKS - self.mark_count) % MAX_MARKS;
        let max_prev_time = selected_mark.time - 0.25 * selected_mark.period_prev;
        for rev_offset in (0..selected_offset).rev() {
            let prev_idx = (start + rev_offset) % MAX_MARKS;
            let prev_mark = self.marks[prev_idx];
            if prev_mark.time >= max_prev_time {
                continue;
            }
            if self.is_unmapped_stencil_resident(
                prev_mark.time,
                output_time,
                start_idx,
                end_idx,
                causal_input_limit,
            ) {
                return Some(prev_mark);
            }
            return None;
        }
        None
    }

    fn overlap_add_windowed(&mut self, params: WindowedGrainParams) {
        let mapped = params.left_mapped || params.right_mapped;
        let (shift_int, shift_frac) = split_shift(params.source_time, params.output_time);

        for out_idx in params.start_idx..=params.end_idx {
            let tau = out_idx as f64 - params.output_time;
            let w = asymmetric_window_value(tau, params.win_left, params.win_right);
            if w <= 0.0 {
                continue;
            }
            let s = if !mapped {
                self.read_periodic_cubic_at(
                    out_idx as i64 + shift_int,
                    shift_frac,
                    params.causal_input_limit,
                )
            } else {
                let src_tau = map_windowed_source_tau(
                    tau,
                    params.base_right,
                    params.win_left,
                    params.win_right,
                    params.period_prev,
                );
                let raw_src = params.source_time + src_tau;
                let src_pos = raw_src.clamp(params.min_src_pos, params.max_src_pos);
                self.read_periodic_cubic(src_pos, params.causal_input_limit)
            };
            let slot = (out_idx as usize) & RING_MASK;
            if self.ola_time_ring[slot] != out_idx {
                self.clear_ola_slot(slot);
                self.ola_time_ring[slot] = out_idx;
            }
            self.ola_win_ring[slot] += params.mix_scale * w * s;
            self.ola_weight_ring[slot] += w;
            self.ola_win_mix_ring[slot] += params.mix_scale * w;
        }
    }

    fn overlap_add_localized_pulse(&mut self, params: LocalizedGrainParams) {
        let span = (params.end_idx - params.start_idx + 1) as usize;
        if !(1..=MAX_GRAIN_LEN).contains(&span) {
            return;
        }

        // When raising pitch and reusing the same source mark, gently blend with the
        // adjacent causal source pulse to reduce mechanical buzziness.
        let neighbor_blend = if params.neighbor.is_some()
            && params.pitch_ratio > 1.0
            && (params.mark.time - self.last_source_time).abs() < 1e-6
        {
            (1.0 - 1.0 / params.pitch_ratio).clamp(0.0, 0.35)
        } else {
            0.0
        };

        let (mark_shift_int, mark_shift_frac) = split_shift(params.mark.time, params.output_time);
        let neighbor_shift = params
            .neighbor
            .filter(|_| neighbor_blend > 0.0)
            .map(|nb| split_shift(nb.time, params.output_time));

        // Single pass: evaluate window and 4-point cubic samples once into preallocated scratch.
        let mut extracted_energy = 0.0;
        for i in 0..span {
            let out_idx = params.start_idx + i as u64;
            let tau = out_idx as f64 - params.output_time;
            let w = asymmetric_window_value(tau, params.left_len, params.right_len);
            if w <= 0.0 {
                self.pulse_scratch_win[i] = 0.0;
                self.pulse_scratch_val[i] = 0.0;
                continue;
            }
            let mut s = self.read_periodic_cubic_at(
                out_idx as i64 + mark_shift_int,
                mark_shift_frac,
                params.causal_input_limit,
            );
            if let Some((nb_shift_int, nb_shift_frac)) = neighbor_shift {
                let nb_s = self.read_periodic_cubic_at(
                    out_idx as i64 + nb_shift_int,
                    nb_shift_frac,
                    params.causal_input_limit,
                );
                s = (1.0 - neighbor_blend) * s + neighbor_blend * nb_s;
            }
            let ws = w * s;
            self.pulse_scratch_win[i] = w;
            self.pulse_scratch_val[i] = ws;
            extracted_energy += ws * ws;
        }

        let cycle_end = ((params.mark.time + params.right_len).floor().max(0.0) as u64)
            .min(params.causal_input_limit);
        let cycle_len = params.source_period.round().max(1.0) as u64;
        let target_guard = if cycle_end + 1 >= cycle_len {
            let cycle_start = cycle_end + 1 - cycle_len;
            if self.is_exact_range_resident(cycle_start, cycle_end, params.causal_input_limit) {
                let mut cycle_energy = 0.0;
                for t in cycle_start..=cycle_end {
                    let s = self.read_periodic_exact(t);
                    cycle_energy += s * s;
                }
                if extracted_energy > 1e-12 && cycle_energy > 1e-12 {
                    (cycle_energy / extracted_energy).sqrt().clamp(0.75, 1.75)
                } else {
                    1.0
                }
            } else {
                1.0
            }
        } else {
            1.0
        };

        self.pulse_energy_guard = 0.75 * self.pulse_energy_guard + 0.25 * target_guard;
        let amp = (1.0 / params.pitch_ratio.sqrt()) * self.pulse_energy_guard * params.mix_scale;

        for i in 0..span {
            let w = self.pulse_scratch_win[i];
            if w <= 0.0 {
                continue;
            }
            let out_idx = params.start_idx + i as u64;
            let slot = (out_idx as usize) & RING_MASK;
            if self.ola_time_ring[slot] != out_idx {
                self.clear_ola_slot(slot);
                self.ola_time_ring[slot] = out_idx;
            }
            self.ola_pulse_ring[slot] += amp * self.pulse_scratch_val[i];
            self.ola_pulse_cov_ring[slot] += w * params.mix_scale;
        }
    }

    #[inline]
    fn is_sample_resident(&self, time: u64, causal_input_limit: u64) -> bool {
        time <= causal_input_limit && self.periodic_time_ring[(time as usize) & RING_MASK] == time
    }

    #[inline]
    fn is_exact_range_resident(&self, first: u64, last: u64, causal_input_limit: u64) -> bool {
        if first > last || last > causal_input_limit || (last - first) >= RING_SIZE as u64 {
            return false;
        }
        if !self.has_non_contiguous_push {
            self.is_sample_resident(first, causal_input_limit)
                && self.is_sample_resident(last, causal_input_limit)
        } else {
            for t in first..=last {
                if !self.is_sample_resident(t, causal_input_limit) {
                    return false;
                }
            }
            true
        }
    }

    /// Verifies that every integer tap required by an unmapped 4-point Catmull-Rom grain
    /// over `start_idx..=end_idx` is genuinely resident and `<= causal_input_limit`, using
    /// exact `i64`/`u64` integer tap indices derived from `split_shift`.
    fn is_unmapped_stencil_resident(
        &self,
        source_time: f64,
        output_time: f64,
        start_idx: u64,
        end_idx: u64,
        causal_input_limit: u64,
    ) -> bool {
        if start_idx > end_idx {
            return false;
        }
        let (shift_int, shift_frac) = split_shift(source_time, output_time);
        let first_i1 = start_idx as i64 + shift_int;
        let last_i1 = end_idx as i64 + shift_int;
        let fractional = shift_frac > 1e-12;

        if last_i1 < 0 {
            return self.is_sample_resident(0, causal_input_limit);
        }

        let last_tap = if fractional {
            (last_i1 as u64).saturating_add(2)
        } else {
            last_i1 as u64
        };
        if last_tap > causal_input_limit {
            return false;
        }

        let first_tap = if first_i1 < 0 {
            0u64
        } else if fractional {
            (first_i1 as u64).saturating_sub(1)
        } else {
            first_i1 as u64
        };

        self.is_exact_range_resident(first_tap, last_tap, causal_input_limit)
    }

    /// Verifies that every integer tap required by the 4-point Catmull-Rom stencil across
    /// `[min_src_pos, max_src_pos]` is genuinely resident and `<= causal_input_limit` using exact
    /// integer `u64` comparisons.
    fn is_stencil_resident(
        &self,
        min_src_pos: f64,
        max_src_pos: f64,
        force_fractional: bool,
        causal_input_limit: u64,
    ) -> bool {
        if !min_src_pos.is_finite() || !max_src_pos.is_finite() || max_src_pos < min_src_pos {
            return false;
        }
        if max_src_pos < 0.0 {
            return self.is_sample_resident(0, causal_input_limit);
        }

        let last_i1 = max_src_pos.floor() as u64;
        let last_frac = max_src_pos - last_i1 as f64;
        let last_tap = if force_fractional || last_frac > 1e-12 {
            last_i1.saturating_add(2)
        } else {
            last_i1
        };
        if last_tap > causal_input_limit {
            return false;
        }

        let first_tap = if min_src_pos < 0.0 {
            0u64
        } else {
            let first_i1 = min_src_pos.floor() as u64;
            let first_frac = min_src_pos - first_i1 as f64;
            if force_fractional || first_frac > 1e-12 {
                first_i1.saturating_sub(1)
            } else {
                first_i1
            }
        };

        self.is_exact_range_resident(first_tap, last_tap, causal_input_limit)
    }

    #[inline]
    fn read_periodic_exact(&self, time: u64) -> f64 {
        let slot = (time as usize) & RING_MASK;
        if self.periodic_time_ring[slot] == time {
            self.periodic_ring[slot]
        } else {
            0.0
        }
    }

    /// Exact integer-indexed 4-point Catmull-Rom cubic interpolation strictly bounded to
    /// `<= causal_input_limit`. Uses causal pre-roll silence (`0.0`) for `i1 < 0` and
    /// bounded `y0 = 0.0` at `i1 == 0`.
    #[inline]
    fn read_periodic_cubic_at(&self, i1: i64, frac: f64, causal_input_limit: u64) -> f64 {
        if i1 < 0 {
            return 0.0;
        }
        let idx = i1 as u64;
        if frac <= 1e-12 {
            if idx > causal_input_limit {
                return 0.0;
            }
            return self.read_periodic_exact(idx);
        }

        if idx.saturating_add(2) > causal_input_limit {
            return 0.0;
        }
        let y0 = if idx == 0 {
            0.0
        } else {
            self.read_periodic_exact(idx - 1)
        };
        let y1 = self.read_periodic_exact(idx);
        let y2 = self.read_periodic_exact(idx + 1);
        let y3 = self.read_periodic_exact(idx + 2);
        let t = frac;
        let t2 = t * t;
        let t3 = t2 * t;
        0.5 * ((2.0 * y1)
            + (-y0 + y2) * t
            + (2.0 * y0 - 5.0 * y1 + 4.0 * y2 - y3) * t2
            + (-y0 + 3.0 * y1 - 3.0 * y2 + y3) * t3)
    }

    /// 4-point Catmull-Rom cubic interpolation strictly bounded to `<= causal_input_limit`.
    /// Uses causal pre-roll silence (`0.0`) for `pos < 0.0` and bounded `y0 = 0.0` at `i1 == 0`.
    #[inline]
    fn read_periodic_cubic(&self, pos: f64, causal_input_limit: u64) -> f64 {
        if !pos.is_finite() || pos < 0.0 {
            return 0.0;
        }
        let i1 = pos.floor() as u64;
        let frac = pos - i1 as f64;
        self.read_periodic_cubic_at(i1 as i64, frac, causal_input_limit)
    }
}

#[derive(Clone, Copy)]
struct PathASupport {
    base_right: f64,
    deadline_left: f64,
    left_fallback: LeftFlankFallback,
    win_left: f64,
    win_right: f64,
    start_idx: u64,
    end_idx: u64,
    covers_prev_gap: bool,
    left_mapped: bool,
    right_mapped: bool,
    min_src_pos: f64,
    max_src_pos: f64,
}

#[derive(Clone, Copy)]
struct PathBSupport {
    pulse_left: f64,
    pulse_right: f64,
    left_fallback: LeftFlankFallback,
    start_idx: u64,
    end_idx: u64,
}

#[derive(Clone, Copy)]
struct SelectedMark {
    mark: SourcePulseMark,
    queue_offset: usize,
    path_a: Option<PathASupport>,
    path_b: Option<PathBSupport>,
    alpha: f64,
    beta: f64,
}

struct WindowedGrainParams {
    source_time: f64,
    output_time: f64,
    base_right: f64,
    win_left: f64,
    win_right: f64,
    period_prev: f64,
    mix_scale: f64,
    causal_input_limit: u64,
    start_idx: u64,
    end_idx: u64,
    left_mapped: bool,
    right_mapped: bool,
    min_src_pos: f64,
    max_src_pos: f64,
}

struct LocalizedGrainParams {
    mark: SourcePulseMark,
    neighbor: Option<SourcePulseMark>,
    output_time: f64,
    left_len: f64,
    right_len: f64,
    source_period: f64,
    pitch_ratio: f64,
    mix_scale: f64,
    causal_input_limit: u64,
    start_idx: u64,
    end_idx: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    const LOW_RATE: f64 = 24_000.0;

    /// Generates a realistic glottal-excitation-like periodic residual pulse train
    /// with sub-sample peak precision and known exact GCI locations.
    fn make_glottal_residual(
        num_samples: usize,
        period: f64,
        pulse_sigma: f64,
        modulate_amp: bool,
    ) -> (Vec<f64>, Vec<SourcePulseMark>) {
        let mut signal = vec![0.0; num_samples];
        let mut marks = Vec::new();

        let mut gci = 0.5 * period;
        let mut idx = 0usize;
        while gci < num_samples as f64 {
            let amp = if modulate_amp {
                0.75 + 0.25 * (2.0 * PI * (idx as f64) / 13.0).sin()
            } else {
                1.0
            };
            let start = ((gci - 5.0 * pulse_sigma).floor().max(0.0)) as usize;
            let end = ((gci + 5.0 * pulse_sigma).ceil() as usize).min(num_samples - 1);
            for (n, sample) in signal.iter_mut().enumerate().take(end + 1).skip(start) {
                let dt = n as f64 - gci;
                let env = (-0.5 * (dt / pulse_sigma).powi(2)).exp();
                *sample += amp * env * (1.0 - 0.35 * (dt / pulse_sigma).powi(2));
            }
            marks.push(SourcePulseMark {
                time: gci,
                period_prev: period,
                period_next: period,
                confidence: 0.98,
                localization: 0.9,
            });
            gci += period;
            idx += 1;
        }

        (signal, marks)
    }

    /// Evaluates a continuous-time diffuse high-frequency-rich harmonic residual at timestamp `t`.
    fn eval_diffuse_harmonic(t: f64, period: f64, max_harmonic: usize, offset: f64) -> f64 {
        let phase_base = 2.0 * PI * (t - offset) / period;
        let mut acc = 0.0;
        for h in 1..=max_harmonic {
            let weight = 1.0 / (h as f64).powf(0.65);
            // Smoothly dispersed phases so energy is diffuse rather than an impulse.
            let disp = 0.7 * ((h * h) as f64);
            acc += weight * (h as f64 * phase_base + disp).cos();
        }
        acc / (max_harmonic as f64).sqrt()
    }

    /// Generates a diffuse, non-impulsive, high-frequency-rich harmonic residual
    /// (energy spread smoothly across the entire cycle, like breathy/falsetto excitation).
    fn make_diffuse_harmonic_residual(
        num_samples: usize,
        period: f64,
        localization: f64,
    ) -> (Vec<f64>, Vec<SourcePulseMark>) {
        let mut signal = vec![0.0; num_samples];
        let f0 = LOW_RATE / period;
        let max_harmonic = ((6_000.0 / f0).floor() as usize).clamp(4, 24);
        let offset = 0.5 * period;

        for (n, sample) in signal.iter_mut().enumerate() {
            *sample = eval_diffuse_harmonic(n as f64, period, max_harmonic, offset);
        }

        let mut marks = Vec::new();
        let mut gci = offset;
        while gci < num_samples as f64 {
            marks.push(SourcePulseMark {
                time: gci,
                period_prev: period,
                period_next: period,
                confidence: 0.9,
                localization,
            });
            gci += period;
        }

        (signal, marks)
    }

    fn rms(slice: &[f64]) -> f64 {
        if slice.is_empty() {
            return 0.0;
        }
        let sum_sq: f64 = slice.iter().map(|&x| x * x).sum();
        (sum_sq / slice.len() as f64).sqrt()
    }

    /// Estimates fundamental period using normalized autocorrelation with parabolic peak refinement.
    fn estimate_period_autocorr(signal: &[f64], min_lag: usize, max_lag: usize) -> f64 {
        let n = signal.len();
        let mut best_lag = min_lag;
        let mut best_corr = f64::NEG_INFINITY;
        let mut corrs = vec![0.0; max_lag + 1];

        for lag in min_lag..=max_lag {
            let len = n.saturating_sub(lag);
            if len == 0 {
                continue;
            }
            let mut num = 0.0;
            let mut e1 = 0.0;
            let mut e2 = 0.0;
            for i in 0..len {
                let a = signal[i];
                let b = signal[i + lag];
                num += a * b;
                e1 += a * a;
                e2 += b * b;
            }
            let denom = (e1 * e2).sqrt();
            let corr = if denom > 1e-12 { num / denom } else { 0.0 };
            corrs[lag] = corr;
            if corr > best_corr {
                best_corr = corr;
                best_lag = lag;
            }
        }

        if best_lag > min_lag && best_lag < max_lag {
            let c_prev = corrs[best_lag - 1];
            let c_curr = corrs[best_lag];
            let c_next = corrs[best_lag + 1];
            let denom = c_prev - 2.0 * c_curr + c_next;
            if denom.abs() > 1e-12 {
                let delta = 0.5 * (c_prev - c_next) / denom;
                return best_lag as f64 + delta.clamp(-0.5, 0.5);
            }
        }
        best_lag as f64
    }

    struct StreamParams {
        period: f64,
        pitch_ratio: f64,
        fixed_delay_low: usize,
        lookahead: usize,
        window_mode: WindowMode,
        synthesis_mode: SynthesisMode,
    }

    /// Streams `input` through `ResidualPsolaEngine` with a continuous pitch clock and fixed lookahead.
    fn run_stream(
        input: &[f64],
        marks: &[SourcePulseMark],
        params: StreamParams,
    ) -> (Vec<f64>, Vec<bool>, Vec<SynthesisMark>) {
        let mut engine = ResidualPsolaEngine::new(
            LOW_RATE,
            params.fixed_delay_low,
            params.window_mode,
            params.synthesis_mode,
        )
        .expect("valid engine configuration");
        let mut clock = ContinuousPitchClock::new();
        if let Some(first) = marks.first() {
            let phase = (-(first.time / params.period)).rem_euclid(1.0);
            clock.resync(phase);
        }

        let mut output = Vec::with_capacity(input.len());
        let mut coverage = Vec::with_capacity(input.len());
        let mut synth_marks = Vec::new();
        let mut next_mark_idx = 0usize;
        let mut clock_buf = [0.0_f64; 8];

        for (n, &sample) in input.iter().enumerate() {
            let t = n as u64;
            engine.push_periodic_sample(t, sample);

            while next_mark_idx < marks.len() && marks[next_mark_idx].time <= t as f64 {
                engine.push_source_mark(marks[next_mark_idx]);
                next_mark_idx += 1;
            }

            if n >= params.lookahead {
                let sched_sample = (n - params.lookahead) as u64;
                let count = clock.advance(
                    sched_sample,
                    params.period,
                    params.pitch_ratio,
                    &mut clock_buf,
                );
                for &synth_time in &clock_buf[..count] {
                    if let Some(sm) = engine.schedule_at(synth_time, params.pitch_ratio, t) {
                        synth_marks.push(sm);
                    }
                }
            }

            let (y, cov) = engine.pop_output(t);
            output.push(y);
            coverage.push(cov);
        }

        (output, coverage, synth_marks)
    }

    #[test]
    fn invalid_construction_fails_fast() {
        for &bad_rate in &[
            0.0,
            -24_000.0,
            f64::NAN,
            f64::INFINITY,
            500.0,
            15_999.0,
            26_001.0,
            500_000.0,
        ] {
            let res = ResidualPsolaEngine::new(
                bad_rate,
                200,
                WindowMode::SymmetricHann,
                SynthesisMode::WindowedPsola,
            );
            assert!(res.is_err(), "expected error for sample rate {bad_rate}");
        }
        for &bad_delay in &[0usize, RING_SIZE / 2, RING_SIZE] {
            let res = ResidualPsolaEngine::new(
                LOW_RATE,
                bad_delay,
                WindowMode::SymmetricHann,
                SynthesisMode::WindowedPsola,
            );
            assert!(res.is_err(), "expected error for delay {bad_delay}");
        }
        // Verify 70-1000 Hz is always supported across the entire accepted sample-rate range.
        for &rate in &[16_000.0, 22_050.0, 24_000.0, 26_000.0] {
            let eng = ResidualPsolaEngine::new(
                rate,
                200,
                WindowMode::AdaptiveAsymmetric,
                SynthesisMode::AdaptiveHybrid,
            )
            .expect("valid low sample rate");
            assert!(eng.min_period <= rate / 1_000.0);
            assert!(eng.max_period >= rate / 70.0);
        }
    }

    #[test]
    fn invalid_streaming_arguments_rejected_without_mutation() {
        let mut engine = ResidualPsolaEngine::new(
            LOW_RATE,
            200,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::AdaptiveHybrid,
        )
        .unwrap();

        for t in 0..400u64 {
            engine.push_periodic_sample(t, 0.5);
        }
        // Out-of-range sample timestamps and non-finite samples are ignored without mutation.
        engine.push_periodic_sample(u64::MAX, 1.0);
        engine.push_periodic_sample(MAX_EXACT_TIMESTAMP, 1.0);
        engine.push_periodic_sample(400, f64::NAN);
        engine.push_periodic_sample(400, f64::INFINITY);
        assert_eq!(engine.latest_pushed_time, Some(399));
        assert!(!engine.is_sample_resident(400, 400));

        // ContinuousPitchClock rejects invalid periods, ratios, extreme finite pairs
        // (such as `period = f64::MAX, ratio = f64::MAX`), and out-of-range timestamps
        // without mutating phase.
        let mut clock = ContinuousPitchClock::new();
        clock.resync(0.37);
        let phase_before = clock.phase();
        let comp_before = clock.phase_comp;
        let mut cbuf = [0.0_f64; 8];
        for &(bad_period, bad_ratio) in &[
            (0.5, 1.0),
            (f64::NAN, 1.0),
            (f64::MAX, f64::MAX),
            (1e12, 1e12),
            (5_000.0, 1.0),
            (100.0, 0.01),
            (100.0, 16.0),
            (1.0, 6.0),
            (100.0, f64::MAX),
        ] {
            assert_eq!(clock.advance(10, bad_period, bad_ratio, &mut cbuf), 0);
        }
        assert_eq!(clock.advance(MAX_EXACT_TIMESTAMP, 100.0, 1.0, &mut cbuf), 0);
        assert_eq!(clock.phase().to_bits(), phase_before.to_bits());
        assert_eq!(clock.phase_comp.to_bits(), comp_before.to_bits());

        // Out-of-range finite periods and timestamps are rejected without mutating mark queue.
        let bad_marks = [
            SourcePulseMark {
                time: 200.0,
                period_prev: 0.5,
                period_next: 200.0,
                confidence: 1.0,
                localization: 0.8,
            },
            SourcePulseMark {
                time: 200.0,
                period_prev: 200.0,
                period_next: 1e9,
                confidence: 1.0,
                localization: 0.8,
            },
            SourcePulseMark {
                time: 200.0,
                period_prev: 5.0,
                period_next: 5.0,
                confidence: 1.0,
                localization: 0.8,
            },
            SourcePulseMark {
                time: 200.0,
                period_prev: 10_000.0,
                period_next: 10_000.0,
                confidence: 1.0,
                localization: 0.8,
            },
            SourcePulseMark {
                time: -1.0,
                period_prev: 200.0,
                period_next: 200.0,
                confidence: 1.0,
                localization: 0.8,
            },
            SourcePulseMark {
                time: 1e20,
                period_prev: 200.0,
                period_next: 200.0,
                confidence: 1.0,
                localization: 0.8,
            },
            SourcePulseMark {
                time: 200.0,
                period_prev: 200.0,
                period_next: 200.0,
                confidence: f64::NAN,
                localization: 0.8,
            },
        ];
        for bad in bad_marks {
            engine.push_source_mark(bad);
        }
        assert_eq!(engine.mark_count, 0);

        // Push one valid mark and snapshot adaptive state.
        engine.push_source_mark(SourcePulseMark {
            time: 200.0,
            period_prev: 200.0,
            period_next: 200.0,
            confidence: 0.95,
            localization: 0.9,
        });
        assert_eq!(engine.mark_count, 1);

        let alpha_before = engine.prev_alpha;
        let beta_before = engine.prev_beta;
        let blend_before = engine.prev_hybrid_blend;

        // Invalid finite pitch ratios and timestamps must return None with zero state mutation.
        assert!(engine.schedule_at(200.0, 0.1, 399).is_none());
        assert!(engine.schedule_at(200.0, 10.0, 399).is_none());
        assert!(engine.schedule_at(200.0, 0.0, 399).is_none());
        assert!(engine.schedule_at(200.0, -1.0, 399).is_none());
        assert!(engine.schedule_at(-5.0, 1.0, 399).is_none());
        assert!(engine.schedule_at(1e20, 1.0, 399).is_none());
        assert!(engine.schedule_at(200.0, 1.0, u64::MAX).is_none());

        assert_eq!(engine.prev_alpha.to_bits(), alpha_before.to_bits());
        assert_eq!(engine.prev_beta.to_bits(), beta_before.to_bits());
        assert_eq!(engine.prev_hybrid_blend.to_bits(), blend_before.to_bits());
        assert!(engine.last_source_time.is_nan());
    }

    #[test]
    fn continuous_pitch_clock_accuracy_sweep_and_boundaries() {
        let mut buf = [0.0_f64; 8];

        // Constant F0 across ratios 0.5, 1.0, 1.5, 2.0.
        for &f0 in &[120.0, 250.0] {
            let period = LOW_RATE / f0;
            for &ratio in &[0.5, 1.0, 1.5, 2.0] {
                let mut clock = ContinuousPitchClock::new();
                let mut marks = Vec::new();
                let total_samples = 24_000u64;

                for t in 0..total_samples {
                    let count = clock.advance(t, period, ratio, &mut buf);
                    for &m in &buf[..count] {
                        assert!(
                            (t as f64..(t + 1) as f64).contains(&m),
                            "mark {m} outside [{t}, {})",
                            t + 1
                        );
                        marks.push(m);
                    }
                }

                assert!(marks.len() > 20);
                let span = marks.last().unwrap() - marks.first().unwrap();
                let measured_freq = (marks.len() - 1) as f64 * LOW_RATE / span;
                let expected_freq = f0 * ratio;
                let rel_err = (measured_freq - expected_freq).abs() / expected_freq;
                assert!(
                    rel_err < 1e-3,
                    "f0={f0}, ratio={ratio}: expected {expected_freq} Hz, got {measured_freq} Hz (rel_err={rel_err})"
                );
            }
        }

        // Exact-integer crossing test (dyadic period = 64.0, ratio = 1.0 has exact binary step).
        let mut exact_clock = ContinuousPitchClock::new();
        let mut exact_marks = Vec::new();
        for t in 0..320u64 {
            let c = exact_clock.advance(t, 64.0, 1.0, &mut buf);
            for &m in &buf[..c] {
                assert!((t as f64..(t + 1) as f64).contains(&m));
                exact_marks.push(m);
            }
        }
        assert_eq!(exact_marks, vec![0.0, 64.0, 128.0, 192.0, 256.0]);

        // Non-dyadic rational periods (`1/50`, `1/100`, `1/3`): exact integer endpoints and counts.
        let mut p50_clock = ContinuousPitchClock::new();
        let mut p50_marks = Vec::new();
        for t in 0..250u64 {
            let c = p50_clock.advance(t, 50.0, 1.0, &mut buf);
            if t == 49 {
                assert_eq!(c, 0, "period=50 must defer exact boundary at t=49");
            } else if t == 50 {
                assert_eq!(c, 1, "period=50 must emit exact crossing at t=50");
                assert_eq!(buf[0], 50.0);
            }
            for &m in &buf[..c] {
                assert!((t as f64..(t + 1) as f64).contains(&m));
                p50_marks.push(m);
            }
        }
        assert_eq!(p50_marks, vec![0.0, 50.0, 100.0, 150.0, 200.0]);

        let mut dec_clock = ContinuousPitchClock::new();
        let mut dec_marks = Vec::new();
        for t in 0..500u64 {
            let c = dec_clock.advance(t, 100.0, 1.0, &mut buf);
            for &m in &buf[..c] {
                assert!((t as f64..(t + 1) as f64).contains(&m));
                dec_marks.push(m);
            }
        }
        assert_eq!(dec_marks.len(), 5);
        for (i, &m) in dec_marks.iter().enumerate() {
            assert!((m - (i as f64 * 100.0)).abs() < 1e-11);
        }

        let mut third_clock = ContinuousPitchClock::new();
        let mut third_marks = Vec::new();
        for t in 0..300u64 {
            let c = third_clock.advance(t, 3.0, 1.0, &mut buf);
            for &m in &buf[..c] {
                assert!((t as f64..(t + 1) as f64).contains(&m));
                third_marks.push(m);
            }
        }
        assert_eq!(third_marks.len(), 100);
        for (i, &m) in third_marks.iter().enumerate() {
            assert!((m - (i as f64 * 3.0)).abs() < 1e-11);
        }

        // ULP-near-boundary regression test: phase=0.99, delta=0.0100000000000002, sample_time=1000
        // (represented via valid period=100.0, ratio=1.00000000000002).
        let mut ulp_clock = ContinuousPitchClock::new();
        ulp_clock.resync(0.99);
        let ulp_ratio = 1.00000000000002_f64;
        let c0 = ulp_clock.advance(1000, 100.0, ulp_ratio, &mut buf);
        assert_eq!(c0, 1, "expected exactly 1 crossing at ULP boundary");
        assert!(
            (1000.0..1001.0).contains(&buf[0]),
            "ULP crossing rounded out of [1000, 1001): {}",
            buf[0]
        );
        // Next step must not duplicate the crossing.
        let c1 = ulp_clock.advance(1001, 100.0, ulp_ratio, &mut buf);
        assert_eq!(c1, 0, "unexpected duplicate crossing on sample 1001");

        // Compensated crossing edge case: `0.8125 + 0.5625000000000001 / 3.0000000000000004`
        // exceeds `1.0` strictly in double-double arithmetic, so it must emit 1 in-interval
        // crossing and retain its positive wrapped residual phase.
        let mut comp_clock = ContinuousPitchClock::new();
        comp_clock.resync(0.8125);
        let comp_period = 3.0000000000000004_f64;
        let comp_ratio = 0.5625000000000001_f64;
        let cc0 = comp_clock.advance(500, comp_period, comp_ratio, &mut buf);
        assert_eq!(cc0, 1, "compensated positive residual must emit 1 crossing");
        assert!(
            (500.0..501.0).contains(&buf[0]),
            "compensated crossing out of [500, 501): {}",
            buf[0]
        );
        assert!(
            comp_clock.phase() > 0.0,
            "positive wrapped residual phase must be retained, got {}",
            comp_clock.phase()
        );
        let cc1 = comp_clock.advance(501, comp_period, comp_ratio, &mut buf);
        assert_eq!(cc1, 0, "duplicate crossing after compensated step");

        // Sub-1e-24 compensated residual repro (`hi = 1.0, lo = 1.23e-32`): unsnapped
        // compensated comparison must emit 1 in-interval crossing and retain `phase > 0.0`.
        let mut tiny_clock = ContinuousPitchClock::new();
        tiny_clock.resync(0.99996337890625);
        let tiny_period = 4095.9999999999977_f64;
        let tiny_ratio = 0.15000000000009087_f64;
        let tc0 = tiny_clock.advance(500, tiny_period, tiny_ratio, &mut buf);
        assert_eq!(tc0, 1, "tiny positive residual must emit 1 crossing");
        assert!(
            (500.0..501.0).contains(&buf[0]),
            "tiny residual crossing out of [500, 501): {}",
            buf[0]
        );
        assert!(
            tiny_clock.phase() > 0.0,
            "tiny wrapped residual must be retained, got {}",
            tiny_clock.phase()
        );
        let tc1 = tiny_clock.advance(501, tiny_period, tiny_ratio, &mut buf);
        assert_eq!(tc1, 0, "duplicate crossing after tiny residual step");

        // Extreme-step multi-crossing test vs reference unwrapped phase integration.
        let mut multi_clock = ContinuousPitchClock::new();
        multi_clock.resync(0.15);
        let step = 2.75_f64;
        let mut multi_marks = Vec::new();
        let mut ref_phase = 0.15_f64;
        let mut expected_count = 0usize;
        for t in 0..200u64 {
            let next_ref = ref_phase + step;
            let k_start = if ref_phase.fract() == 0.0 {
                ref_phase.floor() as u64
            } else {
                ref_phase.floor() as u64 + 1
            };
            let mut k = k_start;
            while (k as f64) < next_ref {
                expected_count += 1;
                k += 1;
            }
            ref_phase = next_ref;

            let c = multi_clock.advance(t, 1.0, step, &mut buf);
            for &m in &buf[..c] {
                assert!((t as f64..(t + 1) as f64).contains(&m));
                multi_marks.push(m);
            }
        }
        assert_eq!(multi_marks.len(), expected_count);
        for w in multi_marks.windows(2) {
            assert!(w[1] > w[0]);
            assert!(((w[1] - w[0]) - (1.0 / step)).abs() < 1e-9);
        }

        // Continuous pitch sweep: monotonic marks with zero phase resets.
        let mut clock = ContinuousPitchClock::new();
        clock.resync(0.25);
        assert!((clock.phase() - 0.25).abs() < 1e-12);

        let mut sweep_marks = Vec::new();
        let sweep_len = 24_000u64;
        for t in 0..sweep_len {
            let frac = t as f64 / sweep_len as f64;
            let f0 = 120.0 + 100.0 * frac;
            let ratio = 0.5 + 1.5 * frac;
            let period = LOW_RATE / f0;
            let count = clock.advance(t, period, ratio, &mut buf);
            for &m in &buf[..count] {
                assert!((t as f64..(t + 1) as f64).contains(&m));
                sweep_marks.push(m);
            }
        }

        assert!(sweep_marks.len() > 100);
        for w in sweep_marks.windows(2) {
            assert!(w[1] > w[0], "non-monotonic mark: {} -> {}", w[0], w[1]);
            let t_mid = 0.5 * (w[0] + w[1]);
            let frac = t_mid / sweep_len as f64;
            let f0 = 120.0 + 100.0 * frac;
            let ratio = 0.5 + 1.5 * frac;
            let expected_dt = LOW_RATE / (f0 * ratio);
            let actual_dt = w[1] - w[0];
            let rel_err = (actual_dt - expected_dt).abs() / expected_dt;
            assert!(
                rel_err < 0.005,
                "phase discontinuity detected at t={t_mid:.1}: actual_dt={actual_dt:.3}, expected_dt={expected_dt:.3}"
            );
        }
    }

    #[test]
    fn asymmetric_window_properties_and_slew_limit() {
        // Exact formula and exact zero boundaries.
        assert!((asymmetric_window_value(0.0, 100.0, 50.0) - 1.0).abs() < 1e-12);
        assert!((asymmetric_window_value(-50.0, 100.0, 50.0) - 0.5).abs() < 1e-12);
        assert!((asymmetric_window_value(25.0, 100.0, 50.0) - 0.5).abs() < 1e-12);
        assert_eq!(asymmetric_window_value(-100.0, 100.0, 50.0), 0.0);
        assert_eq!(asymmetric_window_value(50.0, 100.0, 50.0), 0.0);
        assert_eq!(asymmetric_window_value(-101.0, 100.0, 50.0), 0.0);
        assert_eq!(asymmetric_window_value(51.0, 100.0, 50.0), 0.0);

        // Symmetric Hann satisfies exact COLA at period T.
        let t0 = 200.0;
        for step in 0..200 {
            let tau = step as f64;
            let sum =
                asymmetric_window_value(tau, t0, t0) + asymmetric_window_value(tau - t0, t0, t0);
            assert!((sum - 1.0).abs() < 1e-12, "COLA broken at tau={tau}: {sum}");
        }

        // Adaptive bounds and slew limit hold even at extreme pitch lowering.
        let (_, _, a_sharp, b_sharp) = choose_window_flanks(
            WindowMode::AdaptiveAsymmetric,
            200.0,
            200.0,
            1.0,
            1.0,
            0.65,
            0.25,
        );
        let (_, _, a_soft, b_soft) = choose_window_flanks(
            WindowMode::AdaptiveAsymmetric,
            200.0,
            200.0,
            0.0,
            1.0,
            0.95,
            0.48,
        );
        assert!(a_sharp < a_soft && b_sharp < b_soft);

        let (_, _, a_low, b_low) = choose_window_flanks(
            WindowMode::AdaptiveAsymmetric,
            200.0,
            200.0,
            1.0,
            0.5,
            0.65,
            0.25,
        );
        assert!((MIN_ASYM_ALPHA..=MAX_ASYM_ALPHA).contains(&a_low));
        assert!((MIN_ASYM_BETA..=MAX_ASYM_BETA).contains(&b_low));
        assert!((a_low - 0.65).abs() <= MAX_ALPHA_SLEW + 1e-12);
        assert!((b_low - 0.25).abs() <= MAX_BETA_SLEW + 1e-12);
    }

    #[test]
    fn unity_reconstruction_exact_fixed_delay() {
        for &(f0, delay, lookahead) in &[(120.0, 420usize, 210usize), (250.0, 220usize, 110usize)] {
            let period = LOW_RATE / f0;
            let num_samples = 12_000;
            let (input, marks) = make_glottal_residual(num_samples, period, 3.0, true);

            let (output, coverage, synth_marks) = run_stream(
                &input,
                &marks,
                StreamParams {
                    period,
                    pitch_ratio: 1.0,
                    fixed_delay_low: delay,
                    lookahead,
                    window_mode: WindowMode::SymmetricHann,
                    synthesis_mode: SynthesisMode::WindowedPsola,
                },
            );

            assert!(!synth_marks.is_empty());
            for sm in &synth_marks {
                assert!((sm.output_time - (sm.target_time + delay as f64)).abs() < 1e-9);
                assert!((sm.source_period - period).abs() < 1e-9);
                assert!((sm.synthesis_period - period).abs() < 1e-9);
                assert!((sm.pitch_ratio - 1.0).abs() < 1e-9);
            }

            let start = delay + (3.0 * period) as usize;
            let end = num_samples - (2.0 * period) as usize;
            let mut sig_power = 0.0;
            let mut err_power = 0.0;

            for n in start..end {
                assert!(coverage[n], "missing coverage at sample {n} for f0={f0}");
                let expected = input[n - delay];
                let diff = output[n] - expected;
                sig_power += expected * expected;
                err_power += diff * diff;
            }

            let snr_db = 10.0 * (sig_power / err_power.max(1e-18)).log10();
            assert!(
                snr_db > 45.0,
                "unity reconstruction SNR too low for f0={f0}: {snr_db:.2} dB"
            );

            let mut best_shift = 0isize;
            let mut best_corr = f64::NEG_INFINITY;
            for shift in -5isize..=5isize {
                let mut corr = 0.0;
                for (n, &y) in output.iter().enumerate().take(end).skip(start) {
                    let in_idx = (n as isize - delay as isize + shift) as usize;
                    corr += y * input[in_idx];
                }
                if corr > best_corr {
                    best_corr = corr;
                    best_shift = shift;
                }
            }
            assert_eq!(
                best_shift, 0,
                "expected exact fixed_delay_low={delay} for f0={f0}, got shift {best_shift}"
            );
        }
    }

    #[test]
    fn pitch_shift_accuracy_and_energy_stability() {
        let configs = [
            (WindowMode::SymmetricHann, SynthesisMode::WindowedPsola),
            (WindowMode::AdaptiveAsymmetric, SynthesisMode::WindowedPsola),
            (
                WindowMode::AdaptiveAsymmetric,
                SynthesisMode::LocalizedPulseRelocation,
            ),
            (
                WindowMode::AdaptiveAsymmetric,
                SynthesisMode::AdaptiveHybrid,
            ),
        ];
        let semitones = [-12.0_f64, -6.0, -3.0, 3.0, 6.0, 12.0];

        for &f0 in &[120.0, 220.0] {
            let period = LOW_RATE / f0;
            let num_samples = 16_000;
            let (input, marks) = make_glottal_residual(num_samples, period, 2.5, false);
            let in_rms = rms(&input[2000..num_samples - 2000]);

            let lookahead = (period.ceil() as usize) + 8;
            let delay = 2 * lookahead;

            for &(window_mode, synthesis_mode) in &configs {
                for &st in &semitones {
                    let ratio = 2.0_f64.powf(st / 12.0);
                    let (output, coverage, _) = run_stream(
                        &input,
                        &marks,
                        StreamParams {
                            period,
                            pitch_ratio: ratio,
                            fixed_delay_low: delay,
                            lookahead,
                            window_mode,
                            synthesis_mode,
                        },
                    );

                    let steady = &output[4000..num_samples - 1000];
                    for &s in steady {
                        assert!(
                            s.is_finite() && s.abs() < 5.0,
                            "unbounded sample {s} for f0={f0}, st={st}, {window_mode:?}/{synthesis_mode:?}"
                        );
                    }

                    let expected_period = period / ratio;
                    let min_lag = (expected_period * 0.65).floor().max(16.0) as usize;
                    let max_lag = (expected_period * 1.45).ceil() as usize;
                    let est_period = estimate_period_autocorr(steady, min_lag, max_lag);
                    let est_f0 = LOW_RATE / est_period;
                    let expected_f0 = f0 * ratio;
                    let freq_err = (est_f0 - expected_f0).abs() / expected_f0;
                    assert!(
                        freq_err < 0.015,
                        "pitch error too high for f0={f0}, st={st}, {window_mode:?}/{synthesis_mode:?}: expected {expected_f0:.2} Hz, got {est_f0:.2} Hz"
                    );

                    let out_rms = rms(steady);
                    let db_diff = 20.0 * (out_rms / in_rms).log10();
                    assert!(
                        db_diff.abs() < 3.5,
                        "RMS drift too large for f0={f0}, st={st}, {window_mode:?}/{synthesis_mode:?}: {db_diff:.2} dB"
                    );

                    // Strict 100% uninterrupted steady-state coverage (0 uncovered samples)
                    // for Method A, including at -12 semitones.
                    if synthesis_mode == SynthesisMode::WindowedPsola {
                        let uncovered = coverage[4000..num_samples - 1000]
                            .iter()
                            .filter(|&&c| !c)
                            .count();
                        assert_eq!(
                            uncovered, 0,
                            "Method A had {uncovered} uncovered steady-state samples for f0={f0}, st={st}, {window_mode:?}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn method_a_uninterrupted_coverage_varying_periods_and_diffuse() {
        // 1) Diffuse non-impulsive residual at -12 semitones under tight 120 Hz delay budgets.
        let period_120 = LOW_RATE / 120.0;
        let num_samples = 14_000;
        let (diffuse_in, diffuse_marks) =
            make_diffuse_harmonic_residual(num_samples, period_120, 0.1);
        let diffuse_in_rms = rms(&diffuse_in[2000..num_samples - 2000]);

        for &(delay, lookahead) in &[(180usize, 50usize), (200, 60), (240, 80)] {
            let (output, coverage, _) = run_stream(
                &diffuse_in,
                &diffuse_marks,
                StreamParams {
                    period: period_120,
                    pitch_ratio: 0.5, // -12 semitones
                    fixed_delay_low: delay,
                    lookahead,
                    window_mode: WindowMode::AdaptiveAsymmetric,
                    synthesis_mode: SynthesisMode::WindowedPsola,
                },
            );
            let steady_cov = &coverage[3000..num_samples - 1000];
            let uncovered = steady_cov.iter().filter(|&&c| !c).count();
            assert_eq!(
                uncovered, 0,
                "diffuse -12st had {uncovered} uncovered samples at delay={delay}"
            );
            let steady_out = &output[3000..num_samples - 1000];
            let db_diff = 20.0 * (rms(steady_out) / diffuse_in_rms).log10();
            assert!(
                db_diff.abs() < 3.5,
                "diffuse -12st RMS drift {db_diff:.2} dB at delay={delay}"
            );
        }

        // 2) Varying periods AND varying pitch ratios (120 <-> 180 Hz, ratio 0.5 <-> 1.5).
        let total = 16_000usize;
        let mut signal = vec![0.0; total];
        let mut marks = Vec::new();
        let mut phase = 0.0_f64;
        let mut last_gci = None;
        for (n, sample) in signal.iter_mut().enumerate() {
            let frac = n as f64 / total as f64;
            let f0 = 150.0 + 30.0 * (2.0 * PI * 1.5 * frac).sin();
            let period = LOW_RATE / f0;
            let next_phase = phase + 1.0 / period;
            *sample = (2.0 * PI * phase).cos() + 0.5 * (4.0 * PI * phase + 0.4).cos();
            if phase.floor() < next_phase.floor() {
                let frac_cross = (next_phase.floor() - phase) * period;
                let gci = n as f64 + frac_cross.clamp(0.0, 0.999);
                let prev_p = last_gci.map_or(period, |prev: f64| (gci - prev).clamp(100.0, 250.0));
                marks.push(SourcePulseMark {
                    time: gci,
                    period_prev: prev_p,
                    period_next: period,
                    confidence: 0.9,
                    localization: 0.2,
                });
                last_gci = Some(gci);
            }
            phase = next_phase;
        }

        let delay = 240usize;
        let lookahead = 80usize;
        let mut engine = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();
        let mut clock = ContinuousPitchClock::new();
        let mut next_mark = 0usize;
        let mut buf = [0.0_f64; 8];
        let mut cov_vec = Vec::with_capacity(total);

        for (n, &sample) in signal.iter().enumerate() {
            let t = n as u64;
            engine.push_periodic_sample(t, sample);
            while next_mark < marks.len() && marks[next_mark].time <= t as f64 {
                engine.push_source_mark(marks[next_mark]);
                next_mark += 1;
            }
            if n >= lookahead {
                let sched = (n - lookahead) as u64;
                let frac = sched as f64 / total as f64;
                let f0 = 150.0 + 30.0 * (2.0 * PI * 1.5 * frac).sin();
                let period = LOW_RATE / f0;
                let ratio = 1.0 - 0.5 * (2.0 * PI * frac).sin(); // sweeps 0.5..1.5
                let c = clock.advance(sched, period, ratio, &mut buf);
                for &st in &buf[..c] {
                    let _ = engine.schedule_at(st, ratio, t);
                }
            }
            let (y, cov) = engine.pop_output(t);
            assert!(y.is_finite());
            cov_vec.push(cov);
        }

        let uncovered = cov_vec[3000..total - 1000].iter().filter(|&&c| !c).count();
        assert_eq!(
            uncovered, 0,
            "varying period/ratio Method A had {uncovered} uncovered steady-state samples"
        );

        // 3) Abrupt ratio-step regression: 1.0 -> 0.5 at 120 Hz, 240-sample delay,
        //    80-sample lookahead, diffuse localization = 0.1 (both on-boundary 2240 -> 2640
        //    and post-mark mid-cycle 2240 -> 2639).
        let step_len = 8_000usize;
        let (step_sig, step_marks) = make_diffuse_harmonic_residual(step_len, period_120, 0.1);
        for &(step_at, expected_next_center) in &[(2_000u64, 2_640.0_f64), (2_001, 2_639.0)] {
            let mut step_eng = ResidualPsolaEngine::new(
                LOW_RATE,
                240,
                WindowMode::AdaptiveAsymmetric,
                SynthesisMode::WindowedPsola,
            )
            .unwrap();
            let mut step_clk = ContinuousPitchClock::new();
            let mut next_sm = 0usize;
            let mut step_out = Vec::with_capacity(step_len);
            let mut step_cov = Vec::with_capacity(step_len);
            let mut scheduled_centers = Vec::new();
            let mut last_alpha = step_eng.prev_alpha;

            for (n, &s) in step_sig.iter().enumerate() {
                let t = n as u64;
                step_eng.push_periodic_sample(t, s);
                while next_sm < step_marks.len() && step_marks[next_sm].time <= t as f64 {
                    step_eng.push_source_mark(step_marks[next_sm]);
                    next_sm += 1;
                }
                if n >= 80 {
                    let sched = (n - 80) as u64;
                    let ratio = if sched < step_at { 1.0 } else { 0.5 };
                    let c = step_clk.advance(sched, period_120, ratio, &mut buf);
                    for &st in &buf[..c] {
                        if let Some(sm) = step_eng.schedule_at(st, ratio, t) {
                            scheduled_centers.push(sm.output_time);
                            assert!(
                                (MIN_ASYM_ALPHA..=MAX_ASYM_ALPHA).contains(&step_eng.prev_alpha),
                                "stored alpha {} left adaptive bounds",
                                step_eng.prev_alpha
                            );
                            assert!(
                                (step_eng.prev_alpha - last_alpha).abs() <= MAX_ALPHA_SLEW + 1e-12,
                                "alpha slew exceeded: {} -> {}",
                                last_alpha,
                                step_eng.prev_alpha
                            );
                            last_alpha = step_eng.prev_alpha;
                        }
                    }
                }
                let (y, cov) = step_eng.pop_output(t);
                assert!(y.is_finite() && y.abs() < 5.0);
                step_out.push(y);
                step_cov.push(cov);
            }

            let centers = &scheduled_centers;
            let target = expected_next_center;
            assert!(centers.iter().any(|&c| (c - 2_240.0).abs() < 1e-6));
            assert!(centers.iter().any(|&c| (c - target).abs() < 1e-6));
            let step_uncovered = step_cov[1_000..7_000].iter().filter(|&&c| !c).count();
            assert_eq!(
                step_uncovered, 0,
                "abrupt 1.0->0.5 ratio step (at {step_at}) left {step_uncovered} uncovered samples"
            );
            assert!(rms(&step_out[2_240..2_640]) > 0.25 * diffuse_in_rms);
        }
    }

    #[test]
    fn on_time_center_late_left_and_tight_120hz_budgets() {
        let period = LOW_RATE / 120.0; // 200 samples
        let delay = 200usize;
        let mut engine = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();

        let (input, marks) = make_glottal_residual(2_000, period, 3.0, false);
        for (n, &s) in input.iter().enumerate().take(1_000) {
            engine.push_periodic_sample(n as u64, s);
        }
        for &m in &marks {
            if m.time <= 900.0 {
                engine.push_source_mark(m);
            }
        }

        // Advance emitted cursor to 650. Target synth_time = 500 -> output_time = 700 (on-time center!).
        // Available left budget is only 700 - 650 = 50 < MIN_ASYM_ALPHA * 200 (120).
        for t in 0..650u64 {
            let _ = engine.pop_output(t);
        }
        let alpha_before = engine.prev_alpha;
        let late_left = engine.schedule_at(500.0, 1.0, 999);
        assert!(
            late_left.is_none(),
            "on-time center with late left flank must be rejected, not silently clipped"
        );
        assert_eq!(engine.prev_alpha.to_bits(), alpha_before.to_bits());
        // Verify nothing was written to OLA around 650..750.
        for t in 650..750u64 {
            let (y, cov) = engine.pop_output(t);
            assert_eq!(y, 0.0);
            assert!(!cov);
        }

        // Now schedule with sufficient left budget: cursor is 750, synth_time = 700 -> output_time = 900
        // (avail left = 150 >= 120). Verify pre-center OLA contributions and post-schedule outputs.
        let sm = engine
            .schedule_at(700.0, 1.0, 999)
            .expect("expected mark to schedule with sufficient left budget");
        assert!((sm.output_time - 900.0).abs() < 1e-9);

        let mut pre_center_covered = 0usize;
        let mut peak_abs = 0.0_f64;
        for t in 750..=950u64 {
            let (y, cov) = engine.pop_output(t);
            if t < 900 && cov {
                pre_center_covered += 1;
            }
            peak_abs = peak_abs.max(y.abs());
        }
        assert!(
            pre_center_covered >= 120,
            "expected >= 120 pre-center OLA samples, got {pre_center_covered}"
        );
        assert!(peak_abs > 0.5, "expected pulse peak in output");

        // Representative 120 Hz signal within 160-240 sample delay budgets (6.7-10 ms @ 24 kHz).
        let (sig120, marks120) = make_glottal_residual(8_000, period, 2.5, false);
        for &(budget, lookahead) in &[(160usize, 36usize), (200, 56), (240, 76)] {
            let (out, cov, smarks) = run_stream(
                &sig120,
                &marks120,
                StreamParams {
                    period,
                    pitch_ratio: 1.25,
                    fixed_delay_low: budget,
                    lookahead,
                    window_mode: WindowMode::AdaptiveAsymmetric,
                    synthesis_mode: SynthesisMode::WindowedPsola,
                },
            );
            assert!(
                smarks.len() > 30,
                "too few scheduled marks at 120 Hz delay={budget}"
            );
            let uncovered = cov[2000..7000].iter().filter(|&&c| !c).count();
            assert_eq!(
                uncovered, 0,
                "120 Hz delay={budget} had {uncovered} uncovered steady samples"
            );
            assert!(rms(&out[2000..7000]) > 0.05);
        }
    }

    #[test]
    fn residency_missing_slots_fractional_stencil_and_multi_poison() {
        // 1) Missing sample slot inside stencil rejects affected mark.
        let mut engine = ResidualPsolaEngine::new(
            LOW_RATE,
            240,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::LocalizedPulseRelocation,
        )
        .unwrap();
        for t in 0..900u64 {
            if t == 500 {
                continue; // Deliberately missing sample slot!
            }
            engine.push_periodic_sample(t, 0.25);
        }
        engine.push_source_mark(SourcePulseMark {
            time: 480.0,
            period_prev: 160.0,
            period_next: 160.0,
            confidence: 0.95,
            localization: 0.9,
        });
        assert!(
            engine.schedule_at(480.0, 1.0, 899).is_none(),
            "mark whose stencil crosses missing slot 500 must be rejected"
        );
        // A mark whose stencil stays strictly after slot 500 succeeds.
        engine.push_source_mark(SourcePulseMark {
            time: 720.0,
            period_prev: 160.0,
            period_next: 160.0,
            confidence: 0.95,
            localization: 0.9,
        });
        assert!(engine.schedule_at(720.0, 1.0, 899).is_some());

        // 2) Overwritten ring slot rejects stale mark.
        engine.reset();
        for t in 0..300u64 {
            engine.push_periodic_sample(t, 0.1);
        }
        engine.push_source_mark(SourcePulseMark {
            time: 200.0,
            period_prev: 100.0,
            period_next: 100.0,
            confidence: 0.95,
            localization: 0.9,
        });
        for t in 300..(RING_SIZE as u64 + 250) {
            engine.push_periodic_sample(t, 0.1);
        }
        // Advance output cursor near current time so output horizon is valid.
        for t in 0..(RING_SIZE as u64 + 100) {
            let _ = engine.pop_output(t);
        }
        let stale_res = engine.schedule_at((RING_SIZE + 120) as f64, 1.0, RING_SIZE as u64 + 249);
        assert!(
            stale_res.is_none(),
            "stale mark with overwritten ring samples must be rejected"
        );

        // 3) Fractional boundary stencil: mark at 200.3 with SymmetricHann right_len = 100.0.
        // Last active integer tau = 99 -> src_pos = 299.3 -> cubic stencil taps {298, 299, 300, 301}!
        let mut frac_eng = ResidualPsolaEngine::new(
            LOW_RATE,
            240,
            WindowMode::SymmetricHann,
            SynthesisMode::LocalizedPulseRelocation,
        )
        .unwrap();
        for t in 0..=300u64 {
            frac_eng.push_periodic_sample(t, 0.5);
        }
        // Poison future tap 301!
        frac_eng.push_periodic_sample(301, 1e6);
        frac_eng.push_source_mark(SourcePulseMark {
            time: 200.3,
            period_prev: 100.0,
            period_next: 100.0,
            confidence: 1.0,
            localization: 1.0,
        });
        // At latest_input_time = 300, tap 301 is strictly future -> MUST reject!
        assert!(
            frac_eng.schedule_at(200.0, 1.0, 300).is_none(),
            "fractional boundary stencil requiring tap 301 must be rejected at limit=300"
        );
        // Once tap 301 arrives cleanly and limit advances to 301 -> succeeds!
        frac_eng.push_periodic_sample(301, 0.5);
        assert!(frac_eng.schedule_at(200.0, 1.0, 301).is_some());

        // 4) Multi-iteration future-poison injection: zero leakage at every affected output index.
        let period = LOW_RATE / 150.0; // 160 samples
        let total = 3_000usize;
        let split = 1_800usize;
        let (input_clean, marks) = make_glottal_residual(total, period, 2.5, false);

        for &delay in &[160usize, 200, 240] {
            let lookahead = delay / 3;
            for &synthesis_mode in &[
                SynthesisMode::WindowedPsola,
                SynthesisMode::LocalizedPulseRelocation,
                SynthesisMode::AdaptiveHybrid,
            ] {
                let mut eng_a = ResidualPsolaEngine::new(
                    LOW_RATE,
                    delay,
                    WindowMode::AdaptiveAsymmetric,
                    synthesis_mode,
                )
                .unwrap();
                let mut eng_b = ResidualPsolaEngine::new(
                    LOW_RATE,
                    delay,
                    WindowMode::AdaptiveAsymmetric,
                    synthesis_mode,
                )
                .unwrap();
                let mut clk_a = ContinuousPitchClock::new();
                let mut clk_b = ContinuousPitchClock::new();
                let mut idx_a = 0usize;
                let mut idx_b = 0usize;
                let mut buf = [0.0_f64; 8];
                let ratio = 1.25;

                // Across 20 consecutive ticks around `split`, poison `t + 1` in `eng_b`
                // while passing `latest_input_time = t`.
                let end_tick = split + 20;
                for (n, &sample) in input_clean.iter().enumerate().take(end_tick + 1) {
                    let t = n as u64;
                    eng_a.push_periodic_sample(t, sample);
                    eng_b.push_periodic_sample(t, sample);
                    if n >= split {
                        eng_b.push_periodic_sample(t + 1, 1e6);
                    }

                    while idx_a < marks.len() && marks[idx_a].time <= t as f64 {
                        eng_a.push_source_mark(marks[idx_a]);
                        idx_a += 1;
                    }
                    while idx_b < marks.len() && marks[idx_b].time <= t as f64 {
                        eng_b.push_source_mark(marks[idx_b]);
                        idx_b += 1;
                    }
                    if n >= split {
                        eng_b.push_source_mark(SourcePulseMark {
                            time: (t + 1) as f64,
                            period_prev: period,
                            period_next: period,
                            confidence: 1.0,
                            localization: 1.0,
                        });
                    }

                    if n >= lookahead {
                        let sched = (n - lookahead) as u64;
                        let ca = clk_a.advance(sched, period, ratio, &mut buf);
                        for &st in &buf[..ca] {
                            let _ = eng_a.schedule_at(st, ratio, t);
                        }
                        let cb = clk_b.advance(sched, period, ratio, &mut buf);
                        for &st in &buf[..cb] {
                            let _ = eng_b.schedule_at(st, ratio, t);
                        }
                    }

                    let (ya, ca) = eng_a.pop_output(t);
                    let (yb, cb) = eng_b.pop_output(t);
                    assert_eq!(ca, cb);
                    assert_eq!(
                        ya.to_bits(),
                        yb.to_bits(),
                        "future poison leaked at tick n={n}, delay={delay}, {synthesis_mode:?}"
                    );
                }

                // Drain ALL already-scheduled future OLA slots to verify zero leakage in queued outputs too.
                for drain_t in (end_tick as u64 + 1)..=(end_tick as u64 + delay as u64 + 400) {
                    let (ya, ca) = eng_a.pop_output(drain_t);
                    let (yb, cb) = eng_b.pop_output(drain_t);
                    assert_eq!(ca, cb);
                    assert_eq!(
                        ya.to_bits(),
                        yb.to_bits(),
                        "future poison leaked into queued output t={drain_t}, delay={delay}, {synthesis_mode:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn hybrid_confidence_localization_single_path_and_live_set_modes() {
        let period = LOW_RATE / 150.0; // 160 samples
        let num_samples = 8_000;

        // 1) Diffuse (`localization = 0.1`) routes to Method A with 100% continuous coverage;
        //    sharp (`localization = 0.9`) with high confidence routes to Method B.
        let (diff_sig, diff_marks) = make_diffuse_harmonic_residual(num_samples, period, 0.1);
        let (_, cov_diffuse, _) = run_stream(
            &diff_sig,
            &diff_marks,
            StreamParams {
                period,
                pitch_ratio: 0.6,
                fixed_delay_low: 240,
                lookahead: 90,
                window_mode: WindowMode::AdaptiveAsymmetric,
                synthesis_mode: SynthesisMode::AdaptiveHybrid,
            },
        );
        let uncovered_diffuse = cov_diffuse[2500..7000].iter().filter(|&&c| !c).count();
        assert_eq!(
            uncovered_diffuse, 0,
            "diffuse AdaptiveHybrid should route to Method A with 0 uncovered samples"
        );

        let (sharp_sig, mut sharp_marks) = make_glottal_residual(num_samples, period, 2.0, false);
        for m in &mut sharp_marks {
            m.localization = 0.95;
            m.confidence = 0.98;
        }
        let mut sharp_eng = ResidualPsolaEngine::new(
            LOW_RATE,
            240,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::AdaptiveHybrid,
        )
        .unwrap();
        let mut clock = ContinuousPitchClock::new();
        let mut next_m = 0usize;
        let mut buf = [0.0_f64; 8];
        for (n, &s) in sharp_sig.iter().enumerate().take(4_000) {
            let t = n as u64;
            sharp_eng.push_periodic_sample(t, s);
            while next_m < sharp_marks.len() && sharp_marks[next_m].time <= t as f64 {
                sharp_eng.push_source_mark(sharp_marks[next_m]);
                next_m += 1;
            }
            if n >= 90 {
                let c = clock.advance((n - 90) as u64, period, 1.0, &mut buf);
                for &st in &buf[..c] {
                    let _ = sharp_eng.schedule_at(st, 1.0, t);
                }
            }
            let _ = sharp_eng.pop_output(t);
        }
        assert!(
            sharp_eng.prev_hybrid_blend > 0.85,
            "sharp high-confidence marks should converge toward Method B, got {}",
            sharp_eng.prev_hybrid_blend
        );

        // Now drop confidence to 0.1 while keeping localization = 0.95 -> must shift toward Method A.
        for (n, &s) in sharp_sig.iter().enumerate().take(num_samples).skip(4_000) {
            let t = n as u64;
            sharp_eng.push_periodic_sample(t, s);
            while next_m < sharp_marks.len() && sharp_marks[next_m].time <= t as f64 {
                let mut low_conf = sharp_marks[next_m];
                low_conf.confidence = 0.1;
                sharp_eng.push_source_mark(low_conf);
                next_m += 1;
            }
            let c = clock.advance((n - 90) as u64, period, 1.0, &mut buf);
            for &st in &buf[..c] {
                let _ = sharp_eng.schedule_at(st, 1.0, t);
            }
            let _ = sharp_eng.pop_output(t);
        }
        assert!(
            sharp_eng.prev_hybrid_blend < 0.15,
            "low-confidence marks should shift Hybrid toward Method A, got {}",
            sharp_eng.prev_hybrid_blend
        );

        // 2) Single-viable-path test: near the upper output ring horizon, Method B's short
        //    right flank fits inside the horizon while Method A's extended right flank at r=0.5
        //    exceeds the horizon. Method A alone rejects, while AdaptiveHybrid succeeds via Path B.
        let mut single_eng = ResidualPsolaEngine::new(
            LOW_RATE,
            200,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::AdaptiveHybrid,
        )
        .unwrap();
        let mut method_a_only = ResidualPsolaEngine::new(
            LOW_RATE,
            200,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();
        for t in 0..=400u64 {
            single_eng.push_periodic_sample(t, 0.4);
            method_a_only.push_periodic_sample(t, 0.4);
        }
        let test_mark = SourcePulseMark {
            time: 200.0,
            period_prev: 160.0,
            period_next: 160.0,
            confidence: 0.95,
            localization: 1.0,
        };
        single_eng.push_source_mark(test_mark);
        method_a_only.push_source_mark(test_mark);
        let synth_near_horizon = (RING_SIZE - 4 - 200 - 80) as f64;
        let a_res = method_a_only.schedule_at(synth_near_horizon, 0.5, 400);
        assert!(
            a_res.is_none(),
            "Method A should be unviable when extended right flank exceeds output horizon"
        );
        let single_res = single_eng.schedule_at(synth_near_horizon, 0.5, 400);
        assert!(
            single_res.is_some(),
            "AdaptiveHybrid must schedule via the single viable path when only Method B fits"
        );

        // 3) Live `set_modes` transition through queued OLA samples must not jump or corrupt them.
        let (sig, marks) = make_glottal_residual(4_000, period, 3.0, false);
        let delay = 240usize;
        let lookahead = 80usize;

        let mut eng_steady = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();
        let mut eng_switched = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();
        let mut clk1 = ContinuousPitchClock::new();
        let mut clk2 = ContinuousPitchClock::new();
        let mut m1 = 0usize;
        let mut m2 = 0usize;
        let switch_tick = 2_005usize;
        let ratio = 0.75; // Triggers non-unity rms_comp_gain != 1.0 in Method A!

        for (n, &s) in sig.iter().enumerate().take(switch_tick) {
            let t = n as u64;
            eng_steady.push_periodic_sample(t, s);
            eng_switched.push_periodic_sample(t, s);
            while m1 < marks.len() && marks[m1].time <= t as f64 {
                eng_steady.push_source_mark(marks[m1]);
                m1 += 1;
            }
            while m2 < marks.len() && marks[m2].time <= t as f64 {
                eng_switched.push_source_mark(marks[m2]);
                m2 += 1;
            }
            if n >= lookahead {
                let sched = (n - lookahead) as u64;
                let c1 = clk1.advance(sched, period, ratio, &mut buf);
                for &st in &buf[..c1] {
                    let _ = eng_steady.schedule_at(st, ratio, t);
                }
                let c2 = clk2.advance(sched, period, ratio, &mut buf);
                for &st in &buf[..c2] {
                    let _ = eng_switched.schedule_at(st, ratio, t);
                }
            }
            let _ = eng_steady.pop_output(t);
            let _ = eng_switched.pop_output(t);
        }

        // 3a) Switch `eng_switched` live to LocalizedPulseRelocation WITHOUT scheduling new grains
        //     yet: all already-queued Method A OLA samples in `switch_tick..switch_tick + 100`
        //     must match `eng_steady` identically (zero gain jump from live `set_modes`!).
        eng_switched.set_modes(
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::LocalizedPulseRelocation,
        );
        for (offset, &s) in sig[switch_tick..switch_tick + 100].iter().enumerate() {
            let t = (switch_tick + offset) as u64;
            eng_steady.push_periodic_sample(t, s);
            eng_switched.push_periodic_sample(t, s);
            let (y_ref, c_ref) = eng_steady.pop_output(t);
            let (y_sw, c_sw) = eng_switched.pop_output(t);
            assert_eq!(c_ref, c_sw);
            assert!(
                (y_ref - y_sw).abs() < 1e-12,
                "live set_modes corrupted queued OLA sample at t={t}: {y_ref} vs {y_sw}"
            );
        }

        // 3b) Concurrent live streaming across `set_modes` (A -> B and B -> A) while both old
        //     queued and newly scheduled grains overlap: verify complementary ramp execution,
        //     uninterrupted transition coverage, and smooth gain/sample continuity.
        let (trans_sig, trans_marks) = make_diffuse_harmonic_residual(5_000, period, 0.25);
        let trans_in_rms = rms(&trans_sig[1_000..4_000]);
        let mut eng_live = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::AdaptiveAsymmetric,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();
        let mut clk_live = ContinuousPitchClock::new();
        let mut ml = 0usize;
        let mut saw_intermediate_ab_ramp = false;
        let mut saw_intermediate_ba_ramp = false;
        let mut live_out = Vec::with_capacity(trans_sig.len());
        let mut live_cov = Vec::with_capacity(trans_sig.len());

        for (n, &s) in trans_sig.iter().enumerate() {
            if n == 2_000 {
                eng_live.set_modes(
                    WindowMode::AdaptiveAsymmetric,
                    SynthesisMode::LocalizedPulseRelocation,
                );
            } else if n == 3_200 {
                eng_live.set_modes(WindowMode::AdaptiveAsymmetric, SynthesisMode::WindowedPsola);
            }
            let t = n as u64;
            eng_live.push_periodic_sample(t, s);
            while ml < trans_marks.len() && trans_marks[ml].time <= t as f64 {
                eng_live.push_source_mark(trans_marks[ml]);
                ml += 1;
            }
            if n >= lookahead {
                let sched = (n - lookahead) as u64;
                let c = clk_live.advance(sched, period, ratio, &mut buf);
                for &st in &buf[..c] {
                    if eng_live.schedule_at(st, ratio, t).is_some() {
                        let b = eng_live.last_pulse_blend;
                        if (2_000..3_000).contains(&n) && (0.05..=0.95).contains(&b) {
                            saw_intermediate_ab_ramp = true;
                        }
                        if (3_200..4_200).contains(&n) && (0.05..=0.95).contains(&b) {
                            saw_intermediate_ba_ramp = true;
                        }
                    }
                }
            }
            let (y, cov) = eng_live.pop_output(t);
            assert!(
                y.is_finite() && y.abs() < 5.0,
                "unstable output across concurrent live set_modes at n={n}: {y}"
            );
            live_out.push(y);
            live_cov.push(cov);
        }

        assert!(
            saw_intermediate_ab_ramp,
            "expected complementary ramp blend during A->B set_modes"
        );
        assert!(
            saw_intermediate_ba_ramp,
            "expected complementary ramp blend during B->A set_modes"
        );
        // Verify uninterrupted coverage across both overlapping transition windows.
        let ab_uncovered = live_cov[1_800..2_700].iter().filter(|&&c| !c).count();
        assert_eq!(
            ab_uncovered, 0,
            "A->B live transition had {ab_uncovered} uncovered samples"
        );
        let ba_uncovered = live_cov[3_500..4_600].iter().filter(|&&c| !c).count();
        assert_eq!(
            ba_uncovered, 0,
            "B->A live transition had {ba_uncovered} uncovered samples"
        );
        let ab_db = 20.0 * (rms(&live_out[1_800..2_700]) / trans_in_rms).log10();
        let ba_db = 20.0 * (rms(&live_out[3_500..4_600]) / trans_in_rms).log10();
        assert!(
            ab_db.abs() < 3.5 && ba_db.abs() < 3.5,
            "excessive gain jump across live set_modes: A->B {ab_db:.2} dB, B->A {ba_db:.2} dB"
        );
    }

    #[test]
    fn backward_pop_output_preserves_live_wrapped_slot() {
        let period = LOW_RATE / 160.0; // 150 samples
        let delay = 200usize;
        let wrap_point = RING_SIZE as u64 + 800; // 8992

        let mut eng_clean = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::SymmetricHann,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();
        let mut eng_backward = ResidualPsolaEngine::new(
            LOW_RATE,
            delay,
            WindowMode::SymmetricHann,
            SynthesisMode::WindowedPsola,
        )
        .unwrap();

        // Fill input up to `wrap_point + 300` with a clear impulse at `wrap_point + 100`.
        for t in 0..=(wrap_point + 300) {
            let s = if t == wrap_point + 100 { 1.0 } else { 0.0 };
            eng_clean.push_periodic_sample(t, s);
            eng_backward.push_periodic_sample(t, s);
        }
        let mark = SourcePulseMark {
            time: (wrap_point + 100) as f64,
            period_prev: period,
            period_next: period,
            confidence: 1.0,
            localization: 1.0,
        };
        eng_clean.push_source_mark(mark);
        eng_backward.push_source_mark(mark);

        // Advance output cursor past `RING_SIZE` up to `wrap_point`.
        for t in 0..wrap_point {
            let _ = eng_clean.pop_output(t);
            let _ = eng_backward.pop_output(t);
        }

        // Schedule live grain centered at `output_time = wrap_point + 100 + delay = wrap_point + 300`.
        let live_center = wrap_point + 100 + delay as u64;
        let sched_t = (wrap_point + 100) as f64;
        let clean_ok = eng_clean.schedule_at(sched_t, 1.0, wrap_point + 300);
        let back_ok = eng_backward.schedule_at(sched_t, 1.0, wrap_point + 300);
        assert!(clean_ok.is_some());
        assert!(back_ok.is_some());

        // Attempt stale backward pops: one aliases the EXACT ring slot of `live_center`!
        let aliased_stale = live_center - RING_SIZE as u64;
        assert_eq!(eng_backward.pop_output(aliased_stale), (0.0, false));
        assert_eq!(eng_backward.pop_output(wrap_point - 1), (0.0, false));
        assert_eq!(eng_backward.pop_output(u64::MAX), (0.0, false));

        // Now pop forward across the live grain: every sample including `live_center` must be intact!
        let mut saw_peak = false;
        for t in wrap_point..=(live_center + 160) {
            let (yc, cc) = eng_clean.pop_output(t);
            let (yb, cb) = eng_backward.pop_output(t);
            assert_eq!(cc, cb, "coverage mismatch at t={t}");
            assert_eq!(
                yc.to_bits(),
                yb.to_bits(),
                "backward pop_output corrupted live wrapped slot at t={t}"
            );
            if t == live_center && yb > 0.9 {
                saw_peak = true;
            }
        }
        assert!(saw_peak, "expected intact peak at live_center");
    }

    #[test]
    fn fractional_shift_diffuse_reference_and_ring_wrap_content() {
        let period = LOW_RATE / 150.0; // 160 samples

        // Part A: Analytical fractional-shift (+0.37 sample) reference test on a continuous-time
        // diffuse high-frequency-rich harmonic signal across RING_SIZE and 2 * RING_SIZE wraps.
        {
            let ref_len = 20_000usize;
            let delay = 360usize;
            let lookahead = 180usize;
            let frac_offset = 0.37_f64;
            let max_harmonic = 24usize; // up to 3600 Hz @ 24 kHz
            let base_offset = 0.5 * period + frac_offset;

            let mut ref_in = Vec::with_capacity(ref_len);
            for n in 0..ref_len {
                let val = eval_diffuse_harmonic(n as f64, period, max_harmonic, base_offset);
                ref_in.push(val);
            }
            let mut ref_marks = Vec::new();
            let mut gci = base_offset;
            while gci < ref_len as f64 {
                ref_marks.push(SourcePulseMark {
                    time: gci,
                    period_prev: period,
                    period_next: period,
                    confidence: 0.95,
                    localization: 0.15,
                });
                gci += period;
            }

            let mut ref_eng = ResidualPsolaEngine::new(
                LOW_RATE,
                delay,
                WindowMode::SymmetricHann,
                SynthesisMode::WindowedPsola,
            )
            .unwrap();
            let mut ref_clock = ContinuousPitchClock::new();
            // Emit integer synthesis marks at 80, 240, 400, ... while source marks sit at +0.37.
            ref_clock.resync(0.5);
            let mut ref_out = Vec::with_capacity(ref_len);
            let mut ref_cov = Vec::with_capacity(ref_len);
            let mut next_m = 0usize;
            let mut cbuf = [0.0_f64; 8];

            for (n, &s) in ref_in.iter().enumerate() {
                let t = n as u64;
                ref_eng.push_periodic_sample(t, s);
                while next_m < ref_marks.len() && ref_marks[next_m].time <= t as f64 {
                    ref_eng.push_source_mark(ref_marks[next_m]);
                    next_m += 1;
                }
                if n >= lookahead {
                    let sched = (n - lookahead) as u64;
                    let c = ref_clock.advance(sched, period, 1.0, &mut cbuf);
                    for &st in &cbuf[..c] {
                        let _ = ref_eng.schedule_at(st, 1.0, t);
                    }
                }
                let (y, cov) = ref_eng.pop_output(t);
                ref_out.push(y);
                ref_cov.push(cov);
            }

            // Check pre-wrap, directly across RING_SIZE (8192), and across 2 * RING_SIZE (16384).
            for &(win_start, win_end, label) in &[
                (2_000usize, 7_000usize, "pre-wrap"),
                (7_500, 9_500, "ring-wrap-1"),
                (15_500, 18_500, "ring-wrap-2"),
            ] {
                let mut sig_pow = 0.0;
                let mut err_pow = 0.0;
                for n in win_start..win_end {
                    assert!(ref_cov[n], "missing coverage at {n} ({label})");
                    let expected = eval_diffuse_harmonic(
                        n as f64 - delay as f64 + frac_offset,
                        period,
                        max_harmonic,
                        base_offset,
                    );
                    let diff = ref_out[n] - expected;
                    sig_pow += expected * expected;
                    err_pow += diff * diff;
                }
                let snr_db = 10.0 * (sig_pow / err_pow.max(1e-18)).log10();
                assert!(
                    snr_db > 30.0,
                    "fractional diffuse reference SNR too low in {label}: {snr_db:.2} dB"
                );
            }
        }

        // Part B: Non-integer fractional pitch shift (+3.5 semitones) on a diffuse high-frequency
        // residual across > 4 full wraps of RING_SIZE, verifying F0, high-frequency retention,
        // waveform content correlation across wraps, and exact silence tail.
        let active_len = 34_000usize; // > 4 full wraps of RING_SIZE = 8192
        let silence_len = 2_000usize;
        let total = active_len + silence_len;

        let (mut input, marks) = make_diffuse_harmonic_residual(active_len, period, 0.15);
        input.resize(total, 0.0);
        let in_rms = rms(&input[2_000..active_len - 2_000]);
        let in_hf_rms = {
            let mut sum_sq = 0.0;
            let slice = &input[2_000..active_len - 2_000];
            for w in slice.windows(2) {
                let d = w[1] - w[0];
                sum_sq += d * d;
            }
            (sum_sq / (slice.len() - 1) as f64).sqrt()
        };

        let ratio = 2.0_f64.powf(3.5 / 12.0); // non-integer fractional shift
        let expected_period = period / ratio;
        let delay = 220usize;
        let lookahead = 80usize;

        for &synthesis_mode in &[
            SynthesisMode::WindowedPsola,
            SynthesisMode::LocalizedPulseRelocation,
            SynthesisMode::AdaptiveHybrid,
        ] {
            let mut engine = ResidualPsolaEngine::new(
                LOW_RATE,
                delay,
                WindowMode::AdaptiveAsymmetric,
                synthesis_mode,
            )
            .unwrap();
            let mut clock = ContinuousPitchClock::new();
            let mut output = Vec::with_capacity(total);
            let mut next_mark = 0usize;
            let mut buf = [0.0_f64; 8];

            for (n, &sample) in input.iter().enumerate() {
                let t = n as u64;
                engine.push_periodic_sample(t, sample);
                while next_mark < marks.len() && marks[next_mark].time <= t as f64 {
                    engine.push_source_mark(marks[next_mark]);
                    next_mark += 1;
                }
                if (lookahead..active_len).contains(&n) {
                    let sched = (n - lookahead) as u64;
                    let c = clock.advance(sched, period, ratio, &mut buf);
                    for &st in &buf[..c] {
                        let _ = engine.schedule_at(st, ratio, t);
                    }
                }
                let (y, _) = engine.pop_output(t);
                assert!(y.is_finite(), "non-finite sample at n={n}");
                output.push(y);
            }

            // 1) Verify shifted fundamental frequency on diffuse high-frequency residual.
            let min_lag = (expected_period * 0.70).floor() as usize;
            let max_lag = (expected_period * 1.30).ceil() as usize;
            let est_period = estimate_period_autocorr(&output[4_000..12_000], min_lag, max_lag);
            let freq_err = (est_period - expected_period).abs() / expected_period;
            assert!(
                freq_err < 0.015,
                "diffuse fractional shift F0 error for {synthesis_mode:?}: expected T={expected_period:.2}, got {est_period:.2}"
            );

            // 2) Verify RMS stability and high-frequency content retention across wraps 1 vs 4.
            let rms_early = rms(&output[4_000..8_000]);
            let rms_late = rms(&output[28_000..32_000]);
            let in_out_db = 20.0 * (rms_early / in_rms).log10();
            assert!(
                in_out_db.abs() < 3.5,
                "diffuse fractional RMS offset for {synthesis_mode:?}: {in_out_db:.2} dB"
            );
            let drift_db = 20.0 * (rms_late / rms_early).log10();
            assert!(
                drift_db.abs() < 0.5,
                "ring-wrap RMS drift for {synthesis_mode:?}: {drift_db:.3} dB"
            );
            let out_hf_rms = {
                let mut sum_sq = 0.0;
                let slice = &output[28_000..32_000];
                for w in slice.windows(2) {
                    let d = w[1] - w[0];
                    sum_sq += d * d;
                }
                (sum_sq / (slice.len() - 1) as f64).sqrt()
            };
            let hf_ratio = out_hf_rms / in_hf_rms;
            assert!(
                (0.55..=1.80).contains(&hf_ratio),
                "high-frequency energy degraded after wraps for {synthesis_mode:?}: ratio={hf_ratio:.3}"
            );

            // 3) Verify actual audio waveform content accuracy across ring wraps:
            //    align a 1500-sample steady block from wrap 1 against wrap 4 over one synthesis period
            //    and confirm high normalized cross-correlation (not just RMS/silence).
            let block_len = 1_500usize;
            let early_start = 4_000usize;
            let late_base = 28_000usize;
            let search_span = (2.0 * expected_period).ceil() as usize + 2;
            let mut best_corr = f64::NEG_INFINITY;
            for lag in 0..=search_span {
                let mut num = 0.0;
                let mut e1 = 0.0;
                let mut e2 = 0.0;
                for i in 0..block_len {
                    let a = output[early_start + i];
                    let b = output[late_base + lag + i];
                    num += a * b;
                    e1 += a * a;
                    e2 += b * b;
                }
                let denom = (e1 * e2).sqrt();
                if denom > 1e-12 {
                    best_corr = best_corr.max(num / denom);
                }
            }
            assert!(
                best_corr > 0.92,
                "ring-wrap waveform content degraded for {synthesis_mode:?}: corr={best_corr:.4}"
            );

            // 4) After flushing with silence, tail must decay to exact zero.
            let max_tail = output[total - 500..]
                .iter()
                .fold(0.0_f64, |acc, &x| acc.max(x.abs()));
            assert_eq!(
                max_tail, 0.0,
                "non-zero silence tail after ring wraps for {synthesis_mode:?}: {max_tail}"
            );

            // 5) Verify reset and set_modes leave engine cleanly reusable.
            engine.set_modes(WindowMode::SymmetricHann, SynthesisMode::WindowedPsola);
            engine.reset();
            assert_eq!(engine.pop_output(0), (0.0, false));
        }
    }
}
