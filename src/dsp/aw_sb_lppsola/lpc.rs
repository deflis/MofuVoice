//! Asymmetric-window LPC/Weighted LPC vocal-tract analysis, LSP conversion,
//! constrained LSP interpolation, formant warping, and time-varying inverse
//! and synthesis filtering for AW-SB-LPPSOLA.
//!
//! All algorithms are implemented in-repository in `f64` with zero heap
//! allocation during streaming processing.

use std::f64::consts::{LN_10, LN_2, PI};

/// Even LPC order tuned for the internal low/mid-band processing rate (P/2 = 14 pairs).
pub(crate) const LPC_ORDER: usize = 28;
const HALF_ORDER: usize = LPC_ORDER / 2;

/// Supported internal low/mid-band sample rates (derived from 44.1 kHz and 48 kHz).
#[allow(dead_code)]
pub(crate) const SUPPORTED_LOW_SAMPLE_RATES: [f64; 2] = [22_050.0, 24_000.0];

/// Physical analysis window duration (25 ms, within the 20-30 ms design range).
#[allow(dead_code)]
pub(crate) const LPC_WINDOW_DURATION_SECS: f64 = 0.025;

/// Maximum analysis window capacity: 25 ms at 24 kHz (`600` samples; `551` at 22.05 kHz).
pub(crate) const LPC_WINDOW_LEN: usize = 600;

/// Physical upper frequency (Hz) of the exact linear formant-warping band.
#[allow(dead_code)]
pub(crate) const WARP_LINEAR_KNEE_HZ: f64 = 4_500.0;

/// Default minimum angular spacing (radians) between adjacent LSP frequencies.
#[allow(dead_code)]
pub(crate) const DEFAULT_MIN_LSP_SPACING: f64 = 0.015;

/// Smallest representable minimum LSP spacing enforced for IEEE 754 postconditions.
#[allow(dead_code)]
pub(crate) const MIN_ALLOWED_LSP_SPACING: f64 = 1e-6;

/// Maximum feasible LSP spacing leaving room for margins at 0 and pi plus float slack.
const MAX_MIN_LSP_SPACING: f64 = (PI - 1e-6) / (LPC_ORDER + 1) as f64;

/// Upper bound on reflection coefficient magnitude for strict minimum-phase stability.
const MAX_REFLECTION_COEFF: f64 = 0.9995;

/// Conservative reflection bound used when conditioning ill-conditioned/warped filters.
const MAX_CONDITIONED_REFLECTION_COEFF: f64 = 0.995;

/// Maximum L1 norm accepted for direct-form order-28 polynomial reconstruction
/// before switching to cancellation-free spectral conditioning.
const MAX_DIRECT_FORM_L1: f64 = 1e4;

/// Maximum unit-impulse peak allowed when accepting a conditioned order-28 filter
/// in `lsp_to_lpc` (4x headroom below `SYNTHESIS_SAFETY_CEILING`).
const MAX_CONDITIONED_IMPULSE_PEAK: f64 = 0.25 * SYNTHESIS_SAFETY_CEILING;

/// Energy floor below which a frame is treated as silence and returns identity LPC.
const SILENCE_ENERGY_FLOOR: f64 = 1e-24;

/// White-noise diagonal stabilization added to autocorrelation R[0].
const WHITE_NOISE_FLOOR: f64 = 1e-12;

/// Relative diagonal load for low-band LPC. This limits narrow spectral peaks
/// fitted to individual harmonics and keeps the periodic residual observable.
const LPC_DIAGONAL_LOAD: f64 = 1e-5;

/// Ridge stabilization for the residual-weighted Gram matrix in Weighted LPC.
const WEIGHTED_GRAM_RIDGE: f64 = 1e-8;

/// Default asymmetric window focus in `[0.0, 1.0]`.
const DEFAULT_WINDOW_FOCUS: f64 = 0.25;

/// Frequency bins for cancellation-free spectral-envelope warping / conditioning.
const WARP_SPEC_BINS: usize = 512;
const WARP_COSINES: [f64; WARP_SPEC_BINS] = warp_cosines();

const fn warp_cosines() -> [f64; WARP_SPEC_BINS] {
    let mut output = [0.0; WARP_SPEC_BINS];
    let mut i = 0;
    while i < WARP_SPEC_BINS / 2 {
        // Reflect across pi/2 so the cosine series is evaluated on [0, pi/2].
        let x = (i as f64 + 0.5) * (PI / WARP_SPEC_BINS as f64);
        let mut sum = 1.0;
        let mut term = 1.0;
        let mut k = 1;
        while k <= 12 {
            term *= -x * x / ((2 * k - 1) * 2 * k) as f64;
            sum += term;
            k += 1;
        }
        output[i] = sum;
        output[WARP_SPEC_BINS - 1 - i] = -sum;
        i += 1;
    }
    output
}

/// 60 dB spectral dynamic-range cap (`-6 * ln(10)`) preventing extreme resonance blowups.
const MAX_WARP_LOG_DYNAMIC_RANGE: f64 = 6.0 * LN_10;

/// Safety output ceiling for time-varying all-pole synthesis stability guard.
const SYNTHESIS_SAFETY_CEILING: f64 = 1e4;

/// Threshold below which filter state samples are flushed to zero to prevent subnormals.
const SUBNORMAL_FLUSH: f64 = 1e-30;

const _: () = assert!(LPC_ORDER >= 2 && LPC_ORDER.is_multiple_of(2));
const _: () = assert!(LPC_WINDOW_LEN > LPC_ORDER);

/// Linear predictive analysis coefficients representing `A(z) = 1 + sum_{k=1}^P a_k z^{-k}`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
pub(crate) struct LpcCoeffs {
    /// Predictor coefficients `[a_1, a_2, ..., a_P]`.
    pub a: [f64; LPC_ORDER],
    /// RMS excitation gain estimate (`sqrt(prediction_error / window_energy)`).
    pub gain: f64,
    /// Normalized prediction error ratio `E_P / R[0]` in `[0.0, 1.0]`.
    pub prediction_error_ratio: f64,
}

#[allow(dead_code)]
impl LpcCoeffs {
    /// Neutral identity filter `A(z) = 1`.
    pub(crate) const fn identity() -> Self {
        Self {
            a: [0.0; LPC_ORDER],
            gain: 1.0,
            prediction_error_ratio: 1.0,
        }
    }
}

/// Line Spectral Pair (LSP) angular frequencies strictly ordered in `(0, pi)`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[allow(dead_code)]
pub(crate) struct LspFreqs {
    /// Interleaved roots `[p_0, q_0, p_1, q_1, ..., p_{M-1}, q_{M-1}]` in radians.
    pub omega: [f64; LPC_ORDER],
}

#[allow(dead_code)]
impl LspFreqs {
    /// Uniformly spaced LSPs corresponding exactly to `LpcCoeffs::identity()`.
    pub(crate) fn uniform() -> Self {
        let mut omega = [0.0; LPC_ORDER];
        let step = PI / (LPC_ORDER + 1) as f64;
        for (i, slot) in omega.iter_mut().enumerate() {
            *slot = (i + 1) as f64 * step;
        }
        Self { omega }
    }
}

/// LPC estimation method.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub(crate) enum LpcMethod {
    /// Baseline asymmetric-window autocorrelation + Levinson-Durbin.
    Autocorrelation,
    /// Two-pass residual-weighted Gram linear system solved via Cholesky decomposition.
    Weighted,
}

/// Validates that `low_sample_rate` is one of the supported internal low rates
/// (`22_050.0` Hz or `24_000.0` Hz, derived from 44.1 kHz and 48 kHz).
#[allow(dead_code)]
pub(crate) fn validate_low_sample_rate(low_sample_rate: f64) -> Result<(), &'static str> {
    if !low_sample_rate.is_finite() || !SUPPORTED_LOW_SAMPLE_RATES.contains(&low_sample_rate) {
        return Err("low_sample_rate must be 22050.0 or 24000.0 Hz");
    }
    Ok(())
}

/// Computes the active ~25 ms analysis window length for a supported low sample rate
/// (`600` samples at 24 kHz, `551` samples at 22.05 kHz).
#[allow(dead_code)]
pub(crate) fn analysis_window_len(low_sample_rate: f64) -> Result<usize, &'static str> {
    validate_low_sample_rate(low_sample_rate)?;
    let len = (low_sample_rate * LPC_WINDOW_DURATION_SECS).round() as usize;
    if len <= LPC_ORDER || len > LPC_WINDOW_LEN {
        return Err("derived analysis window length out of supported buffer bounds");
    }
    Ok(len)
}

/// Computes the normalized warp knee frequency `WARP_LINEAR_KNEE_HZ / (low_sample_rate / 2)`
/// (`0.375` at 24 kHz, `4500.0 / 11025.0` at 22.05 kHz).
#[allow(dead_code)]
pub(crate) fn warp_linear_knee_norm(low_sample_rate: f64) -> Result<f64, &'static str> {
    validate_low_sample_rate(low_sample_rate)?;
    let nyquist = 0.5 * low_sample_rate;
    let knee = WARP_LINEAR_KNEE_HZ / nyquist;
    if !(0.0..0.5).contains(&knee) {
        return Err("derived warp knee frequency must lie below half of Nyquist");
    }
    Ok(knee)
}

/// Validates minimum LSP spacing so that `margin = delta` leaves a feasible,
/// IEEE-754-representable polytope with exact spacing guarantees.
#[allow(dead_code)]
pub(crate) fn validate_min_spacing(min_spacing: f64) -> Result<(), &'static str> {
    if !min_spacing.is_finite()
        || !(MIN_ALLOWED_LSP_SPACING..=MAX_MIN_LSP_SPACING).contains(&min_spacing)
    {
        return Err("min_spacing must be finite and within [1e-6, (pi - 1e-6) / (LPC_ORDER + 1)]");
    }
    Ok(())
}

/// Validates strict LSP invariants: all finite, strictly inside `(0, pi)`,
/// and strictly increasing (`omega[i] > omega[i - 1]`).
#[allow(dead_code)]
pub(crate) fn validate_lsp(lsp: &LspFreqs) -> Result<(), &'static str> {
    let first = lsp.omega[0];
    if !first.is_finite() || first <= 0.0 || first >= PI {
        return Err("LSP frequencies must be finite and strictly within (0, pi)");
    }
    for i in 1..LPC_ORDER {
        let cur = lsp.omega[i];
        if !cur.is_finite() || cur <= 0.0 || cur >= PI {
            return Err("LSP frequencies must be finite and strictly within (0, pi)");
        }
        if cur <= lsp.omega[i - 1] {
            return Err("LSP frequencies must be strictly increasing");
        }
    }
    Ok(())
}

/// Validates non-decreasing in-domain LSP coordinates (all finite, strictly inside `(0, pi)`,
/// and `omega[i] >= omega[i - 1]`) for projection via `project_nondecreasing_lsp`.
fn validate_non_decreasing_lsp_domain(lsp: &LspFreqs) -> Result<(), &'static str> {
    let first = lsp.omega[0];
    if !first.is_finite() || first <= 0.0 || first >= PI {
        return Err("LSP frequencies must be finite and strictly within (0, pi)");
    }
    for i in 1..LPC_ORDER {
        let cur = lsp.omega[i];
        if !cur.is_finite() || cur <= 0.0 || cur >= PI {
            return Err("LSP frequencies must be finite and strictly within (0, pi)");
        }
        if cur < lsp.omega[i - 1] {
            return Err("LSP frequencies must be non-decreasing before spacing projection");
        }
    }
    Ok(())
}

/// Generates an adaptive asymmetric analysis window emphasizing recent samples
/// without requiring future lookahead beyond the newest sample index.
///
/// `window_focus` in `[0.0, 1.0]` controls the effective integration length:
/// `0.0` yields a broad ~25 ms asymmetric half-Hann window, while `1.0`
/// concentrates weight tightly near the newest samples via an exponential taper.
#[allow(dead_code)]
pub(crate) fn build_asymmetric_window(
    window: &mut [f64],
    window_focus: f64,
) -> Result<(), &'static str> {
    if window.is_empty() {
        return Err("asymmetric window slice must not be empty");
    }
    if !window_focus.is_finite() || !(0.0..=1.0).contains(&window_focus) {
        return Err("window_focus must be finite and within [0.0, 1.0]");
    }
    let len = window.len();
    if len == 1 {
        window[0] = 1.0;
        return Ok(());
    }
    let last = (len - 1) as f64;
    let peak_idx = ((0.82 + 0.08 * window_focus) * last)
        .round()
        .clamp(1.0, (len - 2).max(1) as f64) as usize;
    let exp_decay = 3.5 * window_focus;
    let left_denom = peak_idx as f64 + 0.5;
    let right_denom = (len - 1 - peak_idx) as f64 + 0.5;

    for (n, slot) in window.iter_mut().enumerate() {
        *slot = if n <= peak_idx {
            let u = (n as f64 + 0.5) / left_denom;
            let s = (0.5 * PI * u).sin();
            s * s * (-exp_decay * (1.0 - u)).exp()
        } else {
            let v = (n - peak_idx) as f64 / right_denom;
            let c = (0.5 * PI * v).cos();
            c * c
        };
    }
    Ok(())
}

/// Zero-allocation streaming LPC analyzer supporting Autocorrelation (Levinson-Durbin)
/// and two-pass Weighted LPC (residual-weighted Gram linear system solved via Cholesky
/// decomposition with Schur-Cohn stability enforcement).
#[allow(dead_code)]
pub(crate) struct LpcAnalyzer {
    low_sample_rate: f64,
    method: LpcMethod,
    bandwidth_expansion: f64,
    window_focus: f64,
    window_len: usize,
    window: [f64; LPC_WINDOW_LEN],
    window_energy: f64,
    last_weighted_pass_used: bool,
    last_weighted_ac_blend: f64,
    // Preallocated streaming scratch buffers (active prefix is `0..window_len`).
    raw: [f64; LPC_WINDOW_LEN],
    windowed: [f64; LPC_WINDOW_LEN],
    autocorr: [f64; LPC_ORDER + 1],
    ld_prev: [f64; LPC_ORDER],
    residual: [f64; LPC_WINDOW_LEN],
    weights: [f64; LPC_WINDOW_LEN],
    gram: [f64; LPC_ORDER * LPC_ORDER],
    chol: [f64; LPC_ORDER * LPC_ORDER],
    rhs: [f64; LPC_ORDER],
}

#[allow(dead_code)]
impl LpcAnalyzer {
    /// Creates a new analyzer for a supported internal low sample rate (`22_050.0` or
    /// `24_000.0` Hz) with precomputed ~25 ms asymmetric window and scratch storage.
    pub(crate) fn new(
        low_sample_rate: f64,
        method: LpcMethod,
        bandwidth_expansion: f64,
    ) -> Result<Self, &'static str> {
        let window_len = analysis_window_len(low_sample_rate)?;
        if !bandwidth_expansion.is_finite() || !(0.8..=1.0).contains(&bandwidth_expansion) {
            return Err("bandwidth_expansion must be finite and within [0.8, 1.0]");
        }
        let mut window = [0.0; LPC_WINDOW_LEN];
        build_asymmetric_window(&mut window[..window_len], DEFAULT_WINDOW_FOCUS)?;
        let window_energy = window[..window_len]
            .iter()
            .map(|&w| w * w)
            .sum::<f64>()
            .max(1e-12);

        Ok(Self {
            low_sample_rate,
            method,
            bandwidth_expansion,
            window_focus: DEFAULT_WINDOW_FOCUS,
            window_len,
            window,
            window_energy,
            last_weighted_pass_used: false,
            last_weighted_ac_blend: 1.0,
            raw: [0.0; LPC_WINDOW_LEN],
            windowed: [0.0; LPC_WINDOW_LEN],
            autocorr: [0.0; LPC_ORDER + 1],
            ld_prev: [0.0; LPC_ORDER],
            residual: [0.0; LPC_WINDOW_LEN],
            weights: [1.0; LPC_WINDOW_LEN],
            gram: [0.0; LPC_ORDER * LPC_ORDER],
            chol: [0.0; LPC_ORDER * LPC_ORDER],
            rhs: [0.0; LPC_ORDER],
        })
    }

    /// Updates the asymmetric window focus in `[0.0, 1.0]` without heap allocation.
    pub(crate) fn set_window_focus(&mut self, window_focus: f64) -> Result<(), &'static str> {
        build_asymmetric_window(&mut self.window[..self.window_len], window_focus)?;
        self.window[self.window_len..].fill(0.0);
        self.window_focus = window_focus;
        self.window_energy = self.window[..self.window_len]
            .iter()
            .map(|&w| w * w)
            .sum::<f64>()
            .max(1e-12);
        Ok(())
    }

    /// Returns the currently configured low-band sample rate.
    pub(crate) fn low_sample_rate(&self) -> f64 {
        self.low_sample_rate
    }

    /// Returns the active physical ~25 ms analysis window length in samples.
    pub(crate) fn window_len(&self) -> usize {
        self.window_len
    }

    /// Returns the active asymmetric analysis window weights (`len == window_len()`).
    pub(crate) fn window(&self) -> &[f64] {
        &self.window[..self.window_len]
    }

    /// Returns whether the most recent `analyze` call accepted the Weighted LPC
    /// second-pass Cholesky solution (false for Autocorrelation or fallback).
    pub(crate) fn last_weighted_pass_used(&self) -> bool {
        self.last_weighted_pass_used
    }

    /// Returns the Toeplitz-autocorrelation blend factor used in the most recent
    /// `analyze` call (`0.0` = pure residual-weighted Gram solve, `1.0` = pure AC).
    pub(crate) fn last_weighted_ac_blend(&self) -> f64 {
        self.last_weighted_ac_blend
    }

    /// Analyzes a slice of causal past history ordered from oldest to newest sample.
    ///
    /// Uses at most the most recent `window_len()` samples (left zero-padded if shorter)
    /// and performs zero heap allocations. If the active slice is empty, silent, or
    /// contains any non-finite (`NaN`/`Inf`) sample, scratch buffers are cleared and
    /// `LpcCoeffs::identity()` is returned cleanly without poisoning subsequent frames.
    pub(crate) fn analyze(&mut self, history_oldest_to_newest: &[f64]) -> LpcCoeffs {
        self.last_weighted_pass_used = false;
        self.last_weighted_ac_blend = 1.0;

        let win_len = self.window_len;
        if history_oldest_to_newest.is_empty() {
            return LpcCoeffs::identity();
        }
        let take = history_oldest_to_newest.len().min(win_len);
        let src = &history_oldest_to_newest[history_oldest_to_newest.len() - take..];
        let pad = win_len - take;
        self.raw[..pad].fill(0.0);
        self.raw[pad..win_len].copy_from_slice(src);

        let mut energy = 0.0;
        for i in 0..win_len {
            let x = self.raw[i];
            if !x.is_finite() {
                self.raw[..win_len].fill(0.0);
                self.windowed[..win_len].fill(0.0);
                return LpcCoeffs::identity();
            }
            let sw = x * self.window[i];
            self.windowed[i] = sw;
            energy += sw * sw;
        }
        if energy <= SILENCE_ENERGY_FLOOR || !energy.is_finite() {
            return LpcCoeffs::identity();
        }

        // Compute autocorrelation R[0..=P] with white-noise floor stabilization.
        self.autocorr[0] = energy * (1.0 + LPC_DIAGONAL_LOAD) + WHITE_NOISE_FLOOR * energy.min(1.0);
        autocorrelate(&self.windowed[..win_len], &mut self.autocorr[1..=LPC_ORDER]);

        let (ac_a, ac_err, ac_max_k) = self.solve_levinson_durbin();
        let (mut a, max_k) = match self.method {
            LpcMethod::Autocorrelation => (ac_a, ac_max_k),
            LpcMethod::Weighted => self.solve_weighted_pass(&ac_a, ac_max_k),
        };

        // Apply bandwidth expansion; gently strengthen if reflection coeffs are extreme.
        let effective_gamma = if max_k > 0.995 {
            let excess = ((max_k - 0.995) / (MAX_REFLECTION_COEFF - 0.995)).clamp(0.0, 1.0);
            self.bandwidth_expansion.min(1.0 - 0.008 * excess)
        } else {
            self.bandwidth_expansion
        };
        apply_bandwidth_expansion(&mut a, effective_gamma);

        // Compute actual prediction error energy of the final filter on the windowed frame.
        let final_err = match self.method {
            LpcMethod::Autocorrelation if (effective_gamma - 1.0).abs() < 1e-15 => ac_err,
            _ => self.evaluate_prediction_error(&a),
        };
        let r0 = self.autocorr[0].max(SILENCE_ENERGY_FLOOR);
        let prediction_error_ratio = (final_err / r0).clamp(0.0, 1.0);
        let gain = (final_err / self.window_energy).max(0.0).sqrt();

        LpcCoeffs {
            a,
            gain,
            prediction_error_ratio,
        }
    }

    fn solve_levinson_durbin(&mut self) -> ([f64; LPC_ORDER], f64, f64) {
        levinson_durbin_from_autocorr(&self.autocorr, &mut self.ld_prev, MAX_REFLECTION_COEFF)
    }

    /// Pass 2 of Weighted LPC: computes the pass-1 inverse-filter residual, constructs
    /// inverse-residual-magnitude weights `W[n]` to down-weight glottal excitation spikes,
    /// and solves the resulting symmetric positive-definite residual-weighted Gram linear
    /// system `G * a = -b` via Cholesky decomposition (not Toeplitz autocorrelation).
    /// Schur-Cohn stability is verified on the Cholesky solution, with monotonic blending
    /// toward the pass-1 Toeplitz autocorrelation system only if needed.
    fn solve_weighted_pass(
        &mut self,
        pass1_a: &[f64; LPC_ORDER],
        pass1_max_k: f64,
    ) -> ([f64; LPC_ORDER], f64) {
        let win_len = self.window_len;

        // Compute unwindowed inverse-filter residual so GCI magnitudes are uniform
        // across the analysis window. Skip the initial LPC_ORDER startup samples when
        // estimating mean residual magnitude so startup transients do not skew weights.
        let mut weighted_abs_sum = 0.0;
        let mut active_w2_sum = 0.0;
        for n in 0..win_len {
            let mut e = self.raw[n];
            let max_k = n.min(LPC_ORDER);
            for (k, &ak) in pass1_a.iter().enumerate().take(max_k) {
                e += ak * self.raw[n - 1 - k];
            }
            self.residual[n] = e;
            if n >= LPC_ORDER {
                let w2 = self.window[n] * self.window[n];
                weighted_abs_sum += w2 * e.abs();
                active_w2_sum += w2;
            }
        }
        let mean_abs_e = weighted_abs_sum / active_w2_sum.max(1e-12);
        if mean_abs_e <= SILENCE_ENERGY_FLOOR || !mean_abs_e.is_finite() {
            return (*pass1_a, pass1_max_k);
        }

        // Smooth |e_0[n]| with a short 3-tap kernel [0.25, 0.5, 0.25] so glottal spikes
        // are sharply down-weighted without smearing into the closed glottis phase.
        // Combine with the squared asymmetric analysis window so the weighted Gram system
        // directly minimizes sum_n w_win[n]^2 * W_res[n] * (x[n] + sum_k a_k x[n-k])^2
        // without window-slope distortion during the closed glottis phase.
        let eps = 0.5 * mean_abs_e + WHITE_NOISE_FLOOR;
        self.weights[..LPC_ORDER].fill(0.0);
        for n in LPC_ORDER..win_len {
            let left = self.residual[n - 1].abs();
            let center = self.residual[n].abs();
            let right = if n + 1 < win_len {
                self.residual[n + 1].abs()
            } else {
                center
            };
            let smoothed = 0.25 * left + 0.5 * center + 0.25 * right;
            let ratio = eps / (eps + smoothed);
            let res_weight = (ratio * ratio).clamp(0.01, 1.0);
            let w2 = self.window[n] * self.window[n];
            self.weights[n] = w2 * res_weight;
        }

        // Assemble the residual-weighted Gram matrix G[i, j] = sum_n w_eff[n] x[n-i-1] x[n-j-1]
        // and RHS b[i] = sum_n w_eff[n] x[n] x[n-i-1] over the unwindowed history x[n].
        self.gram.fill(0.0);
        self.rhs.fill(0.0);
        for i in 0..LPC_ORDER {
            let lag_i = i + 1;
            let mut b_sum = 0.0;
            for n in LPC_ORDER..win_len {
                b_sum += self.weights[n] * self.raw[n] * self.raw[n - lag_i];
            }
            self.rhs[i] = b_sum;

            for j in 0..=i {
                let lag_j = j + 1;
                let mut g_sum = 0.0;
                for n in LPC_ORDER..win_len {
                    g_sum += self.weights[n] * self.raw[n - lag_i] * self.raw[n - lag_j];
                }
                self.gram[i * LPC_ORDER + j] = g_sum;
                self.gram[j * LPC_ORDER + i] = g_sum;
            }
        }

        // Add diagonal ridge for Cholesky conditioning on low-rank closed-phase frames.
        let diag_floor = WEIGHTED_GRAM_RIDGE * self.autocorr[0];
        for i in 0..LPC_ORDER {
            self.gram[i * LPC_ORDER + i] += diag_floor;
        }

        // Solve the residual-weighted Gram linear system via Cholesky; blend toward the
        // unconditionally stable pass-1 autocorrelation system only if Schur-Cohn fails.
        for &blend in &[0.0, 0.125, 0.25, 0.5, 0.75] {
            if let Some(candidate) = self.solve_blended_cholesky(blend) {
                if let Some(max_k) = max_reflection_magnitude(&candidate) {
                    if max_k < MAX_REFLECTION_COEFF {
                        self.last_weighted_pass_used = true;
                        self.last_weighted_ac_blend = blend;
                        return (candidate, max_k);
                    }
                }
            }
        }
        (*pass1_a, pass1_max_k)
    }

    fn solve_blended_cholesky(&mut self, ac_blend: f64) -> Option<[f64; LPC_ORDER]> {
        let w_scale = 1.0 - ac_blend;
        self.chol.fill(0.0);

        for i in 0..LPC_ORDER {
            for j in 0..=i {
                let mut sum = w_scale * self.gram[i * LPC_ORDER + j]
                    + ac_blend * self.autocorr[i.abs_diff(j)];
                for k in 0..j {
                    sum -= self.chol[i * LPC_ORDER + k] * self.chol[j * LPC_ORDER + k];
                }
                if i == j {
                    if !sum.is_finite() || sum <= SUBNORMAL_FLUSH {
                        return None;
                    }
                    self.chol[i * LPC_ORDER + j] = sum.sqrt();
                } else {
                    self.chol[i * LPC_ORDER + j] = sum / self.chol[j * LPC_ORDER + j];
                }
            }
        }

        // Forward substitution: L * y = -(blended rhs).
        let mut y = [0.0; LPC_ORDER];
        for i in 0..LPC_ORDER {
            let rhs_i = w_scale * self.rhs[i] + ac_blend * self.autocorr[i + 1];
            let mut sum = -rhs_i;
            for (k, &yk) in y.iter().enumerate().take(i) {
                sum -= self.chol[i * LPC_ORDER + k] * yk;
            }
            y[i] = sum / self.chol[i * LPC_ORDER + i];
        }

        // Backward substitution: L^T * a = y.
        let mut a = [0.0; LPC_ORDER];
        for i in (0..LPC_ORDER).rev() {
            let mut sum = y[i];
            for (k, &ak) in a.iter().enumerate().skip(i + 1) {
                sum -= self.chol[k * LPC_ORDER + i] * ak;
            }
            let val = sum / self.chol[i * LPC_ORDER + i];
            if !val.is_finite() {
                return None;
            }
            a[i] = val;
        }
        Some(a)
    }

    fn evaluate_prediction_error(&self, a: &[f64; LPC_ORDER]) -> f64 {
        // E = R[0] + 2 * sum_k a_k R[k] + sum_{j,k} a_j a_k R[|j-k|]
        let mut err = self.autocorr[0];
        for (i, &ai) in a.iter().enumerate() {
            err += 2.0 * ai * self.autocorr[i + 1];
            err += ai * ai * self.autocorr[0];
            for (j, &aj) in a.iter().enumerate().take(i) {
                err += 2.0 * ai * aj * self.autocorr[i - j];
            }
        }
        err.max(0.0)
    }
}

/// Fills `output[0..LPC_ORDER]` with R[1..=LPC_ORDER] for the windowed frame.
/// Lag-parallel SIMD matches the serial scalar accumulation order bit-exactly.
fn autocorrelate(windowed: &[f64], output: &mut [f64]) {
    assert_eq!(output.len(), LPC_ORDER);
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    if std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: AVX2 support was detected on the current host.
        unsafe {
            autocorrelate_avx2(windowed, output);
        }
        return;
    }
    #[cfg(target_arch = "aarch64")]
    if std::arch::is_aarch64_feature_detected!("neon") {
        // SAFETY: NEON is required on aarch64 and was confirmed at runtime.
        unsafe {
            autocorrelate_neon(windowed, output);
        }
        return;
    }
    autocorrelate_scalar(windowed, output);
}

fn autocorrelate_scalar(windowed: &[f64], output: &mut [f64]) {
    let win_len = windowed.len();
    for (lag_idx, slot) in output.iter_mut().enumerate() {
        let lag = lag_idx + 1;
        let mut sum = 0.0;
        for n in lag..win_len {
            sum += windowed[n] * windowed[n - lag];
        }
        *slot = sum;
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn autocorrelate_avx2(windowed: &[f64], output: &mut [f64]) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let win_len = windowed.len();
    let batches = LPC_ORDER / 4 * 4;
    // SAFETY: selected after AVX2 detection. For lag_base..lag_base+3 and n >= lag_base+3,
    // the four-wide load at windowed[n - lag_base - 3] stays inside the frame.
    unsafe {
        let mut lag_base = 1;
        while lag_base + 3 <= batches {
            // Seed each lane with its scalar prefix so later adds keep serial order.
            // Memory lane order is [lag+3, lag+2, lag+1, lag].
            let mut prefix = [0.0; 4];
            for lane in 0..4 {
                let lag = lag_base + lane;
                for n in lag..(lag_base + 3) {
                    prefix[3 - lane] += windowed[n] * windowed[n - lag];
                }
            }
            let mut sum = _mm256_loadu_pd(prefix.as_ptr());
            for n in (lag_base + 3)..win_len {
                let a = _mm256_set1_pd(windowed[n]);
                let b = _mm256_loadu_pd(windowed.as_ptr().add(n - lag_base - 3));
                sum = _mm256_add_pd(sum, _mm256_mul_pd(a, b));
            }
            let mut lanes = [0.0; 4];
            _mm256_storeu_pd(lanes.as_mut_ptr(), sum);
            for lane in 0..4 {
                output[lag_base + lane - 1] = lanes[3 - lane];
            }
            lag_base += 4;
        }
        for lag in (batches + 1)..=LPC_ORDER {
            let mut sum = 0.0;
            for n in lag..win_len {
                sum += windowed[n] * windowed[n - lag];
            }
            output[lag - 1] = sum;
        }
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn autocorrelate_neon(windowed: &[f64], output: &mut [f64]) {
    use std::arch::aarch64::*;

    let win_len = windowed.len();
    let batches = LPC_ORDER / 2 * 2;
    // SAFETY: selected after NEON detection; two-lag batches stay inside the frame.
    unsafe {
        let mut lag_base = 1;
        while lag_base + 1 <= batches {
            // Seed each lane with its scalar prefix so later adds keep serial order.
            // Memory lane order is [lag+1, lag].
            let mut prefix = [0.0; 2];
            for lane in 0..2 {
                let lag = lag_base + lane;
                for n in lag..(lag_base + 1) {
                    prefix[1 - lane] += windowed[n] * windowed[n - lag];
                }
            }
            let mut sum = vld1q_f64(prefix.as_ptr());
            for n in (lag_base + 1)..win_len {
                let a = vdupq_n_f64(windowed[n]);
                let b = vld1q_f64(windowed.as_ptr().add(n - lag_base - 1));
                sum = vaddq_f64(sum, vmulq_f64(a, b));
            }
            let mut lanes = [0.0; 2];
            vst1q_f64(lanes.as_mut_ptr(), sum);
            for lane in 0..2 {
                output[lag_base + lane - 1] = lanes[1 - lane];
            }
            lag_base += 2;
        }
        for lag in (batches + 1)..=LPC_ORDER {
            let mut sum = 0.0;
            for n in lag..win_len {
                sum += windowed[n] * windowed[n - lag];
            }
            output[lag - 1] = sum;
        }
    }
}

fn levinson_durbin_from_autocorr(
    autocorr: &[f64; LPC_ORDER + 1],
    ld_prev: &mut [f64; LPC_ORDER],
    max_k_clamp: f64,
) -> ([f64; LPC_ORDER], f64, f64) {
    let mut a = [0.0; LPC_ORDER];
    let mut err = autocorr[0];
    let mut max_abs_k = 0.0_f64;

    for m in 1..=LPC_ORDER {
        let mut acc = autocorr[m];
        for i in 1..m {
            acc += a[i - 1] * autocorr[m - i];
        }
        let raw_k = if err > SUBNORMAL_FLUSH {
            -acc / err
        } else {
            0.0
        };
        let k = if raw_k.is_finite() {
            raw_k.clamp(-max_k_clamp, max_k_clamp)
        } else {
            0.0
        };
        max_abs_k = max_abs_k.max(k.abs());

        ld_prev[..m - 1].copy_from_slice(&a[..m - 1]);
        for i in 1..m {
            a[i - 1] = ld_prev[i - 1] + k * ld_prev[m - 1 - i];
        }
        a[m - 1] = k;
        err *= 1.0 - k * k;
    }
    (a, err.max(0.0), max_abs_k)
}

fn apply_bandwidth_expansion(a: &mut [f64; LPC_ORDER], gamma: f64) {
    if (gamma - 1.0).abs() < 1e-15 {
        return;
    }
    let mut g = gamma;
    for coeff in a.iter_mut() {
        *coeff *= g;
        g *= gamma;
    }
}

/// Schur-Cohn (backward Levinson-Durbin) stability test.
/// Returns `Some(max |k_m|)` if all poles lie strictly inside the unit circle,
/// or `None` if any coefficient is non-finite or any `|k_m| >= 1.0`.
#[allow(dead_code)]
pub(crate) fn max_reflection_magnitude(a: &[f64; LPC_ORDER]) -> Option<f64> {
    if a.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut cur = *a;
    let mut prev = [0.0; LPC_ORDER];
    let mut max_k = 0.0_f64;

    for m in (1..=LPC_ORDER).rev() {
        let k = cur[m - 1];
        if !k.is_finite() || k.abs() >= 1.0 {
            return None;
        }
        max_k = max_k.max(k.abs());
        if m > 1 {
            let denom = 1.0 - k * k;
            if denom <= SUBNORMAL_FLUSH {
                return None;
            }
            for i in 0..(m - 1) {
                prev[i] = (cur[i] - k * cur[m - 2 - i]) / denom;
            }
            cur[..(m - 1)].copy_from_slice(&prev[..(m - 1)]);
        }
    }
    Some(max_k)
}

/// Evaluates `C(x) = 0.5 * f[M] + sum_{k=0}^{M-1} f[k] T_{M-k}(x)` via Clenshaw recurrence.
#[inline]
fn eval_chebyshev(f: &[f64; HALF_ORDER + 1], x: f64) -> f64 {
    let mut b1 = 0.0;
    let mut b2 = 0.0;
    let two_x = 2.0 * x;
    for &coeff in &f[..HALF_ORDER] {
        let b0 = two_x * b1 - b2 + coeff;
        b2 = b1;
        b1 = b0;
    }
    x * b1 - b2 + 0.5 * f[HALF_ORDER]
}

/// Evaluates a degree-`deg` Chebyshev expansion `0.5 * a[0] + sum_{j=1}^deg a[j] T_j(x)`
/// in ascending coefficient order via Clenshaw recurrence.
#[inline]
fn eval_chebyshev_deg(a: &[f64], deg: usize, x: f64) -> f64 {
    let mut b1 = 0.0;
    let mut b2 = 0.0;
    let two_x = 2.0 * x;
    for j in (1..=deg).rev() {
        let b0 = two_x * b1 - b2 + a[j];
        b2 = b1;
        b1 = b0;
    }
    x * b1 - b2 + 0.5 * a[0]
}

#[inline]
fn opposite_nonzero_signs(a: f64, b: f64) -> bool {
    (a > 0.0 && b < 0.0) || (a < 0.0 && b > 0.0)
}

/// Bisects a root of `eval_chebyshev_deg(a, deg, w.cos())` on a strictly verified
/// opposite-sign bracket `(lo, hi)`.
fn bisect_verified_root_deg(
    a: &[f64],
    deg: usize,
    mut lo: f64,
    mut hi: f64,
    mut v_lo: f64,
    v_hi: f64,
) -> Option<f64> {
    if !lo.is_finite() || !hi.is_finite() || lo >= hi || !opposite_nonzero_signs(v_lo, v_hi) {
        return None;
    }
    for _ in 0..64 {
        let mid = 0.5 * (lo + hi);
        if hi - lo <= 1e-14 * (1.0 + lo) || mid == lo || mid == hi {
            return Some(mid);
        }
        let v_mid = eval_chebyshev_deg(a, deg, mid.cos());
        if !v_mid.is_finite() {
            return None;
        }
        if v_mid == 0.0 {
            return Some(mid);
        }
        if (v_lo > 0.0) == (v_mid > 0.0) {
            lo = mid;
            v_lo = v_mid;
        } else {
            hi = mid;
        }
    }
    Some(0.5 * (lo + hi))
}

/// Isolates all `HALF_ORDER` simple roots of a reduced Chebyshev polynomial `f` on `(0, pi)`
/// using the exact Rolle derivative ladder (`d = 1..=HALF_ORDER`).
///
/// Because every derivative `C^{(k)}` of a simple real-rooted polynomial has strictly
/// interleaved roots, each degree-`d` polynomial is strictly monotonic on every interval
/// between adjacent roots of its derivative. This eliminates grid-size limits and exact-zero
/// blind intervals entirely while using zero heap allocation.
fn isolate_chebyshev_roots_rolle(f: &[f64; HALF_ORDER + 1], out: &mut [f64; HALF_ORDER]) -> bool {
    let mut derivs = [[0.0; HALF_ORDER + 1]; HALF_ORDER + 1];
    derivs[HALF_ORDER][0] = f[HALF_ORDER];
    for j in 1..=HALF_ORDER {
        derivs[HALF_ORDER][j] = f[HALF_ORDER - j];
    }

    // Build exact Chebyshev derivatives from degree HALF_ORDER down to degree 1,
    // normalizing each derivative's magnitude to prevent coefficient overflow.
    for deg in (2..=HALF_ORDER).rev() {
        let mut dst = [0.0; HALF_ORDER + 1];
        for j in (0..deg).rev() {
            let next_term = if j + 2 < deg { dst[j + 2] } else { 0.0 };
            dst[j] = next_term + 2.0 * (j + 1) as f64 * derivs[deg][j + 1];
        }
        let scale = dst[..deg].iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
        if !scale.is_finite() || scale <= 0.0 {
            return false;
        }
        let inv_scale = 1.0 / scale;
        for slot in &mut dst[..deg] {
            *slot *= inv_scale;
        }
        derivs[deg - 1] = dst;
    }

    // Degree-1 base case: 0.5 * a[0] + a[1] * x = 0.
    let a0 = derivs[1][0];
    let a1 = derivs[1][1];
    if !a0.is_finite() || !a1.is_finite() || a1 == 0.0 {
        return false;
    }
    let x0 = -0.5 * a0 / a1;
    if !x0.is_finite() || x0 <= -1.0 || x0 >= 1.0 {
        return false;
    }

    let mut prev_roots = [0.0; HALF_ORDER];
    let mut curr_roots = [0.0; HALF_ORDER];
    prev_roots[0] = x0.acos();

    // Climb Rolle intervals from degree 2 up to HALF_ORDER.
    for deg in 2..=HALF_ORDER {
        for k in 0..deg {
            let lo = if k == 0 { 0.0 } else { prev_roots[k - 1] };
            let hi = if k + 1 == deg { PI } else { prev_roots[k] };
            let v_lo = eval_chebyshev_deg(&derivs[deg], deg, lo.cos());
            let v_hi = eval_chebyshev_deg(&derivs[deg], deg, hi.cos());
            let Some(root) = bisect_verified_root_deg(&derivs[deg], deg, lo, hi, v_lo, v_hi) else {
                return false;
            };
            if !root.is_finite() || root <= 0.0 || root >= PI {
                return false;
            }
            if k > 0 && root <= curr_roots[k - 1] {
                return false;
            }
            curr_roots[k] = root;
        }
        prev_roots[..deg].copy_from_slice(&curr_roots[..deg]);
    }

    out.copy_from_slice(&prev_roots);
    true
}

fn find_single_polynomial_roots(f: &[f64; HALF_ORDER + 1], out: &mut [f64; HALF_ORDER]) -> bool {
    if grid_chebyshev_roots(f, out) {
        return true;
    }
    isolate_chebyshev_roots_rolle(f, out)
}

/// Find distinct sign-changing brackets in cosine space. A degree-14 polynomial
/// with 14 disjoint brackets has exactly one root in each. Closely clustered or
/// grid-aligned roots use the derivative ladder if any bracket is missing.
fn grid_chebyshev_roots(f: &[f64; HALF_ORDER + 1], out: &mut [f64; HALF_ORDER]) -> bool {
    let mut hi = 1.0;
    let mut v_hi = eval_chebyshev(f, hi);
    let mut count = 0;
    let scale = f.iter().map(|v| v.abs()).sum::<f64>().max(1.0);
    for lo in WARP_COSINES.iter().copied().step_by(4).chain([-1.0]) {
        let v_lo = eval_chebyshev(f, lo);
        if opposite_nonzero_signs(v_lo, v_hi) {
            let Some(slot) = out.get_mut(count) else {
                return false;
            };
            let (mut a, mut b, mut va) = (lo, hi, v_lo);
            for _ in 0..42 {
                let mid = (a + b) * 0.5;
                let value = eval_chebyshev(f, mid);
                if value == 0.0 {
                    a = mid;
                    b = mid;
                    break;
                }
                if (value > 0.0) == (va > 0.0) {
                    a = mid;
                    va = value;
                } else {
                    b = mid;
                }
            }
            let root = ((a + b) * 0.5).acos();
            let residual = eval_chebyshev(f, root.cos()).abs();
            if !(0.0..PI).contains(&root) || !residual.is_finite() || residual >= 1e-9 * scale {
                return false;
            }
            *slot = root;
            count += 1;
        } else if v_lo == 0.0 || !v_lo.is_finite() {
            return false;
        }
        hi = lo;
        v_hi = v_lo;
    }
    count == HALF_ORDER
}

/// Converts strictly minimum-phase LPC coefficients to raw interleaved LSP frequencies
/// WITHOUT applying spacing projection, validating P/Q ownership, strict interleaving,
/// and Chebyshev residual accuracy directly.
#[allow(dead_code)]
pub(crate) fn lpc_to_raw_lsp(lpc: &LpcCoeffs) -> Result<LspFreqs, &'static str> {
    if max_reflection_magnitude(&lpc.a).is_none() {
        return Err("LPC filter is not strictly minimum-phase or contains non-finite values");
    }

    // Build symmetric reduced polynomials P'(z) = P(z)/(1+z^-1) and Q'(z) = Q(z)/(1-z^-1).
    let mut f1 = [0.0; HALF_ORDER + 1];
    let mut f2 = [0.0; HALF_ORDER + 1];
    f1[0] = 1.0;
    f2[0] = 1.0;
    for k in 1..=HALF_ORDER {
        let a_k = lpc.a[k - 1];
        let a_rev = lpc.a[LPC_ORDER - k];
        f1[k] = a_k + a_rev - f1[k - 1];
        f2[k] = a_k - a_rev + f2[k - 1];
    }

    let mut p_roots = [0.0; HALF_ORDER];
    let mut q_roots = [0.0; HALF_ORDER];
    if !find_single_polynomial_roots(&f1, &mut p_roots)
        || !find_single_polynomial_roots(&f2, &mut q_roots)
    {
        return Err("failed to isolate all P/Q LSP roots");
    }

    let result = validate_lsp_roots(&f1, &f2, &p_roots, &q_roots);
    if result.is_ok() {
        return result;
    }
    // Near an ambiguous P/Q interleave, prefer the original angular bisection.
    if !isolate_chebyshev_roots_rolle(&f1, &mut p_roots)
        || !isolate_chebyshev_roots_rolle(&f2, &mut q_roots)
    {
        return Err("failed to isolate all P/Q LSP roots");
    }
    validate_lsp_roots(&f1, &f2, &p_roots, &q_roots)
}

fn validate_lsp_roots(
    f1: &[f64; HALF_ORDER + 1],
    f2: &[f64; HALF_ORDER + 1],
    p_roots: &[f64; HALF_ORDER],
    q_roots: &[f64; HALF_ORDER],
) -> Result<LspFreqs, &'static str> {
    // Validate Chebyshev residual accuracy and strict raw P/Q interleaving BEFORE
    // any spacing projection; never hide mis-ordered roots behind sorting.
    let scale_p = f1.iter().map(|v| v.abs()).sum::<f64>().max(1.0);
    let scale_q = f2.iter().map(|v| v.abs()).sum::<f64>().max(1.0);
    let mut omega = [0.0; LPC_ORDER];
    for k in 0..HALF_ORDER {
        let p_w = p_roots[k];
        let q_w = q_roots[k];
        let p_res = eval_chebyshev(f1, p_w.cos()).abs();
        let q_res = eval_chebyshev(f2, q_w.cos()).abs();
        if !p_res.is_finite()
            || !q_res.is_finite()
            || p_res > 1e-9 * scale_p
            || q_res > 1e-9 * scale_q
        {
            return Err("raw LSP root failed Chebyshev residual accuracy check");
        }
        omega[2 * k] = p_w;
        omega[2 * k + 1] = q_w;
    }

    let lsp = LspFreqs { omega };
    validate_lsp(&lsp)?;
    Ok(lsp)
}

/// Converts strictly minimum-phase LPC coefficients to interleaved LSP frequencies
/// using independent P/Q Chebyshev root isolation, raw interleaving/residual validation,
/// and exact IEEE 754 spacing constraint projection.
#[allow(dead_code)]
pub(crate) fn lpc_to_lsp(lpc: &LpcCoeffs, min_spacing: f64) -> Result<LspFreqs, &'static str> {
    validate_min_spacing(min_spacing)?;
    let mut lsp = lpc_to_raw_lsp(lpc)?;
    constrain_lsp(&mut lsp, min_spacing)?;
    Ok(lsp)
}

fn raw_lsp_to_lpc_coeffs(lsp: &LspFreqs) -> [f64; LPC_ORDER] {
    let mut p_poly = [0.0; LPC_ORDER + 1];
    let mut q_poly = [0.0; LPC_ORDER + 1];
    p_poly[0] = 1.0;
    q_poly[0] = 1.0;

    let mut deg = 0usize;
    for pair in 0..HALF_ORDER {
        let cp = -2.0 * lsp.omega[2 * pair].cos();
        let cq = -2.0 * lsp.omega[2 * pair + 1].cos();
        for k in (2..=deg + 2).rev() {
            p_poly[k] += cp * p_poly[k - 1] + p_poly[k - 2];
            q_poly[k] += cq * q_poly[k - 1] + q_poly[k - 2];
        }
        p_poly[1] += cp * p_poly[0];
        q_poly[1] += cq * q_poly[0];
        deg += 2;
    }

    // Multiply P' by (1 + z^-1), Q' by (1 - z^-1), and average.
    let mut a = [0.0; LPC_ORDER];
    for k in 1..=LPC_ORDER {
        let pk = p_poly[k] + p_poly[k - 1];
        let qk = q_poly[k] - q_poly[k - 1];
        a[k - 1] = 0.5 * (pk + qk);
    }
    a
}

fn is_well_conditioned_lpc(a: &[f64; LPC_ORDER], max_k_limit: f64) -> bool {
    let Some(max_k) = max_reflection_magnitude(a) else {
        return false;
    };
    if max_k >= max_k_limit {
        return false;
    }
    let l1 = a.iter().map(|v| v.abs()).sum::<f64>();
    l1.is_finite() && l1 < MAX_DIRECT_FORM_L1
}

/// Verifies that the direct-form all-pole unit-impulse response stays strictly finite,
/// bounded below `max_peak`, and decays to `<= max_tail_ratio * peak` by samples 384..512
/// (zero heap allocation).
fn impulse_response_bounded(a: &[f64; LPC_ORDER], max_peak: f64, max_tail_ratio: f64) -> bool {
    let mut history = [0.0; LPC_ORDER];
    let mut peak = 0.0_f64;
    let mut tail_peak = 0.0_f64;
    for n in 0usize..512 {
        let mut y = if n == 0 { 1.0 } else { 0.0 };
        for (k, &ak) in a.iter().enumerate() {
            y -= ak * history[k];
        }
        if !y.is_finite() || y.abs() > max_peak {
            return false;
        }
        peak = peak.max(y.abs());
        if n >= 384 {
            tail_peak = tail_peak.max(y.abs());
        }
        history.copy_within(0..LPC_ORDER - 1, 1);
        history[0] = y;
    }
    peak > 0.0 && tail_peak < max_tail_ratio * peak
}

/// Evaluates `ln(|A(e^{jw})|^2)` directly from LSP cosines without polynomial expansion.
#[inline]
fn eval_log_lsp_mag_sq(cos_p: &[f64; HALF_ORDER], cos_q: &[f64; HALF_ORDER], omega: f64) -> f64 {
    let cos_w = omega.cos();
    let half = 0.5 * omega;
    let (sin_half, cos_half) = half.sin_cos();
    let mut p = cos_half;
    let mut q = sin_half;
    for pair in 0..HALF_ORDER {
        p *= 2.0 * (cos_w - cos_p[pair]);
        q *= 2.0 * (cos_w - cos_q[pair]);
    }
    // Each factor is bounded by four and each product has only 14 factors.
    // Use log-domain accumulation if both terms approach underflow.
    let magnitude_sq = p * p + q * q;
    if magnitude_sq.is_normal() {
        return magnitude_sq.ln();
    }
    let mut log_p = cos_half.abs().ln();
    let mut log_q = sin_half.abs().ln();
    for pair in 0..HALF_ORDER {
        log_p += (2.0 * (cos_w - cos_p[pair])).abs().ln();
        log_q += (2.0 * (cos_w - cos_q[pair])).abs().ln();
    }
    let m = log_p.max(log_q);
    let p_rel = (log_p - m).exp();
    let q_rel = (log_q - m).exp();
    2.0 * m + (p_rel * p_rel + q_rel * q_rel).ln()
}

/// Reconstructs a guaranteed Schur-stable, bounded-gain order-28 LPC polynomial from
/// a log power spectrum sampled at `WARP_SPEC_BINS` midpoint frequencies on `(0, pi)`
/// via dynamic-range capping (60 dB), cosine Wiener-Khinchin autocorrelation, and
/// reflection-clamped Levinson-Durbin (zero heap allocations, no FFT).
fn solve_conditioned_lpc_from_log_spectrum(
    log_power: &[f64; WARP_SPEC_BINS],
    gamma: f64,
) -> [f64; LPC_ORDER] {
    let mut max_log_s = f64::NEG_INFINITY;
    for &ls in log_power {
        if ls.is_finite() && ls > max_log_s {
            max_log_s = ls;
        }
    }
    if !max_log_s.is_finite() {
        return [0.0; LPC_ORDER];
    }

    let mut autocorr = [0.0; LPC_ORDER + 1];
    for (&ls, &cos_w) in log_power.iter().zip(&WARP_COSINES) {
        let clamped_rel = if ls.is_finite() {
            (ls - max_log_s).max(-MAX_WARP_LOG_DYNAMIC_RANGE)
        } else {
            -MAX_WARP_LOG_DYNAMIC_RANGE
        };
        let power = clamped_rel.exp();
        let two_cos_w = 2.0 * cos_w;

        let mut c_prev2 = 1.0;
        let mut c_prev1 = cos_w;
        autocorr[0] += power;
        autocorr[1] += power * cos_w;
        for lag in autocorr.iter_mut().skip(2) {
            let c_curr = two_cos_w * c_prev1 - c_prev2;
            *lag += power * c_curr;
            c_prev2 = c_prev1;
            c_prev1 = c_curr;
        }
    }

    let inv_bins = 1.0 / WARP_SPEC_BINS as f64;
    for lag in &mut autocorr {
        *lag *= inv_bins;
    }
    autocorr[0] *= 1.0 + WHITE_NOISE_FLOOR;

    let mut ld_prev = [0.0; LPC_ORDER];
    let (mut a, _, _) =
        levinson_durbin_from_autocorr(&autocorr, &mut ld_prev, MAX_CONDITIONED_REFLECTION_COEFF);
    apply_bandwidth_expansion(&mut a, gamma);
    a
}

fn reconstruct_conditioned_lpc_from_lsp(lsp: &LspFreqs, gamma: f64) -> [f64; LPC_ORDER] {
    let mut cos_p = [0.0; HALF_ORDER];
    let mut cos_q = [0.0; HALF_ORDER];
    for pair in 0..HALF_ORDER {
        cos_p[pair] = lsp.omega[2 * pair].cos();
        cos_q[pair] = lsp.omega[2 * pair + 1].cos();
    }

    let mut log_power = [0.0; WARP_SPEC_BINS];
    let step = PI / WARP_SPEC_BINS as f64;
    for (m, slot) in log_power.iter_mut().enumerate() {
        let w = (m as f64 + 0.5) * step;
        *slot = -eval_log_lsp_mag_sq(&cos_p, &cos_q, w);
    }
    solve_conditioned_lpc_from_log_spectrum(&log_power, gamma)
}

/// Reconstructs strictly minimum-phase LPC coefficients `A(z) = 0.5 * (P(z) + Q(z))`
/// from valid strictly ordered LSP frequencies.
///
/// Well-conditioned filters return the exact direct-form expansion. Severely clustered
/// order-28 LSP vectors whose direct-form expansion suffers numerical cancellation are
/// conditioned via controlled damping or cancellation-free log-spectral reconstruction
/// so every accepted filter is guaranteed Schur-stable with bounded impulse response.
#[allow(dead_code)]
pub(crate) fn lsp_to_lpc(lsp: &LspFreqs) -> Result<LpcCoeffs, &'static str> {
    validate_lsp(lsp)?;
    let raw_a = raw_lsp_to_lpc_coeffs(lsp);
    if is_well_conditioned_lpc(&raw_a, MAX_REFLECTION_COEFF)
        && impulse_response_bounded(&raw_a, MAX_CONDITIONED_IMPULSE_PEAK, 0.75)
    {
        return Ok(LpcCoeffs {
            a: raw_a,
            gain: 1.0,
            prediction_error_ratio: 1.0,
        });
    }

    // Attempt mild radial bandwidth expansion if direct-form conditioning is borderline.
    for &gamma in &[0.998, 0.995, 0.99, 0.98, 0.96, 0.92] {
        let mut damped = raw_a;
        apply_bandwidth_expansion(&mut damped, gamma);
        if is_well_conditioned_lpc(&damped, MAX_CONDITIONED_REFLECTION_COEFF)
            && impulse_response_bounded(&damped, MAX_CONDITIONED_IMPULSE_PEAK, 0.10)
        {
            return Ok(LpcCoeffs {
                a: damped,
                gain: 1.0,
                prediction_error_ratio: 1.0,
            });
        }
    }

    // Severe order-28 cluster: reconstruct from the cancellation-free log LSP spectrum
    // and apply progressive bandwidth expansion until both Schur reflection bounds and
    // bounded, decaying unit-impulse response hold on the final rounded coefficients.
    let base_a = reconstruct_conditioned_lpc_from_lsp(lsp, 1.0);
    let mut gamma = 0.992_f64;
    for step in 0usize..24 {
        let mut candidate = base_a;
        apply_bandwidth_expansion(&mut candidate, gamma);
        if is_well_conditioned_lpc(&candidate, MAX_CONDITIONED_REFLECTION_COEFF)
            && impulse_response_bounded(&candidate, MAX_CONDITIONED_IMPULSE_PEAK, 0.10)
        {
            return Ok(LpcCoeffs {
                a: candidate,
                gain: 1.0,
                prediction_error_ratio: 1.0,
            });
        }
        gamma *= if step < 4 { 0.992 } else { 0.92 };
    }

    Err("failed to condition order-28 LPC polynomial within stability and gain bounds")
}

/// Enforces minimum spacing constraints on strictly ordered, in-domain `(0, pi)` LSP
/// frequencies (`margin <= omega[0]`, `omega[i+1] - omega[i] >= min_spacing`,
/// `omega[P-1] <= pi - margin` with `margin = min_spacing`).
///
/// Rejects non-finite, out-of-range, reversed, or duplicate frequencies fail-fast.
/// Use `project_nondecreasing_lsp` when projecting packed/equal non-decreasing vectors.
/// Preserves bitwise identity when all postconditions already hold.
#[allow(dead_code)]
pub(crate) fn constrain_lsp(lsp: &mut LspFreqs, min_spacing: f64) -> Result<(), &'static str> {
    validate_min_spacing(min_spacing)?;
    validate_lsp(lsp)?;
    project_lsp_inner(lsp, min_spacing)
}

/// Projects non-decreasing, in-domain `(0, pi)` LSP frequencies (including equal/packed
/// vectors) onto the strictly monotonic, minimum-spaced polytope via exact L2-optimal
/// Pool Adjacent Violators plus outward-safe IEEE 754 rounding.
///
/// Fails fast on non-finite, out-of-range, reversed, or invalid-spacing inputs.
/// Preserves bitwise identity when all postconditions already hold.
#[allow(dead_code)]
pub(crate) fn project_nondecreasing_lsp(
    lsp: &mut LspFreqs,
    min_spacing: f64,
) -> Result<(), &'static str> {
    validate_min_spacing(min_spacing)?;
    validate_non_decreasing_lsp_domain(lsp)?;
    project_lsp_inner(lsp, min_spacing)
}

fn project_lsp_inner(lsp: &mut LspFreqs, min_spacing: f64) -> Result<(), &'static str> {
    let delta = min_spacing;
    let margin = min_spacing;
    let max_last = PI - margin;

    // Fast path: preserve bitwise identity when all IEEE 754 constraints already hold.
    let mut already_valid = lsp.omega[0] >= margin && lsp.omega[LPC_ORDER - 1] <= max_last;
    if already_valid {
        for i in 1..LPC_ORDER {
            if lsp.omega[i] - lsp.omega[i - 1] < delta {
                already_valid = false;
                break;
            }
        }
    }
    if already_valid {
        return Ok(());
    }

    let upper = PI - margin - (LPC_ORDER - 1) as f64 * delta;

    // PAVA on shifted coordinates z[i] = omega[i] - i * delta.
    let mut block_avg = [0.0; LPC_ORDER];
    let mut block_len = [0usize; LPC_ORDER];
    let mut num_blocks = 0usize;

    for (i, &w) in lsp.omega.iter().enumerate() {
        let mut avg = w - i as f64 * delta;
        let mut len = 1usize;
        while num_blocks > 0 && block_avg[num_blocks - 1] > avg {
            num_blocks -= 1;
            let prev_len = block_len[num_blocks];
            avg = (block_avg[num_blocks] * prev_len as f64 + avg * len as f64)
                / (prev_len + len) as f64;
            len += prev_len;
        }
        block_avg[num_blocks] = avg;
        block_len[num_blocks] = len;
        num_blocks += 1;
    }

    let mut idx = 0usize;
    for b in 0..num_blocks {
        let z = block_avg[b].clamp(margin, upper);
        for _ in 0..block_len[b] {
            lsp.omega[idx] = z + idx as f64 * delta;
            idx += 1;
        }
    }

    // Outward-safe IEEE 754 forward and backward passes guarantee exact postconditions:
    // omega[0] >= margin, omega[i] - omega[i-1] >= delta, and omega[P-1] <= pi - margin.
    if lsp.omega[0] < margin {
        lsp.omega[0] = margin;
    }
    for i in 1..LPC_ORDER {
        let prev = lsp.omega[i - 1];
        if lsp.omega[i] - prev < delta {
            let mut candidate = prev + delta;
            while candidate - prev < delta {
                candidate = candidate.next_up();
            }
            lsp.omega[i] = candidate;
        }
    }
    if lsp.omega[LPC_ORDER - 1] > max_last {
        lsp.omega[LPC_ORDER - 1] = max_last;
        for i in (0..(LPC_ORDER - 1)).rev() {
            let next = lsp.omega[i + 1];
            if next - lsp.omega[i] < delta {
                let mut candidate = next - delta;
                while next - candidate < delta {
                    candidate = candidate.next_down();
                }
                lsp.omega[i] = candidate;
            }
        }
    }

    // Postcondition verification.
    if lsp.omega[0] < margin || lsp.omega[LPC_ORDER - 1] > max_last {
        return Err("LSP projection violated boundary margin postcondition");
    }
    for i in 1..LPC_ORDER {
        if lsp.omega[i] - lsp.omega[i - 1] < delta || lsp.omega[i] <= lsp.omega[i - 1] {
            return Err("LSP projection violated minimum spacing postcondition");
        }
    }
    Ok(())
}

/// Linearly interpolates between two valid LSP vectors with `alpha` clamped to `[0.0, 1.0]`
/// and enforces strict ordering and minimum spacing. Fails fast on invalid inputs.
#[allow(dead_code)]
pub(crate) fn interpolate_lsp(
    a: &LspFreqs,
    b: &LspFreqs,
    alpha: f64,
    min_spacing: f64,
) -> Result<LspFreqs, &'static str> {
    validate_lsp(a)?;
    validate_lsp(b)?;
    validate_min_spacing(min_spacing)?;
    if !alpha.is_finite() {
        return Err("interpolation alpha must be finite");
    }
    let t = alpha.clamp(0.0, 1.0);
    let one_minus_t = 1.0 - t;
    let mut out = LspFreqs {
        omega: [0.0; LPC_ORDER],
    };
    for i in 0..LPC_ORDER {
        out.omega[i] = one_minus_t * a.omega[i] + t * b.omega[i];
    }
    constrain_lsp(&mut out, min_spacing)?;
    Ok(out)
}

/// Evaluates the exact inverse of the C^1 linear-to-Mobius warping curve `[0, pi] -> [0, pi]`.
#[inline]
fn inverse_warp_rad(omega_out: f64, formant_ratio: f64, u_knee: f64) -> f64 {
    let y = (omega_out / PI).clamp(0.0, 1.0);
    let y_knee = formant_ratio * u_knee;
    let u = if y <= y_knee {
        y / formant_ratio
    } else {
        let du = 1.0 - u_knee;
        let dy = 1.0 - y_knee;
        let slope = formant_ratio * (du / dy);
        let h = ((y - y_knee) / dy).clamp(0.0, 1.0);
        let t = h / (h + slope * (1.0 - h));
        u_knee + du * t
    };
    (u * PI).clamp(1e-9, PI - 1e-9)
}

/// Smooth, strictly monotonic vocal-tract formant warping at the 24 kHz default rate.
///
/// Tracks exact linear scaling `omega' = formant_ratio * omega` across `0..4.5 kHz`,
/// then transitions C^1-smoothly via a Mobius curve into Nyquist. Warping is evaluated
/// on the cancellation-free log LSP spectral envelope and re-fitted via conditioned
/// Levinson-Durbin so flat spectra stay flat and extreme ratios (`0.5`, `2.0`) avoid
/// spurious DC/Nyquist gain explosions.
#[allow(dead_code)]
pub(crate) fn warp_formant_lsp(
    lsp: &LspFreqs,
    formant_ratio: f64,
    min_spacing: f64,
) -> Result<LspFreqs, &'static str> {
    warp_formant_lsp_at_rate(lsp, formant_ratio, min_spacing, 24_000.0)
}

/// Rate-aware smooth formant warping supporting `22_050.0` Hz and `24_000.0` Hz
/// with a physical 4.5 kHz linear formant-warping knee.
#[allow(dead_code)]
pub(crate) fn warp_formant_lsp_at_rate(
    lsp: &LspFreqs,
    formant_ratio: f64,
    min_spacing: f64,
    low_sample_rate: f64,
) -> Result<LspFreqs, &'static str> {
    if !formant_ratio.is_finite() || !(0.5..=2.0).contains(&formant_ratio) {
        return Err("formant_ratio must be finite and within [0.5, 2.0]");
    }
    validate_min_spacing(min_spacing)?;
    let u_knee = warp_linear_knee_norm(low_sample_rate)?;
    validate_lsp(lsp)?;

    // Exact identity fast path preserves bitwise equality on valid constrained inputs.
    if (formant_ratio - 1.0).abs() < 1e-12 {
        let mut out = *lsp;
        constrain_lsp(&mut out, min_spacing)?;
        return Ok(out);
    }

    let mut cos_p = [0.0; HALF_ORDER];
    let mut cos_q = [0.0; HALF_ORDER];
    for pair in 0..HALF_ORDER {
        cos_p[pair] = lsp.omega[2 * pair].cos();
        cos_q[pair] = lsp.omega[2 * pair + 1].cos();
    }

    let mut log_power = [0.0; WARP_SPEC_BINS];
    let step = PI / WARP_SPEC_BINS as f64;
    for (m, slot) in log_power.iter_mut().enumerate() {
        let w_out = (m as f64 + 0.5) * step;
        let w_in = inverse_warp_rad(w_out, formant_ratio, u_knee);
        *slot = -eval_log_lsp_mag_sq(&cos_p, &cos_q, w_in);
    }

    // Mild ratio-proportional damping (0.998 at +/-4 st, 0.994 at 0.5x/2.0x) keeps
    // extreme warps well-damped without shifting formant peak frequencies.
    let ratio_octaves = (formant_ratio.ln().abs() / LN_2).clamp(0.0, 1.0);
    let gamma = 1.0 - 0.006 * ratio_octaves;
    let warped_a = solve_conditioned_lpc_from_log_spectrum(&log_power, gamma);
    let warped_lpc = LpcCoeffs {
        a: warped_a,
        gain: 1.0,
        prediction_error_ratio: 1.0,
    };
    lpc_to_lsp(&warped_lpc, min_spacing)
}

/// Time-varying all-zero inverse filter `e[n] = x[n] + sum_{k=1}^P a_k[n] x[n-k]`.
///
/// Non-finite input samples or coefficients reset the delay line cleanly and return
/// `0.0` so a single `NaN`/`Inf` never poisons subsequent samples.
#[allow(dead_code)]
pub(crate) struct InverseFilter {
    history: [f64; LPC_ORDER],
    non_finite_resets: u64,
}

#[allow(dead_code)]
impl InverseFilter {
    pub(crate) const fn new() -> Self {
        Self {
            history: [0.0; LPC_ORDER],
            non_finite_resets: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.history.fill(0.0);
        self.non_finite_resets = 0;
    }

    /// Number of samples where non-finite input or coefficients triggered a clean reset.
    pub(crate) fn non_finite_resets(&self) -> u64 {
        self.non_finite_resets
    }

    #[inline]
    pub(crate) fn process_sample(&mut self, x: f64, coeffs: &LpcCoeffs) -> f64 {
        if !x.is_finite() {
            self.history.fill(0.0);
            self.non_finite_resets += 1;
            return 0.0;
        }
        let mut e = x;
        for (k, &ak) in coeffs.a.iter().enumerate() {
            e += ak * self.history[k];
        }
        if !e.is_finite() {
            self.history.fill(0.0);
            self.non_finite_resets += 1;
            return 0.0;
        }
        self.history.copy_within(0..LPC_ORDER - 1, 1);
        self.history[0] = if x.abs() < SUBNORMAL_FLUSH { 0.0 } else { x };
        e
    }
}

/// Time-varying all-pole vocal-tract synthesis filter
/// `y[n] = e[n] - sum_{k=1}^P a'_k[n] y[n-k]` with an emergency stability guard.
#[allow(dead_code)]
pub(crate) struct SynthesisFilter {
    history: [f64; LPC_ORDER],
    guard_triggers: u64,
}

#[allow(dead_code)]
impl SynthesisFilter {
    pub(crate) const fn new() -> Self {
        Self {
            history: [0.0; LPC_ORDER],
            guard_triggers: 0,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.history.fill(0.0);
        self.guard_triggers = 0;
    }

    /// Number of samples where the emergency stability guard intervened.
    pub(crate) fn guard_triggers(&self) -> u64 {
        self.guard_triggers
    }

    #[inline]
    pub(crate) fn process_sample(&mut self, e: f64, coeffs: &LpcCoeffs) -> f64 {
        if !e.is_finite() {
            self.history.fill(0.0);
            self.guard_triggers += 1;
            return 0.0;
        }
        let mut y = e;
        for (k, &ak) in coeffs.a.iter().enumerate() {
            y -= ak * self.history[k];
        }
        if !y.is_finite() {
            self.history.fill(0.0);
            self.guard_triggers += 1;
            return 0.0;
        }
        if y.abs() > SYNTHESIS_SAFETY_CEILING {
            self.history.fill(0.0);
            self.guard_triggers += 1;
            return 0.0;
        }
        self.history.copy_within(0..LPC_ORDER - 1, 1);
        self.history[0] = if y.abs() < SUBNORMAL_FLUSH { 0.0 } else { y };
        y
    }
}

/// Slew-rate-limited LSP interpolator for stable per-sample or per-subframe
/// coefficient transitions in time-varying synthesis filters.
#[allow(dead_code)]
pub(crate) struct LspSmoother {
    current: LspFreqs,
    start: LspFreqs,
    target: LspFreqs,
    ramp_samples: usize,
    elapsed: usize,
    max_slew_per_sample: f64,
    min_spacing: f64,
}

#[allow(dead_code)]
impl LspSmoother {
    pub(crate) fn new(max_slew_per_sample: f64, min_spacing: f64) -> Result<Self, &'static str> {
        if !max_slew_per_sample.is_finite() || max_slew_per_sample <= 0.0 {
            return Err("max_slew_per_sample must be finite and positive");
        }
        validate_min_spacing(min_spacing)?;
        let initial = LspFreqs::uniform();
        Ok(Self {
            current: initial,
            start: initial,
            target: initial,
            ramp_samples: 1,
            elapsed: 1,
            max_slew_per_sample,
            min_spacing,
        })
    }

    pub(crate) fn reset_to_initial(&mut self) {
        self.hold(LspFreqs::uniform());
    }

    fn hold(&mut self, initial: LspFreqs) {
        self.current = initial;
        self.start = initial;
        self.target = initial;
        self.ramp_samples = 1;
        self.elapsed = 1;
    }

    pub(crate) fn reset(&mut self, mut initial: LspFreqs) -> Result<(), &'static str> {
        validate_lsp(&initial)?;
        constrain_lsp(&mut initial, self.min_spacing)?;
        self.hold(initial);
        Ok(())
    }

    pub(crate) fn set_target(
        &mut self,
        mut target: LspFreqs,
        ramp_samples: usize,
    ) -> Result<(), &'static str> {
        validate_lsp(&target)?;
        constrain_lsp(&mut target, self.min_spacing)?;
        self.start = self.current;
        self.target = target;
        self.ramp_samples = ramp_samples.max(1);
        self.elapsed = 0;
        Ok(())
    }

    pub(crate) fn current(&self) -> LspFreqs {
        self.current
    }

    /// Advances by `steps` samples (typically 1 for per-sample or 16-32 for subframe),
    /// clamping each LSP's change to `max_slew_per_sample * steps`.
    pub(crate) fn advance(&mut self, steps: usize) -> LspFreqs {
        if steps == 0 {
            return self.current;
        }
        self.elapsed = self.elapsed.saturating_add(steps).min(self.ramp_samples);
        let alpha = self.elapsed as f64 / self.ramp_samples as f64;
        let max_delta = self.max_slew_per_sample * steps as f64;

        let mut candidate = self.current;
        for i in 0..LPC_ORDER {
            let desired = (1.0 - alpha) * self.start.omega[i] + alpha * self.target.omega[i];
            let step = (desired - self.current.omega[i]).clamp(-max_delta, max_delta);
            candidate.omega[i] += step;
        }
        if project_nondecreasing_lsp(&mut candidate, self.min_spacing).is_ok() {
            self.current = candidate;
        } else {
            self.hold(self.current);
        }
        self.current
    }

    /// Advances one sample and returns the smoothed LSP vector.
    pub(crate) fn next_lsp(&mut self) -> LspFreqs {
        self.advance(1)
    }

    /// Advances one sample and converts the smoothed LSP vector to conditioned LPC coefficients.
    #[cfg(test)]
    fn next_lpc(&mut self) -> Result<LpcCoeffs, &'static str> {
        lsp_to_lpc(&self.advance(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn smoother_discards_unprojectable_update_and_accepts_next_target() {
        let mut smoother = LspSmoother::new(0.01, DEFAULT_MIN_LSP_SPACING).unwrap();
        let previous = smoother.current();
        let mut next = previous;
        next.omega[0] += 0.01;
        smoother.set_target(next, 32).unwrap();
        smoother.target.omega[0] = f64::NAN;

        assert_eq!(smoother.advance(32), previous);
        assert_eq!(smoother.advance(32), previous);
        smoother.set_target(next, 32).unwrap();
        assert_eq!(smoother.advance(32), next);
    }

    const TEST_SR: f64 = 24_000.0;
    const TEST_SR_22K: f64 = 22_050.0;

    /// Builds an exact all-pole LPC polynomial from `(frequency_hz, bandwidth_hz)` formant pairs.
    fn formant_all_pole_lpc(sample_rate: f64, formants: &[(f64, f64)]) -> LpcCoeffs {
        assert!(formants.len() * 2 <= LPC_ORDER);
        let mut poly = [0.0; LPC_ORDER + 1];
        poly[0] = 1.0;
        let mut deg = 0usize;

        for &(freq_hz, bw_hz) in formants {
            let r = (-PI * bw_hz / sample_rate).exp();
            let omega = 2.0 * PI * freq_hz / sample_rate;
            let c1 = -2.0 * r * omega.cos();
            let c2 = r * r;
            for k in (2..=deg + 2).rev() {
                poly[k] += c1 * poly[k - 1] + c2 * poly[k - 2];
            }
            poly[1] += c1 * poly[0];
            deg += 2;
        }

        let mut a = [0.0; LPC_ORDER];
        a.copy_from_slice(&poly[1..=LPC_ORDER]);
        LpcCoeffs {
            a,
            gain: 1.0,
            prediction_error_ratio: 1.0,
        }
    }

    /// Evaluates `|1 / A(e^{j*2*pi*f/fs})|^2` directly in time/frequency without FFT.
    fn all_pole_mag_sq(lpc: &LpcCoeffs, freq_hz: f64, sample_rate: f64) -> f64 {
        let omega = 2.0 * PI * freq_hz / sample_rate;
        let mut re = 1.0;
        let mut im = 0.0;
        for (i, &ak) in lpc.a.iter().enumerate() {
            let angle = (i + 1) as f64 * omega;
            re += ak * angle.cos();
            im -= ak * angle.sin();
        }
        1.0 / (re * re + im * im).max(1e-30)
    }

    /// Finds the strongest spectral peak frequency of `1 / A(e^{jw})` within `[lo_hz, hi_hz]`.
    fn find_spectral_peak_hz(lpc: &LpcCoeffs, lo_hz: f64, hi_hz: f64, sample_rate: f64) -> f64 {
        let steps = 4000;
        let mut best_f = lo_hz;
        let mut best_mag = -1.0;
        for i in 0..=steps {
            let f = lo_hz + (hi_hz - lo_hz) * (i as f64 / steps as f64);
            let m = all_pole_mag_sq(lpc, f, sample_rate);
            if m > best_mag {
                best_mag = m;
                best_f = f;
            }
        }
        best_f
    }

    /// Mean-removed log-spectral distortion (dB RMSE) between two all-pole filters over `[lo_hz, hi_hz]`.
    fn log_spectral_distortion_db(
        est: &LpcCoeffs,
        reference: &LpcCoeffs,
        lo_hz: f64,
        hi_hz: f64,
        sample_rate: f64,
    ) -> f64 {
        let bins = 256;
        let mut diffs = [0.0; 256];
        let mut mean = 0.0;
        for (i, slot) in diffs.iter_mut().enumerate() {
            let f = lo_hz + (hi_hz - lo_hz) * (i as f64 / (bins - 1) as f64);
            let d = 10.0 * all_pole_mag_sq(est, f, sample_rate).log10()
                - 10.0 * all_pole_mag_sq(reference, f, sample_rate).log10();
            *slot = d;
            mean += d;
        }
        mean /= bins as f64;
        let mse = diffs.iter().map(|&d| (d - mean) * (d - mean)).sum::<f64>() / bins as f64;
        mse.sqrt()
    }

    /// Synthesizes a pulse-train-excited vowel through an all-pole filter.
    fn synthesize_vowel(
        formants: &[(f64, f64)],
        f0_hz: f64,
        sample_rate: f64,
        len: usize,
    ) -> Vec<f64> {
        let lpc = formant_all_pole_lpc(sample_rate, formants);
        let mut synth = SynthesisFilter::new();
        let period = sample_rate / f0_hz;
        let mut phase = 0.0;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            let exc = if phase >= period {
                phase -= period;
                1.0
            } else {
                0.0
            };
            phase += 1.0;
            out.push(synth.process_sample(exc, &lpc));
        }
        out
    }

    fn vowel_formants(vowel: char) -> [(f64, f64); 4] {
        match vowel {
            'a' => [
                (730.0, 80.0),
                (1090.0, 95.0),
                (2440.0, 130.0),
                (3400.0, 180.0),
            ],
            'i' => [
                (270.0, 60.0),
                (2290.0, 110.0),
                (3010.0, 140.0),
                (3700.0, 180.0),
            ],
            'u' => [
                (300.0, 65.0),
                (870.0, 85.0),
                (2240.0, 130.0),
                (3300.0, 180.0),
            ],
            'e' => [
                (530.0, 75.0),
                (1840.0, 100.0),
                (2480.0, 130.0),
                (3500.0, 180.0),
            ],
            'o' => [
                (570.0, 75.0),
                (840.0, 85.0),
                (2410.0, 130.0),
                (3350.0, 180.0),
            ],
            _ => unreachable!(),
        }
    }

    /// Asserts exact IEEE 754 postconditions of `constrain_lsp` with zero tolerance.
    fn assert_exact_lsp_postconditions(lsp: &LspFreqs, min_spacing: f64) {
        assert!(
            lsp.omega[0] >= min_spacing,
            "omega[0]={} < margin={min_spacing}",
            lsp.omega[0]
        );
        assert!(
            lsp.omega[LPC_ORDER - 1] <= PI - min_spacing,
            "omega[last]={} > pi - margin={}",
            lsp.omega[LPC_ORDER - 1],
            PI - min_spacing
        );
        for i in 1..LPC_ORDER {
            let diff = lsp.omega[i] - lsp.omega[i - 1];
            assert!(
                lsp.omega[i] > lsp.omega[i - 1] && diff >= min_spacing,
                "postcondition violated at i={i}: diff={diff:e} < min_spacing={min_spacing:e}"
            );
        }
    }

    /// Builds a reduced symmetric Chebyshev coefficient vector `f[0..=HALF_ORDER]`
    /// directly in the Chebyshev `T_j(x)` basis from `HALF_ORDER` roots in `(0, pi)`,
    /// avoiding monomial-basis Wilkinson conditioning loss on tight root clusters.
    fn chebyshev_from_roots(roots: &[f64; HALF_ORDER]) -> [f64; HALF_ORDER + 1] {
        // Represent P(x) = sum_{j=0}^deg b[j] T_j(x) (un-halved b[0]) and multiply
        // iteratively by 2 * (x - cos(w)) using 2*x*T_0 = 2*T_1, 2*x*T_j = T_{j+1} + T_{j-1}.
        let mut cur = [0.0; HALF_ORDER + 1];
        cur[0] = 1.0;
        for (deg, &w) in roots.iter().enumerate() {
            let xr = w.cos();
            let mut next = [0.0; HALF_ORDER + 1];
            next[0] = -2.0 * xr * cur[0] + if deg >= 1 { cur[1] } else { 0.0 };
            for j in 1..=deg {
                let lo_term = if j == 1 { 2.0 * cur[0] } else { cur[j - 1] };
                let hi_term = if j < deg { cur[j + 1] } else { 0.0 };
                next[j] = lo_term - 2.0 * xr * cur[j] + hi_term;
            }
            next[deg + 1] = if deg == 0 { 2.0 * cur[0] } else { cur[deg] };
            cur = next;
        }
        // Convert to descending storage `f` where `C(x) = 0.5*f[M] + sum_{k=0}^{M-1} f[k] T_{M-k}(x)`.
        let mut f = [0.0; HALF_ORDER + 1];
        for j in 1..=HALF_ORDER {
            f[HALF_ORDER - j] = cur[j];
        }
        f[HALF_ORDER] = 2.0 * cur[0];
        f
    }

    #[test]
    fn lpc_lsp_round_trip_identity_vowels_and_high_resonance() {
        let mut cases: Vec<(&str, LpcCoeffs, f64)> = vec![
            ("identity", LpcCoeffs::identity(), DEFAULT_MIN_LSP_SPACING),
            (
                "vowel_a",
                formant_all_pole_lpc(TEST_SR, &vowel_formants('a')),
                MIN_ALLOWED_LSP_SPACING,
            ),
            (
                "vowel_i",
                formant_all_pole_lpc(TEST_SR, &vowel_formants('i')),
                MIN_ALLOWED_LSP_SPACING,
            ),
            (
                "vowel_u",
                formant_all_pole_lpc(TEST_SR, &vowel_formants('u')),
                MIN_ALLOWED_LSP_SPACING,
            ),
            (
                "vowel_e",
                formant_all_pole_lpc(TEST_SR, &vowel_formants('e')),
                MIN_ALLOWED_LSP_SPACING,
            ),
            (
                "vowel_o",
                formant_all_pole_lpc(TEST_SR, &vowel_formants('o')),
                MIN_ALLOWED_LSP_SPACING,
            ),
            // High-resonance sharp pole pairs (bandwidth down to 20 Hz, r ~ 0.9974)
            // plus closely spaced pair (1400 Hz & 1600 Hz).
            (
                "high_resonance_pairs",
                formant_all_pole_lpc(
                    TEST_SR,
                    &[
                        (500.0, 25.0),
                        (1400.0, 20.0),
                        (1600.0, 20.0),
                        (3200.0, 25.0),
                    ],
                ),
                MIN_ALLOWED_LSP_SPACING,
            ),
        ];

        let vowel_sig = synthesize_vowel(&vowel_formants('a'), 140.0, TEST_SR, 1200);
        let mut analyzer = LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, 0.996).unwrap();
        let analyzed = analyzer.analyze(&vowel_sig[600..1200]);
        cases.push(("analyzed_vowel_a", analyzed, MIN_ALLOWED_LSP_SPACING));

        for (name, lpc, min_spacing) in cases {
            let lsp = lpc_to_lsp(&lpc, min_spacing).unwrap_or_else(|e| {
                panic!("lpc_to_lsp failed on {name}: {e}");
            });
            assert_exact_lsp_postconditions(&lsp, min_spacing);

            let reconstructed = lsp_to_lpc(&lsp).unwrap();
            let max_err = lpc
                .a
                .iter()
                .zip(&reconstructed.a)
                .map(|(x, y)| (x - y).abs())
                .fold(0.0_f64, f64::max);
            assert!(
                max_err < 1e-8,
                "{name}: LPC->LSP->LPC max error {max_err:e} >= 1e-8"
            );
        }

        // Identity LSP must equal LspFreqs::uniform() to machine precision.
        let id_lsp = lpc_to_lsp(&LpcCoeffs::identity(), DEFAULT_MIN_LSP_SPACING).unwrap();
        let uniform = LspFreqs::uniform();
        for i in 0..LPC_ORDER {
            assert!(
                (id_lsp.omega[i] - uniform.omega[i]).abs() < 1e-12,
                "identity LSP[{i}] mismatch"
            );
        }
    }

    #[test]
    fn root_search_handles_subgrid_same_poly_pairs_exact_grid_zeros_and_pq_ownership() {
        let cell = PI / 512.0;

        // 1. Direct Chebyshev-basis root isolation with:
        //    - two same-polynomial roots separated by 1e-3 rad (6x tighter than PI/512),
        //    - a near-grid root at w = 256 * (PI / 512) (rounded grid cosine residual ~3.8e-12),
        //    - adjacent roots right before and right after that near-grid root.
        let mut tight_p = [0.0; HALF_ORDER];
        for (k, slot) in tight_p.iter_mut().enumerate() {
            *slot = (2 * k + 1) as f64 * PI / (LPC_ORDER + 1) as f64;
        }
        tight_p[2] = 100.5 * cell - 5e-4;
        tight_p[3] = 100.5 * cell + 5e-4;
        tight_p[6] = 255.4 * cell;
        tight_p[7] = 256.0 * cell;
        tight_p[8] = 256.6 * cell;

        let f_tight = chebyshev_from_roots(&tight_p);
        let near_grid_res = eval_chebyshev(&f_tight, tight_p[7].cos()).abs();
        assert!(
            near_grid_res < 1e-11,
            "near-grid root residual too large: {near_grid_res:e}"
        );

        let mut found_p = [0.0; HALF_ORDER];
        assert!(
            isolate_chebyshev_roots_rolle(&f_tight, &mut found_p),
            "Rolle derivative ladder should isolate tight sub-grid pair and near-grid root"
        );
        for k in 0..HALF_ORDER {
            let res = eval_chebyshev(&f_tight, found_p[k].cos()).abs();
            assert!(
                res < 1e-11,
                "P root[{k}] absolute residual too large: {res:e}"
            );
            assert!(
                (found_p[k] - tight_p[k]).abs() < 1e-8,
                "P root[{k}] mismatch: found={} expected={}",
                found_p[k],
                tight_p[k]
            );
        }

        // 1b. Dedicated bit-exact-zero Chebyshev fixture:
        // C(x) = 4*x*(x - 0.5)*T_12(x) = T_14(x) - T_13(x) + 2*T_12(x) - T_11(x) + T_10(x),
        // which evaluates bit-exactly to 0.0 at both x = 0.0 (w = pi/2) and x = 0.5 (w = pi/3).
        let mut f_bit_exact = [0.0; HALF_ORDER + 1];
        f_bit_exact[0] = 1.0;
        f_bit_exact[1] = -1.0;
        f_bit_exact[2] = 2.0;
        f_bit_exact[3] = -1.0;
        f_bit_exact[4] = 1.0;
        assert_eq!(eval_chebyshev(&f_bit_exact, 0.0), 0.0);
        assert_eq!(eval_chebyshev(&f_bit_exact, 0.5), 0.0);

        let expected_exact_roots: [f64; HALF_ORDER] = [
            PI / 24.0,
            3.0 * PI / 24.0,
            5.0 * PI / 24.0,
            7.0 * PI / 24.0,
            PI / 3.0,
            9.0 * PI / 24.0,
            11.0 * PI / 24.0,
            PI / 2.0,
            13.0 * PI / 24.0,
            15.0 * PI / 24.0,
            17.0 * PI / 24.0,
            19.0 * PI / 24.0,
            21.0 * PI / 24.0,
            23.0 * PI / 24.0,
        ];
        let mut found_exact = [0.0; HALF_ORDER];
        assert!(
            isolate_chebyshev_roots_rolle(&f_bit_exact, &mut found_exact),
            "Rolle derivative ladder should isolate all bit-exact zero roots"
        );
        for k in 0..HALF_ORDER {
            let res = eval_chebyshev(&f_bit_exact, found_exact[k].cos()).abs();
            assert!(
                res < 1e-11,
                "exact-zero root[{k}] absolute residual too large: {res:e}"
            );
            assert!(
                (found_exact[k] - expected_exact_roots[k]).abs() < 1e-11,
                "exact-zero root[{k}] mismatch: found={} expected={}",
                found_exact[k],
                expected_exact_roots[k]
            );
        }

        // 2. Full LPC -> raw LSP round-trip preserving explicit P/Q ownership & interleaving
        // with sub-grid same-polynomial spacing (P'[5] and P'[6] inside one 512-step cell)
        // and a root at PI / 2, verified strictly before any spacing projection.
        let mut expected_p = [0.0; HALF_ORDER];
        let mut expected_q = [0.0; HALF_ORDER];
        for k in 0..HALF_ORDER {
            expected_p[k] = (2 * k + 1) as f64 * PI / (LPC_ORDER + 1) as f64;
            expected_q[k] = (2 * k + 2) as f64 * PI / (LPC_ORDER + 1) as f64;
        }
        expected_p[5] = 200.15 * cell;
        expected_q[5] = 200.50 * cell;
        expected_p[6] = 200.85 * cell;
        expected_p[7] = 256.0 * cell;
        expected_q[6] = expected_p[7] - 0.04;
        expected_q[7] = expected_p[7] + 0.04;

        let mut expected_lsp = LspFreqs {
            omega: [0.0; LPC_ORDER],
        };
        for k in 0..HALF_ORDER {
            expected_lsp.omega[2 * k] = expected_p[k];
            expected_lsp.omega[2 * k + 1] = expected_q[k];
        }
        let lpc = lsp_to_lpc(&expected_lsp).unwrap();
        assert_eq!(lpc.a, raw_lsp_to_lpc_coeffs(&expected_lsp));
        let raw_lsp = lpc_to_raw_lsp(&lpc).unwrap();

        // Check both Chebyshev residuals on the actual rounded direct-form LPC polynomial
        // and root proximity to the target interleaved LSPs.
        let mut f1 = [0.0; HALF_ORDER + 1];
        let mut f2 = [0.0; HALF_ORDER + 1];
        f1[0] = 1.0;
        f2[0] = 1.0;
        for k in 1..=HALF_ORDER {
            let a_k = lpc.a[k - 1];
            let a_rev = lpc.a[LPC_ORDER - k];
            f1[k] = a_k + a_rev - f1[k - 1];
            f2[k] = a_k - a_rev + f2[k - 1];
        }
        let scale_f1 = f1.iter().map(|v| v.abs()).sum::<f64>().max(1.0);
        let scale_f2 = f2.iter().map(|v| v.abs()).sum::<f64>().max(1.0);
        for k in 0..HALF_ORDER {
            let p_res = eval_chebyshev(&f1, raw_lsp.omega[2 * k].cos()).abs();
            let q_res = eval_chebyshev(&f2, raw_lsp.omega[2 * k + 1].cos()).abs();
            assert!(p_res < 1e-11 * scale_f1, "P residual[{k}]={p_res:e}");
            assert!(q_res < 1e-11 * scale_f2, "Q residual[{k}]={q_res:e}");
        }
        for i in 0..LPC_ORDER {
            if i > 0 {
                assert!(raw_lsp.omega[i] > raw_lsp.omega[i - 1]);
            }
            assert!(
                (raw_lsp.omega[i] - expected_lsp.omega[i]).abs() < 1e-7,
                "raw LSP[{i}] mismatch: found={} expected={}",
                raw_lsp.omega[i],
                expected_lsp.omega[i]
            );
        }

        // 3. Verified bisection must reject non-sign-change, zero-endpoint, or reversed brackets.
        let mut asc = [0.0; HALF_ORDER + 1];
        asc[0] = f_tight[HALF_ORDER];
        for j in 1..=HALF_ORDER {
            asc[j] = f_tight[HALF_ORDER - j];
        }
        assert!(bisect_verified_root_deg(&asc, HALF_ORDER, 0.1, 0.2, 1.0, 1.0).is_none());
        assert!(bisect_verified_root_deg(&asc, HALF_ORDER, 0.1, 0.2, 0.0, -1.0).is_none());
        assert!(bisect_verified_root_deg(&asc, HALF_ORDER, 0.2, 0.1, 1.0, -1.0).is_none());
    }

    #[test]
    fn lsp_projection_exact_postconditions_and_bitwise_identity() {
        // Packed non-decreasing vectors (all equal to 1.5, 3.0, or 0.02) across spacing limits.
        for &packed_val in &[1.5_f64, 3.0_f64, 0.02_f64] {
            for &spacing in &[
                MIN_ALLOWED_LSP_SPACING,
                DEFAULT_MIN_LSP_SPACING,
                0.05,
                MAX_MIN_LSP_SPACING,
            ] {
                let mut lsp = LspFreqs {
                    omega: [packed_val; LPC_ORDER],
                };
                project_nondecreasing_lsp(&mut lsp, spacing).unwrap();
                assert_exact_lsp_postconditions(&lsp, spacing);
            }
        }

        // Unrepresentably tiny and infeasible spacings must fail fast on both entry points.
        let mut uniform = LspFreqs::uniform();
        for bad_spacing in [0.0, 1e-300, 1e-9, PI / (LPC_ORDER + 1) as f64] {
            assert!(constrain_lsp(&mut uniform, bad_spacing).is_err());
            assert!(project_nondecreasing_lsp(&mut uniform, bad_spacing).is_err());
        }

        // Bitwise identity on tightly-packed valid inputs for constrain_lsp,
        // project_nondecreasing_lsp, and formant_ratio == 1.0.
        let delta = DEFAULT_MIN_LSP_SPACING;
        let mut tightly_packed = LspFreqs {
            omega: [0.0; LPC_ORDER],
        };
        tightly_packed.omega[0] = delta;
        for i in 1..LPC_ORDER {
            let prev = tightly_packed.omega[i - 1];
            let mut next = prev + delta;
            while next - prev < delta {
                next = next.next_up();
            }
            tightly_packed.omega[i] = next;
        }
        assert_exact_lsp_postconditions(&tightly_packed, delta);

        let mut constrained = tightly_packed;
        constrain_lsp(&mut constrained, delta).unwrap();
        let mut projected = tightly_packed;
        project_nondecreasing_lsp(&mut projected, delta).unwrap();
        let warped_id = warp_formant_lsp(&tightly_packed, 1.0, delta).unwrap();
        for i in 0..LPC_ORDER {
            assert_eq!(
                constrained.omega[i].to_bits(),
                tightly_packed.omega[i].to_bits(),
                "constrain_lsp altered bit of already-valid tightly-packed LSP[{i}]"
            );
            assert_eq!(
                projected.omega[i].to_bits(),
                tightly_packed.omega[i].to_bits(),
                "project_nondecreasing_lsp altered bit of already-valid tightly-packed LSP[{i}]"
            );
            assert_eq!(
                warped_id.omega[i].to_bits(),
                tightly_packed.omega[i].to_bits(),
                "ratio == 1.0 warp altered bit of valid tightly-packed LSP[{i}]"
            );
        }
    }

    #[test]
    fn clustered_order28_lsps_reconstruct_schur_stable_bounded_filters() {
        // Strictly ordered, well-spaced (delta = 0.015) LSP vectors clustered near
        // low (0.6 rad), upper-mid (2.5 rad), and Nyquist (3.0 rad) frequencies.
        let span = (LPC_ORDER - 1) as f64 * DEFAULT_MIN_LSP_SPACING;
        let clusters: [(&str, f64); 3] = [
            ("low_0.6", 0.6),
            ("high_2.5", 2.5 - 0.5 * span),
            ("nyquist_3.0", 3.0 - span),
        ];

        let mut test_cases: Vec<(&str, LspFreqs)> = Vec::new();
        for (label, start) in clusters {
            let mut lsp = LspFreqs {
                omega: [0.0; LPC_ORDER],
            };
            lsp.omega[0] = start;
            for i in 1..LPC_ORDER {
                let prev = lsp.omega[i - 1];
                let mut next = prev + DEFAULT_MIN_LSP_SPACING;
                while next - prev < DEFAULT_MIN_LSP_SPACING {
                    next = next.next_up();
                }
                lsp.omega[i] = next;
            }
            assert_exact_lsp_postconditions(&lsp, DEFAULT_MIN_LSP_SPACING);
            test_cases.push((label, lsp));
        }

        // Regression: 9-LSP low-frequency cluster with large mid-band gap whose raw
        // direct-form polynomial passes Schur/L1 checks yet overflows a unit impulse.
        let mut low_9_cluster = LspFreqs {
            omega: [0.0; LPC_ORDER],
        };
        for (i, slot) in low_9_cluster.omega.iter_mut().enumerate() {
            *slot = if i < 9 {
                0.025 + 0.015 * i as f64
            } else {
                1.6 + 1.48 * (i - 9) as f64 / 19.0
            };
        }
        validate_lsp(&low_9_cluster).unwrap();
        test_cases.push(("low_9_cluster_regression", low_9_cluster));

        for (label, lsp) in test_cases {
            let lpc = lsp_to_lpc(&lsp).unwrap();
            let max_k = max_reflection_magnitude(&lpc.a)
                .unwrap_or_else(|| panic!("{label}: reconstructed filter is not Schur-stable"));
            assert!(
                max_k < 1.0,
                "{label}: Schur reflection magnitude {max_k} >= 1.0"
            );

            // Impulse response must stay finite, bounded, zero guard triggers, and decay cleanly.
            let mut synth = SynthesisFilter::new();
            let mut peak = 0.0_f64;
            let mut tail_peak = 0.0_f64;
            for n in 0usize..1536 {
                let y = synth.process_sample(if n == 0 { 1.0 } else { 0.0 }, &lpc);
                assert!(
                    y.is_finite() && y.abs() < SYNTHESIS_SAFETY_CEILING,
                    "{label}: unstable impulse output at n={n}: y={y}"
                );
                peak = peak.max(y.abs());
                if n >= 1200 {
                    tail_peak = tail_peak.max(y.abs());
                }
            }
            assert_eq!(
                synth.guard_triggers(),
                0,
                "{label}: guard intervened on conditioned clustered filter"
            );
            assert!(peak > 0.0);
            assert!(
                tail_peak < 1e-3 * peak,
                "{label}: clustered impulse did not decay (peak={peak}, tail={tail_peak})"
            );
        }
    }

    #[test]
    fn time_varying_inverse_and_synthesis_reconstruct_exactly() {
        let lsp_a = lpc_to_lsp(
            &formant_all_pole_lpc(TEST_SR, &vowel_formants('a')),
            DEFAULT_MIN_LSP_SPACING,
        )
        .unwrap();
        let lsp_i = lpc_to_lsp(
            &formant_all_pole_lpc(TEST_SR, &vowel_formants('i')),
            DEFAULT_MIN_LSP_SPACING,
        )
        .unwrap();
        let lsp_u = lpc_to_lsp(
            &formant_all_pole_lpc(TEST_SR, &vowel_formants('u')),
            DEFAULT_MIN_LSP_SPACING,
        )
        .unwrap();

        let mut inv = InverseFilter::new();
        let mut syn = SynthesisFilter::new();
        let mut smoother = LspSmoother::new(0.01, DEFAULT_MIN_LSP_SPACING).unwrap();
        smoother.reset(lsp_a).unwrap();

        let total_samples = 4800;
        let mut max_err = 0.0_f64;
        let mut lcg = 0x1234_5678_9abc_def0_u64;

        for n in 0..total_samples {
            if n == 800 {
                smoother.set_target(lsp_i, 400).unwrap();
            } else if n == 2000 {
                smoother.set_target(lsp_u, 300).unwrap();
            } else if n == 3200 {
                smoother.set_target(lsp_a, 240).unwrap();
            }

            let coeffs = smoother.next_lpc().unwrap();
            let t = n as f64 / TEST_SR;
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
            let noise = ((lcg >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 0.02;
            let x = 0.35 * (2.0 * PI * 130.0 * t).sin()
                + 0.25 * (2.0 * PI * 260.0 * t + 0.4).sin()
                + 0.15 * (2.0 * PI * 780.0 * t + 1.1).sin()
                + 0.10 * (2.0 * PI * 2100.0 * t + 2.0).sin()
                + noise;

            let residual = inv.process_sample(x, &coeffs);
            let y = syn.process_sample(residual, &coeffs);
            max_err = max_err.max((x - y).abs());
        }

        assert_eq!(inv.non_finite_resets(), 0);
        assert_eq!(syn.guard_triggers(), 0);
        assert!(
            max_err < 1e-10,
            "time-varying reconstruction error {max_err:e} >= 1e-10"
        );
    }

    #[test]
    fn formant_preservation_and_warping_shift_peaks_accurately() {
        let formants_a = [(730.0, 75.0), (1090.0, 90.0), (2440.0, 120.0)];
        let vowel = synthesize_vowel(&formants_a, 120.0, TEST_SR, 1800);

        let mut analyzer = LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, 0.996).unwrap();
        let analyzed = analyzer.analyze(&vowel[1200..1800]);
        let base_lsp = lpc_to_lsp(&analyzed, DEFAULT_MIN_LSP_SPACING).unwrap();

        let base_f1 = find_spectral_peak_hz(&analyzed, 500.0, 900.0, TEST_SR);
        let base_f2 = find_spectral_peak_hz(&analyzed, 920.0, 1400.0, TEST_SR);
        let base_f3 = find_spectral_peak_hz(&analyzed, 2100.0, 2800.0, TEST_SR);
        assert!(
            (base_f1 - 730.0).abs() < 45.0,
            "base F1={base_f1} far from 730 Hz"
        );
        assert!(
            (base_f2 - 1090.0).abs() < 55.0,
            "base F2={base_f2} far from 1090 Hz"
        );
        assert!(
            (base_f3 - 2440.0).abs() < 80.0,
            "base F3={base_f3} far from 2440 Hz"
        );

        let up_ratio = 2.0_f64.powf(4.0 / 12.0);
        let down_ratio = 2.0_f64.powf(-4.0 / 12.0);

        let up_lsp = warp_formant_lsp(&base_lsp, up_ratio, DEFAULT_MIN_LSP_SPACING).unwrap();
        let down_lsp = warp_formant_lsp(&base_lsp, down_ratio, DEFAULT_MIN_LSP_SPACING).unwrap();
        let up_lpc = lsp_to_lpc(&up_lsp).unwrap();
        let down_lpc = lsp_to_lpc(&down_lsp).unwrap();

        assert!(max_reflection_magnitude(&up_lpc.a).is_some_and(|k| k < MAX_REFLECTION_COEFF));
        assert!(max_reflection_magnitude(&down_lpc.a).is_some_and(|k| k < MAX_REFLECTION_COEFF));

        // Verify upward shift (+4 semitones ~ 1.26x).
        let up_f1 = find_spectral_peak_hz(&up_lpc, 750.0, 1100.0, TEST_SR);
        let up_f2 = find_spectral_peak_hz(&up_lpc, 1180.0, 1650.0, TEST_SR);
        let up_f3 = find_spectral_peak_hz(&up_lpc, 2700.0, 3500.0, TEST_SR);
        assert!(
            (up_f1 - base_f1 * up_ratio).abs() < 60.0,
            "up F1={up_f1}, expected ~{}",
            base_f1 * up_ratio
        );
        assert!(
            (up_f2 - base_f2 * up_ratio).abs() < 75.0,
            "up F2={up_f2}, expected ~{}",
            base_f2 * up_ratio
        );
        assert!(
            (up_f3 - base_f3 * up_ratio).abs() < 120.0,
            "up F3={up_f3}, expected ~{}",
            base_f3 * up_ratio
        );

        // Verify downward shift (-4 semitones ~ 0.794x).
        let down_f1 = find_spectral_peak_hz(&down_lpc, 420.0, 720.0, TEST_SR);
        let down_f2 = find_spectral_peak_hz(&down_lpc, 730.0, 1050.0, TEST_SR);
        let down_f3 = find_spectral_peak_hz(&down_lpc, 1650.0, 2250.0, TEST_SR);
        assert!(
            (down_f1 - base_f1 * down_ratio).abs() < 55.0,
            "down F1={down_f1}, expected ~{}",
            base_f1 * down_ratio
        );
        assert!(
            (down_f2 - base_f2 * down_ratio).abs() < 65.0,
            "down F2={down_f2}, expected ~{}",
            base_f2 * down_ratio
        );
        assert!(
            (down_f3 - base_f3 * down_ratio).abs() < 100.0,
            "down F3={down_f3}, expected ~{}",
            base_f3 * down_ratio
        );

        // Warped synthesis filters must produce finite, bounded, decaying impulse responses
        // with zero guard interventions.
        for warped in [&up_lpc, &down_lpc] {
            let mut synth = SynthesisFilter::new();
            let mut peak = 0.0_f64;
            let mut tail_peak = 0.0_f64;
            for n in 0..1536 {
                let y = synth.process_sample(if n == 0 { 1.0 } else { 0.0 }, warped);
                assert!(y.is_finite() && y.abs() < SYNTHESIS_SAFETY_CEILING);
                peak = peak.max(y.abs());
                if n >= 1200 {
                    tail_peak = tail_peak.max(y.abs());
                }
            }
            assert_eq!(synth.guard_triggers(), 0);
            assert!(peak > 0.0);
            assert!(
                tail_peak < 1e-3 * peak,
                "warped impulse did not decay: peak={peak}, tail_peak={tail_peak}"
            );
        }

        // Warping a flat identity spectrum must remain flat (no spurious DC/Nyquist boost).
        let uniform = LspFreqs::uniform();
        for &ratio in &[0.5_f64, 1.0, 2.0] {
            let warped_flat = warp_formant_lsp(&uniform, ratio, DEFAULT_MIN_LSP_SPACING).unwrap();
            let flat_lpc = lsp_to_lpc(&warped_flat).unwrap();
            let max_coeff = flat_lpc.a.iter().map(|v| v.abs()).fold(0.0_f64, f64::max);
            assert!(
                max_coeff < 1e-6,
                "warping flat spectrum at ratio={ratio} introduced spurious tilt: max |a|={max_coeff}"
            );
        }
    }

    #[test]
    fn weighted_lpc_runs_second_pass_and_improves_high_f0_estimation() {
        let formants_a = [(730.0, 80.0), (1090.0, 95.0), (2440.0, 125.0)];
        let true_lpc = formant_all_pole_lpc(TEST_SR, &formants_a);

        // 1. High-F0 (350 Hz) stability and accuracy check.
        let vowel_350 = synthesize_vowel(&formants_a, 350.0, TEST_SR, 1800);
        let mut w_350 = LpcAnalyzer::new(TEST_SR, LpcMethod::Weighted, 0.996).unwrap();
        let w_lpc_350 = w_350.analyze(&vowel_350[1200..1800]);
        assert!(
            w_350.last_weighted_pass_used(),
            "Weighted LPC must execute second pass on 350 Hz vowel"
        );
        assert!(w_350.last_weighted_ac_blend() < 1.0);
        assert!(max_reflection_magnitude(&w_lpc_350.a).is_some());
        assert!(w_lpc_350.gain.is_finite() && w_lpc_350.gain > 0.0);
        assert!((0.0..=1.0).contains(&w_lpc_350.prediction_error_ratio));

        let w_f1 = find_spectral_peak_hz(&w_lpc_350, 550.0, 920.0, TEST_SR);
        let w_f2 = find_spectral_peak_hz(&w_lpc_350, 940.0, 1350.0, TEST_SR);
        let w_f3 = find_spectral_peak_hz(&w_lpc_350, 2150.0, 2750.0, TEST_SR);
        assert!((w_f1 - 730.0).abs() < 60.0, "Weighted F1={w_f1}");
        assert!((w_f2 - 1090.0).abs() < 75.0, "Weighted F2={w_f2}");
        assert!((w_f3 - 2440.0).abs() < 110.0, "Weighted F3={w_f3}");

        // 2. Stronger excitation-bias fixture (F0 = 420 Hz, whose harmonics at 420/840/1260 Hz
        // straddle F1=730 and F2=1090 Hz): verify second pass runs, differs measurably from
        // baseline Autocorrelation LPC, and reduces vocal-tract spectral envelope distortion.
        let mut vowel_420 = synthesize_vowel(&formants_a, 420.0, TEST_SR, 1800);
        let mut lcg = 0xfeed_face_cafe_beef_u64;
        for sample in &mut vowel_420 {
            lcg = lcg.wrapping_mul(6364136223846793005).wrapping_add(1);
            let noise = ((lcg >> 11) as f64 / (1u64 << 53) as f64 - 0.5) * 1e-3;
            *sample += noise;
        }

        let mut ac_420 = LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, 0.996).unwrap();
        let mut w_420 = LpcAnalyzer::new(TEST_SR, LpcMethod::Weighted, 0.996).unwrap();
        let ac_lpc = ac_420.analyze(&vowel_420[1200..1800]);
        let w_lpc = w_420.analyze(&vowel_420[1200..1800]);

        assert!(!ac_420.last_weighted_pass_used());
        assert!(
            w_420.last_weighted_pass_used(),
            "Weighted LPC silently fell back to baseline Autocorrelation on 420 Hz vowel"
        );
        assert!(w_420.last_weighted_ac_blend() < 1.0);

        let max_coeff_diff = ac_lpc
            .a
            .iter()
            .zip(&w_lpc.a)
            .map(|(x, y)| (x - y).abs())
            .fold(0.0_f64, f64::max);
        assert!(
            max_coeff_diff > 1e-3,
            "Weighted LPC coefficients unexpectedly identical to baseline: diff={max_coeff_diff:e}"
        );

        let ac_lsd = log_spectral_distortion_db(&ac_lpc, &true_lpc, 300.0, 3200.0, TEST_SR);
        let w_lsd = log_spectral_distortion_db(&w_lpc, &true_lpc, 300.0, 3200.0, TEST_SR);
        assert!(
            w_lsd < ac_lsd,
            "Weighted LPC did not improve high-F0 spectral envelope error: w_lsd={w_lsd:.3} dB >= ac_lsd={ac_lsd:.3} dB"
        );

        // Verify weighted synthesis filter produces bounded, decaying impulse response.
        let mut synth = SynthesisFilter::new();
        let mut peak = 0.0_f64;
        let mut tail_peak = 0.0_f64;
        for n in 0..1536 {
            let y = synth.process_sample(if n == 0 { 1.0 } else { 0.0 }, &w_lpc);
            assert!(y.is_finite() && y.abs() < SYNTHESIS_SAFETY_CEILING);
            peak = peak.max(y.abs());
            if n >= 1200 {
                tail_peak = tail_peak.max(y.abs());
            }
        }
        assert_eq!(synth.guard_triggers(), 0);
        assert!(
            tail_peak < 1e-3 * peak,
            "weighted impulse tail did not decay: peak={peak}, tail_peak={tail_peak}"
        );
    }

    #[test]
    fn stress_extreme_warps_and_rapid_vowel_transitions_without_guard_interventions() {
        let vowels = ['a', 'i', 'u', 'e', 'o'];
        let base_lsps: Vec<LspFreqs> = vowels
            .iter()
            .map(|&v| {
                let lpc = formant_all_pole_lpc(TEST_SR, &vowel_formants(v));
                lpc_to_lsp(&lpc, DEFAULT_MIN_LSP_SPACING).unwrap()
            })
            .collect();

        for &ratio in &[0.5_f64, 2.0_f64] {
            let warped_lsps: Vec<LspFreqs> = base_lsps
                .iter()
                .map(|lsp| warp_formant_lsp(lsp, ratio, DEFAULT_MIN_LSP_SPACING).unwrap())
                .collect();

            // 1. Stationary extreme-ratio filters must be Schur-stable, bounded, and decay
            // cleanly during silence with zero guard interventions.
            for (v_idx, lsp) in warped_lsps.iter().enumerate() {
                let coeffs = lsp_to_lpc(lsp).unwrap();
                let max_k = max_reflection_magnitude(&coeffs.a).unwrap();
                assert!(
                    max_k < MAX_REFLECTION_COEFF,
                    "ratio={ratio}, vowel={}: max_k={max_k}",
                    vowels[v_idx]
                );
                let mut synth = SynthesisFilter::new();
                let mut peak = 0.0_f64;
                let mut tail_peak = 0.0_f64;
                for n in 0usize..1536 {
                    let exc = if n < 480 && n.is_multiple_of(60) {
                        0.05
                    } else {
                        0.0
                    };
                    let y = synth.process_sample(exc, &coeffs);
                    assert!(y.is_finite() && y.abs() < SYNTHESIS_SAFETY_CEILING);
                    peak = peak.max(y.abs());
                    if n >= 1200 {
                        tail_peak = tail_peak.max(y.abs());
                    }
                }
                assert_eq!(
                    synth.guard_triggers(),
                    0,
                    "stationary extreme warp ratio={ratio}, vowel={} triggered guard",
                    vowels[v_idx]
                );
                assert!(peak > 0.0 && peak < SYNTHESIS_SAFETY_CEILING * 0.5);
                assert!(
                    tail_peak < 1e-2 * peak,
                    "stationary extreme warp ratio={ratio}, vowel={} did not decay in silence",
                    vowels[v_idx]
                );
            }

            // 2. Rapid alternating vowel transitions with realistic residual amplitudes:
            // zero guard interventions across all 4800 samples and clean silence decay.
            let mut synth = SynthesisFilter::new();
            let mut smoother = LspSmoother::new(0.02, DEFAULT_MIN_LSP_SPACING).unwrap();
            smoother.reset(warped_lsps[0]).unwrap();
            let mut active_peak = 0.0_f64;
            let mut silence_tail_peak = 0.0_f64;

            for n in 0usize..4800 {
                if n.is_multiple_of(32) {
                    let next = warped_lsps[(n / 32) % warped_lsps.len()];
                    smoother.set_target(next, 16).unwrap();
                }
                let coeffs = smoother.next_lpc().unwrap();
                let exc = if n < 1200 {
                    if n.is_multiple_of(60) {
                        0.08
                    } else {
                        0.0
                    }
                } else if n < 2400 {
                    0.0
                } else if n == 2400 {
                    0.1
                } else if n.is_multiple_of(17) {
                    0.05
                } else {
                    -0.005
                };
                let y = synth.process_sample(exc, &coeffs);
                assert!(
                    y.is_finite() && y.abs() < SYNTHESIS_SAFETY_CEILING,
                    "ratio={ratio}, n={n}: unstable output y={y}"
                );
                if n < 1200 {
                    active_peak = active_peak.max(y.abs());
                } else if (2000..2400).contains(&n) {
                    silence_tail_peak = silence_tail_peak.max(y.abs());
                }
            }
            assert_eq!(
                synth.guard_triggers(),
                0,
                "rapid extreme-warp transitions at ratio={ratio} triggered synthesis guard {} times",
                synth.guard_triggers()
            );
            assert!(active_peak > 0.0);
            assert!(
                silence_tail_peak < 1e-2 * active_peak,
                "ratio={ratio}: rapid transition filter did not decay during silence (active={active_peak}, tail={silence_tail_peak})"
            );
        }

        // Silence and single-impulse analysis must return valid, finite coefficients.
        for method in [LpcMethod::Autocorrelation, LpcMethod::Weighted] {
            let mut analyzer = LpcAnalyzer::new(TEST_SR, method, 0.996).unwrap();
            let silent = analyzer.analyze(&[0.0; LPC_WINDOW_LEN]);
            assert_eq!(silent, LpcCoeffs::identity());
            assert_eq!(analyzer.analyze(&[]), LpcCoeffs::identity());

            let mut impulse = [0.0; LPC_WINDOW_LEN];
            impulse[LPC_WINDOW_LEN - 10] = 1.0;
            let imp_lpc = analyzer.analyze(&impulse);
            assert!(max_reflection_magnitude(&imp_lpc.a).is_some());
            assert!(lpc_to_lsp(&imp_lpc, DEFAULT_MIN_LSP_SPACING).is_ok());
        }
    }

    #[test]
    fn sample_rate_contract_scales_physical_window_and_warp_knee() {
        // Unsupported rates must fail fast everywhere.
        let uniform = LspFreqs::uniform();
        let assert_bad_rate = |bad_sr: f64| {
            assert!(validate_low_sample_rate(bad_sr).is_err());
            assert!(analysis_window_len(bad_sr).is_err());
            assert!(warp_linear_knee_norm(bad_sr).is_err());
            assert!(LpcAnalyzer::new(bad_sr, LpcMethod::Autocorrelation, 0.996).is_err());
            let warped = warp_formant_lsp_at_rate(&uniform, 1.2, DEFAULT_MIN_LSP_SPACING, bad_sr);
            assert!(warped.is_err());
        };
        for bad_sr in [0.0, -24_000.0, 16_000.0, 44_100.0] {
            assert_bad_rate(bad_sr);
        }
        for bad_sr in [48_000.0, f64::NAN, f64::INFINITY] {
            assert_bad_rate(bad_sr);
        }

        // 24 kHz: exact 600 samples (25.0 ms) and knee = 4500 / 12000 = 0.375.
        let a24 = LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, 0.996).unwrap();
        assert_eq!(a24.low_sample_rate(), TEST_SR);
        assert_eq!(a24.window_len(), LPC_WINDOW_LEN);
        assert_eq!(a24.window().len(), 600);
        assert!((a24.window_len() as f64 / TEST_SR - LPC_WINDOW_DURATION_SECS).abs() < 1e-6);
        assert!((warp_linear_knee_norm(TEST_SR).unwrap() - 0.375).abs() < 1e-15);

        // 22.05 kHz: 551 samples (~24.99 ms) and knee = 4500 / 11025.
        let mut a22 = LpcAnalyzer::new(TEST_SR_22K, LpcMethod::Weighted, 0.996).unwrap();
        assert_eq!(a22.low_sample_rate(), TEST_SR_22K);
        assert_eq!(a22.window_len(), 551);
        assert_eq!(a22.window().len(), 551);
        assert!((a22.window_len() as f64 / TEST_SR_22K - LPC_WINDOW_DURATION_SECS).abs() < 2e-4);
        let knee_22 = warp_linear_knee_norm(TEST_SR_22K).unwrap();
        assert!((knee_22 * (0.5 * TEST_SR_22K) - WARP_LINEAR_KNEE_HZ).abs() < 1e-12);
        assert!(knee_22 > warp_linear_knee_norm(TEST_SR).unwrap());

        // End-to-end analysis and rate-aware formant warping at 22.05 kHz.
        let formants_a = [(730.0, 80.0), (1090.0, 95.0), (2440.0, 125.0)];
        let vowel_22 = synthesize_vowel(&formants_a, 140.0, TEST_SR_22K, 1500);
        let lpc_22 = a22.analyze(&vowel_22[900..1500]);
        let lsp_22 = lpc_to_lsp(&lpc_22, DEFAULT_MIN_LSP_SPACING).unwrap();
        let up_ratio = 2.0_f64.powf(4.0 / 12.0);
        let warped_22 =
            warp_formant_lsp_at_rate(&lsp_22, up_ratio, DEFAULT_MIN_LSP_SPACING, TEST_SR_22K)
                .unwrap();
        let warped_lpc_22 = lsp_to_lpc(&warped_22).unwrap();
        let up_f3 = find_spectral_peak_hz(&warped_lpc_22, 2700.0, 3500.0, TEST_SR_22K);
        assert!(
            (up_f3 - 2440.0 * up_ratio).abs() < 130.0,
            "22.05 kHz warped F3={up_f3}, expected ~{}",
            2440.0 * up_ratio
        );
    }

    #[test]
    fn invalid_lsp_inputs_and_non_finite_audio_fail_fast_without_poisoning() {
        let valid = LspFreqs::uniform();

        let mut nan_lsp = valid;
        nan_lsp.omega[5] = f64::NAN;
        let mut inf_lsp = valid;
        inf_lsp.omega[2] = f64::INFINITY;
        let mut neg_lsp = valid;
        neg_lsp.omega[0] = -0.1;
        let mut zero_lsp = valid;
        zero_lsp.omega[0] = 0.0;
        let mut pi_lsp = valid;
        pi_lsp.omega[LPC_ORDER - 1] = PI;
        let mut reversed_lsp = valid;
        reversed_lsp.omega.swap(3, 4);
        let mut duplicate_lsp = valid;
        duplicate_lsp.omega[6] = duplicate_lsp.omega[5];

        // Strict LSP entry points (including constrain_lsp) must reject all invalid vectors,
        // including duplicates.
        for bad in [
            nan_lsp,
            inf_lsp,
            neg_lsp,
            zero_lsp,
            pi_lsp,
            reversed_lsp,
            duplicate_lsp,
        ] {
            assert!(lsp_to_lpc(&bad).is_err());
            assert!(warp_formant_lsp(&bad, 1.2, DEFAULT_MIN_LSP_SPACING).is_err());
            assert!(warp_formant_lsp(&bad, 1.0, DEFAULT_MIN_LSP_SPACING).is_err());
            assert!(interpolate_lsp(&bad, &valid, 0.5, DEFAULT_MIN_LSP_SPACING).is_err());
            assert!(interpolate_lsp(&valid, &bad, 0.5, DEFAULT_MIN_LSP_SPACING).is_err());
            let mut bad_mut = bad;
            assert!(constrain_lsp(&mut bad_mut, DEFAULT_MIN_LSP_SPACING).is_err());
            let mut smoother = LspSmoother::new(0.01, DEFAULT_MIN_LSP_SPACING).unwrap();
            assert!(smoother.reset(bad).is_err());
            assert!(smoother.set_target(bad, 16).is_err());
        }

        // project_nondecreasing_lsp rejects NaN, Inf, out-of-range, and reversed vectors,
        // while cleanly projecting equal/duplicate non-decreasing vectors inside (0, pi).
        for mut bad in [nan_lsp, inf_lsp, neg_lsp, zero_lsp, pi_lsp, reversed_lsp] {
            assert!(project_nondecreasing_lsp(&mut bad, DEFAULT_MIN_LSP_SPACING).is_err());
        }
        let mut projected_dup = duplicate_lsp;
        project_nondecreasing_lsp(&mut projected_dup, DEFAULT_MIN_LSP_SPACING).unwrap();
        assert_exact_lsp_postconditions(&projected_dup, DEFAULT_MIN_LSP_SPACING);
        assert!(interpolate_lsp(&valid, &valid, f64::NAN, DEFAULT_MIN_LSP_SPACING).is_err());

        // Non-finite audio in InverseFilter must reset cleanly and never poison subsequent samples.
        let lpc = formant_all_pole_lpc(TEST_SR, &vowel_formants('a'));
        let mut inv = InverseFilter::new();
        assert!(inv.process_sample(0.25, &lpc).is_finite());
        assert_eq!(inv.process_sample(f64::NAN, &lpc), 0.0);
        assert_eq!(inv.non_finite_resets(), 1);
        assert_eq!(inv.process_sample(f64::INFINITY, &lpc), 0.0);
        assert_eq!(inv.non_finite_resets(), 2);
        // Immediate next finite sample must be finite and equal to a freshly reset filter.
        let mut fresh_inv = InverseFilter::new();
        for &sample in &[0.3, -0.2, 0.1, 0.0, 0.4] {
            let actual = inv.process_sample(sample, &lpc);
            let expected = fresh_inv.process_sample(sample, &lpc);
            assert!(actual.is_finite());
            assert_eq!(actual.to_bits(), expected.to_bits());
        }

        // Non-finite audio in LpcAnalyzer returns identity cleanly and does not poison next frame.
        let vowel = synthesize_vowel(&vowel_formants('a'), 140.0, TEST_SR, 1200);
        let mut analyzer = LpcAnalyzer::new(TEST_SR, LpcMethod::Weighted, 0.996).unwrap();
        let mut poisoned = vowel[600..1200].to_vec();
        poisoned[300] = f64::NAN;
        assert_eq!(analyzer.analyze(&poisoned), LpcCoeffs::identity());
        assert!(!analyzer.last_weighted_pass_used());
        let recovered = analyzer.analyze(&vowel[600..1200]);
        let mut fresh_analyzer = LpcAnalyzer::new(TEST_SR, LpcMethod::Weighted, 0.996).unwrap();
        assert_eq!(recovered, fresh_analyzer.analyze(&vowel[600..1200]));
    }

    #[test]
    fn emergency_synthesis_guard_recovers_from_non_finite_and_unstable_filters() {
        let mut unstable = LpcCoeffs::identity();
        unstable.a[0] = -2.5;
        assert!(lpc_to_lsp(&unstable, DEFAULT_MIN_LSP_SPACING).is_err());

        let id = LpcCoeffs::identity();
        let mut synth = SynthesisFilter::new();
        let _ = synth.process_sample(1.0, &id);
        assert_eq!(synth.process_sample(f64::NAN, &id), 0.0);
        assert_eq!(synth.guard_triggers(), 1);
        assert_eq!(synth.process_sample(f64::NEG_INFINITY, &id), 0.0);
        assert_eq!(synth.guard_triggers(), 2);

        for _ in 0..64 {
            let y = synth.process_sample(1.0, &unstable);
            assert!(y.is_finite() && y.abs() <= SYNTHESIS_SAFETY_CEILING);
        }
        // Advance until an emergency overflow guard trigger fires so recovery starts
        // immediately after the guard clears recursive history.
        let triggers_before_final = synth.guard_triggers();
        assert!(triggers_before_final > 2);
        for _ in 0..32 {
            let y = synth.process_sample(1.0, &unstable);
            assert!(y.is_finite() && y.abs() <= SYNTHESIS_SAFETY_CEILING);
            if synth.guard_triggers() > triggers_before_final {
                assert_eq!(y, 0.0);
                break;
            }
        }
        let triggers_after_unstable = synth.guard_triggers();
        assert!(triggers_after_unstable > triggers_before_final);

        // Switching back to a stable /a/ filter must incur zero additional guard hits:
        // cleared state stays silent on zero input, and a small finite pulse decays cleanly.
        let stable = formant_all_pole_lpc(TEST_SR, &vowel_formants('a'));
        for _ in 0..64 {
            assert_eq!(synth.process_sample(0.0, &stable), 0.0);
        }
        assert_eq!(synth.guard_triggers(), triggers_after_unstable);

        let mut peak = 0.0_f64;
        let mut tail_peak = 0.0_f64;
        for n in 0usize..2048 {
            let y = synth.process_sample(if n == 0 { 1e-3 } else { 0.0 }, &stable);
            assert!(y.is_finite() && y.abs() < SYNTHESIS_SAFETY_CEILING);
            peak = peak.max(y.abs());
            if n >= 1800 {
                tail_peak = tail_peak.max(y.abs());
            }
        }
        assert_eq!(
            synth.guard_triggers(),
            triggers_after_unstable,
            "stable recovery filter incurred unexpected guard interventions"
        );
        assert!(peak > 0.0);
        assert!(
            tail_peak < 1e-3 * peak && tail_peak < 1e-2,
            "post-guard recovery failed to decay: peak={peak}, tail={tail_peak}"
        );
    }

    #[test]
    fn parameter_validation_and_asymmetric_window_properties() {
        assert!(LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, 0.79).is_err());
        assert!(LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, 1.01).is_err());
        assert!(LpcAnalyzer::new(TEST_SR, LpcMethod::Autocorrelation, f64::INFINITY).is_err());

        let uniform = LspFreqs::uniform();
        assert!(warp_formant_lsp(&uniform, 0.49, DEFAULT_MIN_LSP_SPACING).is_err());
        assert!(warp_formant_lsp(&uniform, 2.01, DEFAULT_MIN_LSP_SPACING).is_err());
        assert!(warp_formant_lsp(&uniform, f64::NAN, DEFAULT_MIN_LSP_SPACING).is_err());
        assert!(warp_formant_lsp(&uniform, 1.2, 0.0).is_err());
        assert!(warp_formant_lsp(&uniform, 1.2, -0.01).is_err());
        assert!(warp_formant_lsp(&uniform, 1.2, 0.5).is_err());

        assert!(LspSmoother::new(0.0, DEFAULT_MIN_LSP_SPACING).is_err());
        assert!(LspSmoother::new(-0.1, DEFAULT_MIN_LSP_SPACING).is_err());
        assert!(LspSmoother::new(0.01, 0.0).is_err());

        // Asymmetric window emphasizes recent samples, and higher focus shifts
        // center of mass closer to the newest sample.
        let mut w_broad = [0.0; LPC_WINDOW_LEN];
        let mut w_focused = [0.0; LPC_WINDOW_LEN];
        build_asymmetric_window(&mut w_broad, 0.0).unwrap();
        build_asymmetric_window(&mut w_focused, 1.0).unwrap();
        assert!(build_asymmetric_window(&mut w_broad, -0.1).is_err());
        assert!(build_asymmetric_window(&mut w_broad, 1.1).is_err());

        let com = |w: &[f64]| -> f64 {
            let num: f64 = w.iter().enumerate().map(|(i, &v)| i as f64 * v).sum();
            let den: f64 = w.iter().sum();
            num / den
        };
        let com_broad = com(&w_broad);
        let com_focused = com(&w_focused);
        assert!(com_broad > 0.55 * LPC_WINDOW_LEN as f64);
        assert!(com_focused > com_broad);
    }

    #[test]
    fn autocorrelate_selected_kernel_matches_scalar_bits() {
        let mut seed = 41u32;
        for win_len in [32usize, 64, 128, 551, 600] {
            for offset in [0usize, 1, 2, 3] {
                let storage: Vec<_> = (0..win_len + offset)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed as f64 / u32::MAX as f64 - 0.5) * 0.25
                    })
                    .collect();
                let windowed = &storage[offset..offset + win_len];
                let mut expected = [0.0; LPC_ORDER];
                let mut actual = [0.0; LPC_ORDER];
                autocorrelate_scalar(windowed, &mut expected);
                autocorrelate(windowed, &mut actual);
                for lag in 0..LPC_ORDER {
                    assert_eq!(
                        expected[lag].to_bits(),
                        actual[lag].to_bits(),
                        "win_len={win_len} offset={offset} lag={}",
                        lag + 1
                    );
                }
            }
        }
        for value in [0.0, 1e-15, 0.1, -0.1] {
            let windowed = vec![value; 600];
            let mut expected = [0.0; LPC_ORDER];
            let mut actual = [0.0; LPC_ORDER];
            autocorrelate_scalar(&windowed, &mut expected);
            autocorrelate(&windowed, &mut actual);
            assert_eq!(expected.map(f64::to_bits), actual.map(f64::to_bits));
        }
    }
}
