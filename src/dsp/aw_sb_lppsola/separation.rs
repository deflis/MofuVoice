//! Causal, adaptive periodic/aperiodic excitation residual separator for AW-SB-LPPSOLA.
//!
//! Replaces the non-causal 3-tap periodic average with a GCI-synchronized causal adaptive
//! template, complementary two-band periodicity estimation (0–4 kHz / 4–Nyquist), and
//! plosive/onset transient protection. Guarantees exact sample-wise reconstruction:
//! `periodic + aperiodic == residual`.

use std::cmp::Ordering;
use std::f64::consts::PI;

const MIN_LOW_SAMPLE_RATE: f64 = 16_000.0;
const MAX_LOW_SAMPLE_RATE: f64 = 26_000.0;
const RING_LEN: usize = 4096;
const RING_MASK: usize = RING_LEN - 1;
const MAX_TEMPLATE_LEN: usize = 512;
const MIN_TEMPLATE_LEN: usize = 12;
/// Maximum GCI timestamp representable with exact integer sample precision in `f64`.
const MAX_F64_TIME_U64: u64 = 1u64 << 53;
const MAX_F64_TIME: f64 = MAX_F64_TIME_U64 as f64;
const CROSSOVER_HZ: f64 = 4_000.0;
const MAX_LAMBDA: f64 = 0.75;
const RHO_EMA_ALPHA: f64 = 0.60;
const NORM_EPS: f64 = 1e-30;
const TRANSIENT_AMP_FLOOR: f64 = 1e-5;
const SUBNORMAL_FLOOR: f64 = 1e-30;
const RELEASE_STEP_FLOOR: f64 = 1e-4;

/// Sample-wise periodic/aperiodic decomposition of the LPC excitation residual.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct SeparatedResidual {
    /// Periodic excitation component: e_per[n] = q[n] * P[n].
    pub periodic: f64,
    /// Aperiodic excitation component: e_aper[n] = e[n] - e_per[n].
    pub aperiodic: f64,
    /// Instantaneous periodicity confidence q in [0.0, 1.0].
    pub periodicity: f64,
    /// Transient protection factor in [0.0, 1.0] (1.0 = strong plosive/onset transient).
    pub transient: f64,
}

#[derive(Debug, Clone, Copy)]
struct PendingGci {
    gci_int: u64,
    gci_frac: f64,
    gci_ceil: u64,
    period_low: f64,
    voicing_confidence: f64,
    gci_confidence: f64,
}

/// First-order bilinear complementary crossover splitting the low-rate residual into
/// `lo` (0..f_c) and `hi = x - lo` (f_c..Nyquist) with zero phase error and exact sum.
#[derive(Debug, Clone, Copy)]
struct ComplementaryCrossover {
    gain: f64,
    pole: f64,
    prev_x: f64,
    prev_lo: f64,
}

impl ComplementaryCrossover {
    fn new(sample_rate: f64, cutoff_hz: f64) -> Self {
        let fc = cutoff_hz.clamp(100.0, 0.4 * sample_rate);
        let k = (PI * fc / sample_rate).tan();
        let gain = k / (1.0 + k);
        let pole = (k - 1.0) / (k + 1.0);
        Self {
            gain,
            pole,
            prev_x: 0.0,
            prev_lo: 0.0,
        }
    }

    #[inline]
    fn split(&mut self, x: f64) -> (f64, f64) {
        if !x.is_finite() {
            self.reset();
            return (0.0, 0.0);
        }
        let peak = x.abs().max(self.prev_x.abs()).max(self.prev_lo.abs());
        let mut lo = if peak > 1e150 {
            let inv = 1.0 / peak;
            let lo_s = self.gain * (x * inv + self.prev_x * inv) - self.pole * (self.prev_lo * inv);
            lo_s * peak
        } else {
            self.gain * (x + self.prev_x) - self.pole * self.prev_lo
        };
        if !lo.is_finite() {
            self.reset();
            return (0.0, x);
        }
        if lo.abs() < SUBNORMAL_FLOOR {
            lo = 0.0;
        }
        let hi = x - lo;
        if !hi.is_finite() {
            self.reset();
            return (0.0, x);
        }
        self.prev_x = x;
        self.prev_lo = lo;
        (lo, hi)
    }

    fn reset(&mut self) {
        self.prev_x = 0.0;
        self.prev_lo = 0.0;
    }
}

/// Causal, zero-allocation streaming periodic/aperiodic residual separator.
#[allow(dead_code)]
pub(crate) struct CausalPeriodicSeparator {
    low_sample_rate: f64,
    lo_bw_fraction: f64,
    hi_bw_fraction: f64,

    // Complementary 2-band split (0–4 kHz and 4–Nyquist).
    crossover: ComplementaryCrossover,

    // Preallocated causal ring buffers (length RING_LEN, power-of-two indexed by sample time).
    ring_lo: Vec<f64>,
    ring_hi: Vec<f64>,
    ring_transient: Vec<f64>,
    has_samples: bool,
    first_time: u64,
    latest_time: u64,

    // Preallocated GCI-synchronized templates & scratch buffers (capacity MAX_TEMPLATE_LEN).
    tpl_lo: Vec<f64>,
    tpl_hi: Vec<f64>,
    curr_lo: Vec<f64>,
    curr_hi: Vec<f64>,
    aligned_lo: Vec<f64>,
    aligned_hi: Vec<f64>,
    cand_lo: Vec<f64>,
    cand_hi: Vec<f64>,

    // GCI tracking & template state (integer + fractional parts preserve precision at large u64).
    pending_gci: Option<PendingGci>,
    latest_seen_gci: Option<(u64, f64)>,
    seed_gci: Option<(u64, f64)>,
    has_gci_time: bool,
    last_gci_int: u64,
    last_gci_frac: f64,
    has_seed_template: bool,
    has_full_template: bool,
    template_len: usize,
    current_period: f64,

    // Per-band periodicity tracking.
    rho_bar_lo: f64,
    rho_bar_hi: f64,
    q_corr_lo: f64,
    q_corr_hi: f64,
    q_smooth_lo: f64,
    q_smooth_hi: f64,
    gci_confidence: f64,
    gci_voicing_confidence: f64,
    tpl_norm_lo: f64,
    tpl_norm_hi: f64,
    prev_cycle_norm: f64,

    // Sample-rate smoothing coefficients for periodicity and transient tracking.
    q_alpha: f64,
    q_release_alpha: f64,
    fast_energy_alpha: f64,
    peak_release_decay: f64,
    transient_decay: f64,

    // Amplitude-domain transient / plosive detection & input envelope state (overflow-safe).
    fast_input_amp: f64,
    fast_innov_amp: f64,
    slow_peak_amp: f64,
    has_signal_history: bool,
    transient: f64,

    // Pulse localization sharpness metric in [0.0, 1.0].
    raw_pulse_localization: f64,
    pulse_localization: f64,
}

#[allow(dead_code)]
impl CausalPeriodicSeparator {
    /// Creates a new causal periodic/aperiodic separator with all buffers preallocated.
    ///
    /// Fails fast if `low_sample_rate` is non-finite or outside `[16000.0, 26000.0]` Hz.
    pub(crate) fn new(low_sample_rate: f64) -> Result<Self, &'static str> {
        if !low_sample_rate.is_finite()
            || !(MIN_LOW_SAMPLE_RATE..=MAX_LOW_SAMPLE_RATE).contains(&low_sample_rate)
        {
            return Err("low_sample_rate must be finite and within [16000.0, 26000.0] Hz");
        }

        let cutoff_hz = CROSSOVER_HZ.min(0.4 * low_sample_rate);
        let nyquist = 0.5 * low_sample_rate;
        let lo_bw_fraction = (cutoff_hz / nyquist).clamp(0.15, 0.85);
        let hi_bw_fraction = (1.0 - lo_bw_fraction).clamp(0.15, 0.85);

        let q_alpha = 1.0 - (-1.0 / (0.001 * low_sample_rate)).exp();
        let q_release_alpha = 1.0 - (-1.0 / (0.0005 * low_sample_rate)).exp();
        let fast_energy_alpha = 1.0 - (-1.0 / (0.0005 * low_sample_rate)).exp();
        let peak_release_decay = (-1.0 / (0.035 * low_sample_rate)).exp();
        let transient_decay = (-1.0 / (0.003 * low_sample_rate)).exp();

        Ok(Self {
            low_sample_rate,
            lo_bw_fraction,
            hi_bw_fraction,
            crossover: ComplementaryCrossover::new(low_sample_rate, cutoff_hz),
            ring_lo: vec![0.0; RING_LEN],
            ring_hi: vec![0.0; RING_LEN],
            ring_transient: vec![0.0; RING_LEN],
            has_samples: false,
            first_time: 0,
            latest_time: 0,
            tpl_lo: vec![0.0; MAX_TEMPLATE_LEN],
            tpl_hi: vec![0.0; MAX_TEMPLATE_LEN],
            curr_lo: vec![0.0; MAX_TEMPLATE_LEN],
            curr_hi: vec![0.0; MAX_TEMPLATE_LEN],
            aligned_lo: vec![0.0; MAX_TEMPLATE_LEN],
            aligned_hi: vec![0.0; MAX_TEMPLATE_LEN],
            cand_lo: vec![0.0; MAX_TEMPLATE_LEN],
            cand_hi: vec![0.0; MAX_TEMPLATE_LEN],
            pending_gci: None,
            latest_seen_gci: None,
            seed_gci: None,
            has_gci_time: false,
            last_gci_int: 0,
            last_gci_frac: 0.0,
            has_seed_template: false,
            has_full_template: false,
            template_len: 0,
            current_period: clamp_period(low_sample_rate / 150.0),
            rho_bar_lo: 0.0,
            rho_bar_hi: 0.0,
            q_corr_lo: 0.0,
            q_corr_hi: 0.0,
            q_smooth_lo: 0.0,
            q_smooth_hi: 0.0,
            gci_confidence: 0.0,
            gci_voicing_confidence: 0.0,
            tpl_norm_lo: 0.0,
            tpl_norm_hi: 0.0,
            prev_cycle_norm: 0.0,
            q_alpha,
            q_release_alpha,
            fast_energy_alpha,
            peak_release_decay,
            transient_decay,
            fast_input_amp: 0.0,
            fast_innov_amp: 0.0,
            slow_peak_amp: 0.0,
            has_signal_history: false,
            transient: 0.0,
            raw_pulse_localization: 0.0,
            pulse_localization: 0.0,
        })
    }

    /// Notifies the separator that a new GCI has been confirmed at `gci_time` (in low-rate samples).
    ///
    /// Supported `gci_time` range is `[0.0, 2^53]` so integer and fractional coordinates remain
    /// exact. Duplicate or backward GCI events are rejected. Extracts one coherent causal cycle
    /// strictly from history (`<= latest_time`), aligns the previous template in time and
    /// amplitude, evaluates overflow-safe band-wise correlation, updates (or freezes on
    /// transient) the adaptive template, and refreshes GCI-anchored pulse localization.
    pub(crate) fn notify_gci(
        &mut self,
        gci_time: f64,
        period_low: f64,
        voicing_confidence: f64,
        gci_confidence: f64,
    ) {
        let Some((gci_int, gci_frac, gci_ceil)) = decompose_gci_time(gci_time) else {
            return;
        };
        if !period_low.is_finite() || period_low <= 0.0 {
            return;
        }

        // Reject duplicate or backward GCI events against the monotonic ordering watermark
        // (preserved even when an earlier cycle extraction failed) and committed/pending state.
        if let Some((seen_int, seen_frac)) = self.latest_seen_gci {
            if cmp_time_parts(gci_int, gci_frac, seen_int, seen_frac) <= Ordering::Equal {
                return;
            }
        }
        if self.has_gci_time
            && cmp_time_parts(gci_int, gci_frac, self.last_gci_int, self.last_gci_frac)
                <= Ordering::Equal
        {
            return;
        }
        if let Some((s_int, s_frac)) = self.seed_gci {
            if cmp_time_parts(gci_int, gci_frac, s_int, s_frac) <= Ordering::Equal {
                return;
            }
        }
        if let Some(pending) = self.pending_gci {
            if cmp_time_parts(gci_int, gci_frac, pending.gci_int, pending.gci_frac)
                <= Ordering::Equal
            {
                return;
            }
        }

        self.latest_seen_gci = Some((gci_int, gci_frac));

        let event = PendingGci {
            gci_int,
            gci_frac,
            gci_ceil,
            period_low: clamp_period(period_low),
            voicing_confidence: sanitize_unit(voicing_confidence),
            gci_confidence: sanitize_unit(gci_confidence),
        };

        // Defer until the GCI coordinate is causally resident in the ring buffer so projection
        // never leaks a sample into itself.
        if !self.has_samples || event.gci_ceil > self.latest_time {
            self.pending_gci = Some(event);
            return;
        }

        self.pending_gci = None;
        self.apply_gci(event);
    }

    /// Processes one low-rate LPC residual sample at strictly monotonic timestamp `time`.
    ///
    /// Out-of-order/duplicate timestamps are rejected without mutating internal state.
    /// Forward timestamp gaps cleanly reset filter, correlation, and template state.
    /// `low_band_mix` is the smoothed weight for routing observed low-band residual,
    /// based on input periodicity at the tracked F0.
    /// Guarantees `out.periodic + out.aperiodic == residual` for all finite inputs.
    pub(crate) fn process_sample(
        &mut self,
        time: u64,
        residual: f64,
        voicing_confidence: f64,
        low_band_mix: f64,
    ) -> SeparatedResidual {
        let residual_finite = residual.is_finite();
        let clean_residual = if residual_finite { residual } else { 0.0 };
        let voicing = sanitize_unit(voicing_confidence);

        // Reject nonmonotonic or duplicate timestamps before mutating crossover or ring buffers.
        if self.has_samples && time <= self.latest_time {
            return SeparatedResidual {
                periodic: 0.0,
                aperiodic: clean_residual,
                periodicity: 0.0,
                transient: 0.0,
            };
        }

        // Reset filter, ring, correlation, and template state on forward timestamp gaps so
        // unwritten samples are never treated as observed zeros and stale state never leaks.
        if self.has_samples && time - self.latest_time > 1 {
            self.reset_on_discontinuity(time);
        }

        let (e_lo, e_hi) = self.crossover.split(clean_residual);
        self.push_ring(time, e_lo, e_hi);

        // Project the strictly causal template (built only from past cycles) onto `time`.
        let (p_lo, p_hi, stale_factor) = self.project_causal_template(time);

        // Compute innovation against per-band gated predictions so steady periodic glottal
        // spikes do not false-trigger transient protection, while unpredicted plosives do.
        let pred_q_lo = if self.has_full_template {
            (self.q_smooth_lo * stale_factor).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let pred_q_hi = if self.has_full_template {
            (self.q_smooth_hi * stale_factor).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let predicted = combine_bands_safe(pred_q_lo, p_lo, pred_q_hi, p_hi).unwrap_or(0.0);
        let raw_abs = clean_residual.abs();
        let innov = clean_residual - predicted;
        let innov_amp = if innov.is_finite() {
            innov.abs().min(raw_abs)
        } else {
            raw_abs
        };

        let one_minus_fast = 1.0 - self.fast_energy_alpha;
        self.fast_input_amp =
            one_minus_fast * self.fast_input_amp + self.fast_energy_alpha * raw_abs;
        if self.fast_input_amp < SUBNORMAL_FLOOR {
            self.fast_input_amp = 0.0;
        }

        self.fast_innov_amp =
            one_minus_fast * self.fast_innov_amp + self.fast_energy_alpha * innov_amp;
        if self.fast_innov_amp < SUBNORMAL_FLOOR {
            self.fast_innov_amp = 0.0;
        }

        // Compare against peak-held amplitude BEFORE updating `slow_peak_amp` with current sample.
        let sample_transient = if !self.has_signal_history {
            if raw_abs > NORM_EPS {
                self.has_signal_history = true;
            }
            0.0
        } else {
            let baseline = self.slow_peak_amp + TRANSIENT_AMP_FLOOR;
            let peak_ratio = innov_amp / baseline;
            let burst_ratio = self.fast_innov_amp / baseline;
            let peak_transient = (peak_ratio - 2.0).clamp(0.0, 1.0);
            let burst_transient = ((burst_ratio - 1.1) / 0.5).clamp(0.0, 1.0);
            peak_transient.max(burst_transient)
        };

        self.transient = (self.transient * self.transient_decay).max(sample_transient);
        if self.transient < 1e-9 {
            self.transient = 0.0;
        }
        self.ring_transient[ring_index(time)] = self.transient;

        self.slow_peak_amp = (self.slow_peak_amp * self.peak_release_decay).max(raw_abs);
        if self.slow_peak_amp < SUBNORMAL_FLOOR {
            self.slow_peak_amp = 0.0;
        }

        // Update smoothed per-band periodicity confidences using continuous confidence gating
        // and smooth monotonic stale/release decay to exact zero.
        let gci_conf = self.gci_confidence.min(self.gci_voicing_confidence);
        let conf_gate = voicing.min(gci_conf);
        let target_q_lo = self.q_corr_lo * conf_gate * stale_factor;
        let target_q_hi = self.q_corr_hi * conf_gate * stale_factor;
        self.q_smooth_lo = smooth_q(
            self.q_smooth_lo,
            target_q_lo,
            self.q_alpha,
            self.q_release_alpha,
        );
        self.q_smooth_hi = smooth_q(
            self.q_smooth_hi,
            target_q_hi,
            self.q_alpha,
            self.q_release_alpha,
        );
        if stale_factor <= 0.0 {
            self.q_smooth_lo = 0.0;
            self.q_smooth_hi = 0.0;
        }

        // Commit the deferred GCI after projecting the previous template, so the
        // cycle-level transient can protect this sample without reprojecting it.
        if let Some(pending) = self.pending_gci {
            if self.latest_time >= pending.gci_ceil {
                self.pending_gci = None;
                self.apply_gci(pending);
            }
        }

        let tr_gate = 1.0 - self.transient;
        let q_lo = (self.q_smooth_lo * stale_factor * tr_gate).clamp(0.0, 1.0);
        let q_hi = (self.q_smooth_hi * stale_factor * tr_gate).clamp(0.0, 1.0);

        let silence_unvoiced = voicing <= 0.0 && raw_abs <= TRANSIENT_AMP_FLOOR;
        if silence_unvoiced {
            self.q_smooth_lo = 0.0;
            self.q_smooth_hi = 0.0;
        }

        let emit_periodic = self.has_full_template && stale_factor > 0.0 && !silence_unvoiced;
        let low_band_mix = sanitize_unit(low_band_mix);
        let observed_low = low_band_mix * tr_gate * e_lo;
        let raw_e_per = if emit_periodic {
            let template_low = (1.0 - low_band_mix) * q_lo * p_lo;
            combine_bands_safe(1.0, observed_low + template_low, q_hi, p_hi)
        } else {
            Some(observed_low)
        };

        // Bound projected periodic energy against local input amplitude. Scaling historical
        // envelope by `voicing` ensures zero-input unvoiced frames never synthesize
        // opposite-polarity periodic/aperiodic pairs even after broad steady waveforms.
        let hist_amp = 0.5 * self.fast_input_amp * voicing;
        let avail_amp = raw_abs.max(hist_amp).max(observed_low.abs());
        let max_per_amp = if avail_amp > f64::MAX / 1.5 {
            f64::MAX
        } else {
            1.5 * avail_amp
        };

        let (out_per, out_aper, out_q) = if let Some(raw_per) = raw_e_per {
            let raw_per_abs = raw_per.abs();
            let e_per = if raw_per_abs > max_per_amp && raw_per_abs > 0.0 {
                if max_per_amp <= 0.0 {
                    0.0
                } else {
                    raw_per.signum() * max_per_amp
                }
            } else {
                raw_per
            };
            let e_aper = clean_residual - e_per;
            let periodicity = if emit_periodic {
                self.weighted_periodicity(q_lo, q_hi)
            } else {
                0.0
            };
            if residual_finite && e_per.is_finite() && e_aper.is_finite() && periodicity.is_finite()
            {
                (e_per, e_aper, periodicity.clamp(0.0, 1.0))
            } else {
                (0.0, clean_residual, 0.0)
            }
        } else {
            (0.0, clean_residual, 0.0)
        };

        // Gate pulse localization on template validity, staleness, periodicity, and active
        // stream voicing state.
        self.pulse_localization = if self.has_full_template && stale_factor > 0.0 {
            (self.raw_pulse_localization * out_q * voicing).clamp(0.0, 1.0)
        } else {
            0.0
        };

        let out_transient = if residual_finite && self.transient.is_finite() {
            self.transient.clamp(0.0, 1.0)
        } else {
            0.0
        };

        SeparatedResidual {
            periodic: out_per,
            aperiodic: out_aper,
            periodicity: out_q,
            transient: out_transient,
        }
    }

    /// Returns the GCI-anchored pulse localization sharpness metric in `[0.0, 1.0]`.
    ///
    /// Values near `1.0` indicate a sharply localized glottal closure pulse near GCI
    /// (favorable for short asymmetric windows and independent pulse relocation);
    /// values near `0.0` indicate diffuse, misaligned, unvoiced, silent, stale, or
    /// uninitialized templates.
    pub(crate) fn pulse_localization(&self) -> f64 {
        self.pulse_localization
    }

    /// Resets all streaming state and zeroes preallocated buffers without reallocating.
    pub(crate) fn reset(&mut self) {
        self.pending_gci = None;
        self.reset_streaming_state();
    }
}

impl CausalPeriodicSeparator {
    fn reset_streaming_state(&mut self) {
        self.crossover.reset();
        self.ring_lo.fill(0.0);
        self.ring_hi.fill(0.0);
        self.ring_transient.fill(0.0);
        self.has_samples = false;
        self.first_time = 0;
        self.latest_time = 0;

        self.tpl_lo.fill(0.0);
        self.tpl_hi.fill(0.0);
        self.curr_lo.fill(0.0);
        self.curr_hi.fill(0.0);
        self.aligned_lo.fill(0.0);
        self.aligned_hi.fill(0.0);
        self.cand_lo.fill(0.0);
        self.cand_hi.fill(0.0);

        self.latest_seen_gci = None;
        self.seed_gci = None;
        self.has_gci_time = false;
        self.last_gci_int = 0;
        self.last_gci_frac = 0.0;
        self.has_seed_template = false;
        self.has_full_template = false;
        self.template_len = 0;
        self.current_period = clamp_period(self.low_sample_rate / 150.0);

        self.rho_bar_lo = 0.0;
        self.rho_bar_hi = 0.0;
        self.q_corr_lo = 0.0;
        self.q_corr_hi = 0.0;
        self.q_smooth_lo = 0.0;
        self.q_smooth_hi = 0.0;
        self.gci_confidence = 0.0;
        self.gci_voicing_confidence = 0.0;
        self.tpl_norm_lo = 0.0;
        self.tpl_norm_hi = 0.0;
        self.prev_cycle_norm = 0.0;

        self.fast_input_amp = 0.0;
        self.fast_innov_amp = 0.0;
        self.slow_peak_amp = 0.0;
        self.has_signal_history = false;
        self.transient = 0.0;
        self.raw_pulse_localization = 0.0;
        self.pulse_localization = 0.0;
    }

    fn reset_on_discontinuity(&mut self, new_time: u64) {
        let kept_pending = self.pending_gci.filter(|p| p.gci_ceil >= new_time);
        self.reset_streaming_state();
        self.pending_gci = kept_pending;
        self.latest_seen_gci = kept_pending.map(|p| (p.gci_int, p.gci_frac));
    }

    fn push_ring(&mut self, time: u64, e_lo: f64, e_hi: f64) {
        if !self.has_samples {
            self.has_samples = true;
            self.first_time = time;
            self.latest_time = time;
        } else {
            self.latest_time = time;
        }

        let idx = ring_index(time);
        self.ring_lo[idx] = e_lo;
        self.ring_hi[idx] = e_hi;
    }

    fn earliest_valid_time(&self) -> u64 {
        self.latest_time
            .saturating_sub((RING_LEN - 1) as u64)
            .max(self.first_time)
    }

    fn read_ring_causal(
        &self,
        ring: &[f64],
        t0: u64,
        frac: f64,
        support_start: u64,
        support_end: u64,
    ) -> Option<f64> {
        if !self.has_samples || !frac.is_finite() || !(0.0..1.0).contains(&frac) {
            return None;
        }
        let earliest = self.earliest_valid_time();
        if support_start < earliest || support_end > self.latest_time || support_start > support_end
        {
            return None;
        }

        // All interpolation tap bounds depend strictly on the cycle's fixed causal support
        // `[support_start, support_end]` (never on `latest_time`), making extraction invariant
        // to confirmed-event notification latency.
        if frac <= 1e-12 {
            if t0 < support_start || t0 > support_end {
                return None;
            }
            return Some(ring[ring_index(t0)]);
        }

        let t1 = t0.checked_add(1)?;
        if frac >= 1.0 - 1e-12 {
            if t1 < support_start || t1 > support_end {
                return None;
            }
            return Some(ring[ring_index(t1)]);
        }

        if t0 < support_start || t1 > support_end {
            return None;
        }

        let y0 = ring[ring_index(t0)];
        let y1 = ring[ring_index(t1)];
        if let (Some(tm1), Some(t2)) = (t0.checked_sub(1), t0.checked_add(2)) {
            if tm1 >= support_start && t2 <= support_end {
                let ym1 = ring[ring_index(tm1)];
                let y2 = ring[ring_index(t2)];
                let val = catmull_rom(ym1, y0, y1, y2, frac);
                if val.is_finite() {
                    return Some(val);
                }
            }
        }
        let lin = (1.0 - frac) * y0 + frac * y1;
        if lin.is_finite() {
            Some(lin)
        } else {
            None
        }
    }

    fn project_causal_template(&self, time: u64) -> (f64, f64, f64) {
        if !self.has_full_template
            || !self.has_gci_time
            || self.template_len == 0
            || self.current_period <= 0.0
        {
            return (0.0, 0.0, 0.0);
        }

        let Some(int_diff) = time.checked_sub(self.last_gci_int) else {
            return (0.0, 0.0, 0.0);
        };
        let max_stale_samples = (2.25 * self.current_period).ceil() as u64 + 2;
        if int_diff > max_stale_samples {
            return (0.0, 0.0, 0.0);
        }

        let dt = (int_diff as f64) - self.last_gci_frac;
        let stale_start = 1.5 * self.current_period;
        let stale_end = 2.25 * self.current_period;
        let stale_factor = if dt <= stale_start {
            1.0
        } else if dt >= stale_end {
            0.0
        } else {
            let u = ((dt - stale_start) / (stale_end - stale_start)).clamp(0.0, 1.0);
            0.5 * (1.0 + (PI * u).cos())
        };

        if stale_factor <= 0.0 {
            return (0.0, 0.0, 0.0);
        }

        let phase = (dt / self.current_period).rem_euclid(1.0);
        let pos = phase * (self.template_len as f64);
        let p_lo = eval_periodic(&self.tpl_lo, self.template_len, pos);
        let p_hi = eval_periodic(&self.tpl_hi, self.template_len, pos);
        (p_lo, p_hi, stale_factor)
    }

    fn weighted_periodicity(&self, q_lo: f64, q_hi: f64) -> f64 {
        let scale = self.tpl_norm_lo.max(self.tpl_norm_hi);
        if scale <= NORM_EPS || !scale.is_finite() {
            return 0.0;
        }
        let n_lo = self.tpl_norm_lo / scale;
        let n_hi = self.tpl_norm_hi / scale;
        let w_lo = n_lo * n_lo;
        let w_hi = n_hi * n_hi;
        let total = w_lo + w_hi;
        if total <= 0.0 || !total.is_finite() {
            0.0
        } else {
            ((w_lo * q_lo + w_hi * q_hi) / total).clamp(0.0, 1.0)
        }
    }

    fn record_seed_gci_if_empty(&mut self, event: PendingGci) {
        if !self.has_seed_template && !self.has_full_template && !self.has_gci_time {
            self.seed_gci = Some((event.gci_int, event.gci_frac));
        }
    }

    fn max_ring_transient_in_cycle(&self, gci_int: u64, gci_frac: f64, cycle_period: f64) -> f64 {
        if !self.has_samples {
            return 0.0;
        }
        let Some((start_t0, _)) = sub_time_parts(gci_int, gci_frac, cycle_period) else {
            return 0.0;
        };
        let end_incl = if gci_frac > 0.0 {
            gci_int
        } else if let Some(prev) = gci_int.checked_sub(1) {
            prev
        } else {
            return 0.0;
        };

        let earliest = self.earliest_valid_time();
        let t_start = start_t0.max(earliest);
        let t_end = end_incl.min(self.latest_time);
        if t_start > t_end {
            return 0.0;
        }

        let mut peak = 0.0_f64;
        for t in t_start..=t_end {
            let v = self.ring_transient[ring_index(t)];
            if v.is_finite() && v > peak {
                peak = v;
            }
        }
        peak
    }

    fn read_ring_pair(
        &self,
        t0: u64,
        frac: f64,
        support_start: u64,
        support_end: u64,
    ) -> Option<(f64, f64)> {
        let lo = self.read_ring_causal(&self.ring_lo, t0, frac, support_start, support_end)?;
        let hi = self.read_ring_causal(&self.ring_hi, t0, frac, support_start, support_end)?;
        if lo.is_finite() && hi.is_finite() {
            Some((lo, hi))
        } else {
            None
        }
    }

    fn apply_gci(&mut self, event: PendingGci) {
        // Use actual inter-GCI interval when consistent with estimated pitch period so the
        // extracted cycle spans [prev_gci, curr_gci) cleanly during glides and vibrato.
        let ref_gci = if self.has_gci_time {
            Some((self.last_gci_int, self.last_gci_frac))
        } else {
            self.seed_gci
        };
        let prev_gci_dt = ref_gci.and_then(|(r_int, r_frac)| {
            diff_time_parts(event.gci_int, event.gci_frac, r_int, r_frac)
        });

        let cycle_period = if let Some(dt) = prev_gci_dt {
            if (0.75 * event.period_low..=1.25 * event.period_low).contains(&dt) {
                clamp_period(dt)
            } else {
                event.period_low
            }
        } else {
            event.period_low
        };

        let n = (cycle_period.round() as usize).clamp(MIN_TEMPLATE_LEN, MAX_TEMPLATE_LEN);
        let step = cycle_period / (n as f64);

        let support_start = match sub_time_parts(event.gci_int, event.gci_frac, cycle_period) {
            Some((start, _)) => start,
            None => {
                self.record_seed_gci_if_empty(event);
                return;
            }
        };
        let support_end = event.gci_ceil;

        // Extract ONE coherent causal cycle [gci_time - cycle_period, gci_time) normalized onto
        // phase [0, 1) using fixed cycle-bounded support `[support_start, support_end]`.
        // If extraction fails, do not commit updated phase/period/confidence.
        for m in 0..n {
            let tau = (m as f64) * step;
            let rel_back = (cycle_period - tau).max(0.0);
            let Some((t0, frac)) = sub_time_parts(event.gci_int, event.gci_frac, rel_back) else {
                self.record_seed_gci_if_empty(event);
                return;
            };
            let Some((lo, hi)) = self.read_ring_pair(t0, frac, support_start, support_end) else {
                self.record_seed_gci_if_empty(event);
                return;
            };
            self.curr_lo[m] = lo;
            self.curr_hi[m] = hi;
        }

        let norm_curr_lo = slice_l2_norm(&self.curr_lo[..n]);
        let norm_curr_hi = slice_l2_norm(&self.curr_hi[..n]);
        let norm_curr_total = norm_curr_lo.hypot(norm_curr_hi);
        if !norm_curr_lo.is_finite() || !norm_curr_hi.is_finite() || !norm_curr_total.is_finite() {
            return;
        }

        let cycle_peak_transient =
            self.max_ring_transient_in_cycle(event.gci_int, event.gci_frac, cycle_period);

        // If the previous template/seed already expired past the stale cutoff, start fresh
        // instead of correlating against a long-stale template.
        let has_prior_cycle = self.has_seed_template || self.has_full_template;
        let stale_gap = match prev_gci_dt {
            Some(dt) => dt >= 2.25 * self.current_period,
            None => true,
        };
        let prior_is_stale = has_prior_cycle && self.has_gci_time && stale_gap;

        if !has_prior_cycle || prior_is_stale {
            // Do not seed the periodic template from a high-transient onset burst.
            if cycle_peak_transient >= 0.5 {
                if prior_is_stale {
                    self.clear_template_state();
                }
                self.record_seed_gci_if_empty(event);
                self.pulse_localization = 0.0;
                return;
            }

            if prior_is_stale {
                self.clear_template_state();
            }

            // Quarantine the cold-start seed candidate (`has_seed_template = true`,
            // `has_full_template = false`) so isolated impulses never activate projection
            // until a subsequent cycle confirms periodicity via independent correlation.
            self.last_gci_int = event.gci_int;
            self.last_gci_frac = event.gci_frac;
            self.has_gci_time = true;
            self.seed_gci = None;
            self.current_period = cycle_period;
            self.gci_confidence = event.gci_confidence;
            self.gci_voicing_confidence = event.voicing_confidence;

            self.tpl_lo[..n].copy_from_slice(&self.curr_lo[..n]);
            self.tpl_hi[..n].copy_from_slice(&self.curr_hi[..n]);
            self.template_len = n;
            self.has_seed_template = true;
            self.has_full_template = false;
            self.tpl_norm_lo = norm_curr_lo;
            self.tpl_norm_hi = norm_curr_hi;
            self.prev_cycle_norm = norm_curr_total;
            self.update_raw_pulse_localization();
            self.pulse_localization = 0.0;
            return;
        }

        // Time-align previous templates P_{k-1} to the current cycle length `n` into scratch
        // buffers before mutating any committed state.
        let prev_n = self.template_len;
        resample_periodic(&self.tpl_lo[..prev_n], &mut self.aligned_lo[..n]);
        resample_periodic(&self.tpl_hi[..prev_n], &mut self.aligned_hi[..n]);
        if !all_finite(&self.aligned_lo[..n]) || !all_finite(&self.aligned_hi[..n]) {
            return;
        }

        let (rho_lo, raw_gain_lo) = scaled_corr_and_gain(&self.curr_lo[..n], &self.aligned_lo[..n]);
        let (rho_hi, raw_gain_hi) = scaled_corr_and_gain(&self.curr_hi[..n], &self.aligned_hi[..n]);
        let rho_total = scaled_sum_corr(
            &self.curr_lo[..n],
            &self.curr_hi[..n],
            &self.aligned_lo[..n],
            &self.aligned_hi[..n],
        );

        // Detect cycle-level energy spike + low correlation (plosive / onset transient).
        let prev_norm_base = self.prev_cycle_norm + TRANSIENT_AMP_FLOOR * (n as f64).sqrt();
        let amp_jump = norm_curr_total / prev_norm_base;
        let energy_jump = if amp_jump.is_finite() {
            (amp_jump * amp_jump).min(1e6)
        } else {
            1e6
        };
        let cycle_transient = if energy_jump > 3.5 && rho_total < 0.5 {
            ((energy_jump - 3.5) / 4.5).clamp(0.0, 1.0) * (1.0 - rho_total.max(0.0))
        } else {
            0.0
        };

        let transient_for_update = cycle_peak_transient.max(cycle_transient);

        let norm_prev_lo = slice_l2_norm(&self.aligned_lo[..n]);
        let norm_prev_hi = slice_l2_norm(&self.aligned_hi[..n]);
        let norm_prev_total = norm_prev_lo.hypot(norm_prev_hi);
        let replace_unconfirmed_seed = !self.has_full_template
            && transient_for_update < 0.5
            && norm_prev_total > NORM_EPS
            && norm_curr_total < 0.5 * norm_prev_total
            && rho_total < 0.5;
        if replace_unconfirmed_seed {
            self.transient = self.transient.max(cycle_transient);
            self.last_gci_int = event.gci_int;
            self.last_gci_frac = event.gci_frac;
            self.has_gci_time = true;
            self.seed_gci = None;
            self.current_period = cycle_period;
            self.gci_confidence = event.gci_confidence;
            self.gci_voicing_confidence = event.voicing_confidence;

            self.tpl_lo[..n].copy_from_slice(&self.curr_lo[..n]);
            self.tpl_hi[..n].copy_from_slice(&self.curr_hi[..n]);
            self.template_len = n;
            self.has_seed_template = true;
            self.has_full_template = false;
            self.tpl_norm_lo = norm_curr_lo;
            self.tpl_norm_hi = norm_curr_hi;
            self.prev_cycle_norm = norm_curr_total;
            self.rho_bar_lo = 0.0;
            self.rho_bar_hi = 0.0;
            self.q_corr_lo = 0.0;
            self.q_corr_hi = 0.0;
            self.update_raw_pulse_localization();
            self.pulse_localization = 0.0;
            return;
        }

        // Amplitude-align previous templates via bounded MMSE projection gain when correlated.
        let gain_lo = if rho_lo > 0.2 {
            raw_gain_lo.clamp(0.5, 2.0)
        } else {
            1.0
        };
        let gain_hi = if rho_hi > 0.2 {
            raw_gain_hi.clamp(0.5, 2.0)
        } else {
            1.0
        };

        let prev_period = self.current_period;
        if transient_for_update >= 0.5 {
            // Freeze template ingestion on high-transient bursts so contaminated plosives are
            // never copied into P_k, preserving the clean time-aligned prior template P_{k-1}.
            self.cand_lo[..n].copy_from_slice(&self.aligned_lo[..n]);
            self.cand_hi[..n].copy_from_slice(&self.aligned_hi[..n]);
        } else {
            // Adaptive smoothing factor lambda_k in [0.0, 0.75]: high in steady voiced speech
            // (2–4 cycle memory), drops toward 0 on non-transient pitch or timbre changes.
            let pitch_rel_change = (cycle_period - prev_period).abs() / prev_period.max(1.0);
            let pitch_stability = (1.0 - 4.0 * pitch_rel_change).clamp(0.3, 1.0);
            let lambda_base_lo =
                MAX_LAMBDA * ((rho_lo - 0.2) / 0.7).clamp(0.0, 1.0) * pitch_stability;
            let lambda_base_hi =
                MAX_LAMBDA * ((rho_hi - 0.2) / 0.7).clamp(0.0, 1.0) * pitch_stability;

            // Smoothly down-weight ingestion as transient rises toward the freeze threshold.
            let ingest_scale = (1.0 - 2.0 * transient_for_update).clamp(0.0, 1.0);
            let ingest_lo = (1.0 - lambda_base_lo) * ingest_scale;
            let ingest_hi = (1.0 - lambda_base_hi) * ingest_scale;
            let keep_lo = 1.0 - ingest_lo;
            let keep_hi = 1.0 - ingest_hi;
            let eff_gain_lo = 1.0 + ingest_scale * (gain_lo - 1.0);
            let eff_gain_hi = 1.0 + ingest_scale * (gain_hi - 1.0);

            for m in 0..n {
                let prev_lo = eff_gain_lo * self.aligned_lo[m];
                let prev_hi = eff_gain_hi * self.aligned_hi[m];
                self.cand_lo[m] = ingest_lo * self.curr_lo[m] + keep_lo * prev_lo;
                self.cand_hi[m] = ingest_hi * self.curr_hi[m] + keep_hi * prev_hi;
            }
        }

        // Validate all candidate template bins and norms are finite BEFORE committing phase,
        // confidence, or template storage.
        if !all_finite(&self.cand_lo[..n]) || !all_finite(&self.cand_hi[..n]) {
            return;
        }
        let cand_norm_lo = slice_l2_norm(&self.cand_lo[..n]);
        let cand_norm_hi = slice_l2_norm(&self.cand_hi[..n]);
        if !cand_norm_lo.is_finite() || !cand_norm_hi.is_finite() {
            return;
        }

        self.transient = self.transient.max(cycle_transient);
        self.last_gci_int = event.gci_int;
        self.last_gci_frac = event.gci_frac;
        self.has_gci_time = true;
        self.seed_gci = None;
        self.current_period = cycle_period;
        self.gci_confidence = event.gci_confidence;
        self.gci_voicing_confidence = event.voicing_confidence;

        self.tpl_lo[..n].copy_from_slice(&self.cand_lo[..n]);
        self.tpl_hi[..n].copy_from_slice(&self.cand_hi[..n]);
        self.template_len = n;
        self.tpl_norm_lo = cand_norm_lo;
        self.tpl_norm_hi = cand_norm_hi;
        if transient_for_update < 0.5 {
            self.prev_cycle_norm = norm_curr_total;
        }

        // Update signed correlation EMAs (zero-mean on white noise so noise does not accumulate
        // positive bias) and map to per-band periodicity confidence q_corr_b in [0, 1].
        if transient_for_update >= 0.5 {
            let atten = (1.0 - transient_for_update).clamp(0.0, 1.0);
            self.rho_bar_lo *= atten;
            self.rho_bar_hi *= atten;
            self.q_smooth_lo *= atten;
            self.q_smooth_hi *= atten;
        } else {
            self.rho_bar_lo =
                ((1.0 - RHO_EMA_ALPHA) * self.rho_bar_lo + RHO_EMA_ALPHA * rho_lo).clamp(-1.0, 1.0);
            self.rho_bar_hi =
                ((1.0 - RHO_EMA_ALPHA) * self.rho_bar_hi + RHO_EMA_ALPHA * rho_hi).clamp(-1.0, 1.0);
        }

        let n_eff_lo = (cycle_period * self.lo_bw_fraction).max(4.0);
        let n_eff_hi = (cycle_period * self.hi_bw_fraction).max(4.0);
        let rho_low_lo = (1.8 / n_eff_lo.sqrt()).clamp(0.25, 0.55);
        let rho_low_hi = (1.8 / n_eff_hi.sqrt()).clamp(0.25, 0.55);
        let rho_high_lo = (rho_low_lo + 0.45).min(0.88);
        let rho_high_hi = (rho_low_hi + 0.45).min(0.88);

        self.q_corr_lo = map_corr_to_q(self.rho_bar_lo, rho_low_lo, rho_high_lo);
        self.q_corr_hi = map_corr_to_q(self.rho_bar_hi, rho_low_hi, rho_high_hi);

        // Promote quarantined seed to active template only once periodicity is confirmed by
        // independent correlation on a clean subsequent cycle.
        if !self.has_full_template
            && transient_for_update < 0.5
            && (self.q_corr_lo > 0.0 || self.q_corr_hi > 0.0)
        {
            self.has_full_template = true;
        }

        // Refresh raw template localization without exposing ungated localization from notify_gci;
        // live gated localization is emitted strictly by `process_sample`.
        self.update_raw_pulse_localization();
        if !self.has_full_template {
            self.pulse_localization = 0.0;
        } else {
            self.pulse_localization = self.pulse_localization.min(self.raw_pulse_localization);
        }
    }

    fn clear_template_state(&mut self) {
        self.has_seed_template = false;
        self.has_full_template = false;
        self.rho_bar_lo = 0.0;
        self.rho_bar_hi = 0.0;
        self.q_corr_lo = 0.0;
        self.q_corr_hi = 0.0;
        self.q_smooth_lo = 0.0;
        self.q_smooth_hi = 0.0;
        self.prev_cycle_norm = 0.0;
        self.raw_pulse_localization = 0.0;
        self.pulse_localization = 0.0;
    }

    fn update_raw_pulse_localization(&mut self) {
        let n = self.template_len;
        if (!self.has_full_template && !self.has_seed_template) || n == 0 {
            self.raw_pulse_localization = 0.0;
            return;
        }

        let max_comp = slice_max_abs(&self.tpl_lo[..n]).max(slice_max_abs(&self.tpl_hi[..n]));
        if max_comp <= NORM_EPS || !max_comp.is_finite() {
            self.raw_pulse_localization = 0.0;
            return;
        }

        let inv = 1.0 / max_comp;
        let near_radius = ((0.15 * n as f64).round() as usize).clamp(1, (n / 2).max(1));
        let mut total_energy = 0.0_f64;
        let mut near_energy = 0.0_f64;
        let mut near_bins = 0usize;
        let mut near_peak_abs = 0.0_f64;

        for m in 0..n {
            let s = self.tpl_lo[m] * inv + self.tpl_hi[m] * inv;
            if !s.is_finite() {
                self.raw_pulse_localization = 0.0;
                return;
            }
            let sq = s * s;
            total_energy += sq;

            let cyclic_dist = m.min(n - m);
            if cyclic_dist <= near_radius {
                near_energy += sq;
                near_bins += 1;
                near_peak_abs = near_peak_abs.max(s.abs());
            }
        }

        if total_energy <= NORM_EPS || !total_energy.is_finite() {
            self.raw_pulse_localization = 0.0;
            return;
        }

        let baseline_fraction = (near_bins as f64) / (n as f64);
        let concentration = near_energy / total_energy;
        let concentration_norm = if baseline_fraction < 0.999 {
            ((concentration - baseline_fraction) / (1.0 - baseline_fraction)).clamp(0.0, 1.0)
        } else {
            0.0
        };

        // Anchor crest factor strictly to the GCI-local peak and gate by GCI concentration so
        // off-GCI impulses half a period away cannot score high.
        let rms = (total_energy / (n as f64)).sqrt();
        let near_crest = if rms > 1e-15 {
            near_peak_abs / rms
        } else {
            0.0
        };
        let near_crest_norm = ((near_crest - 2.0) / 5.0).clamp(0.0, 1.0);

        self.raw_pulse_localization =
            (concentration_norm * (0.65 + 0.35 * near_crest_norm)).clamp(0.0, 1.0);
    }
}

#[inline]
fn ring_index(time: u64) -> usize {
    (time & (RING_MASK as u64)) as usize
}

#[inline]
fn clamp_period(period: f64) -> f64 {
    period.clamp(MIN_TEMPLATE_LEN as f64, MAX_TEMPLATE_LEN as f64)
}

#[inline]
fn sanitize_unit(x: f64) -> f64 {
    if x.is_finite() {
        x.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn map_corr_to_q(rho_bar: f64, rho_low: f64, rho_high: f64) -> f64 {
    let span = rho_high - rho_low;
    if span <= 0.0 || !rho_bar.is_finite() {
        0.0
    } else {
        ((rho_bar - rho_low) / span).clamp(0.0, 1.0)
    }
}

#[inline]
fn smooth_q(curr: f64, target: f64, attack_alpha: f64, release_alpha: f64) -> f64 {
    if target >= curr {
        let next = curr + attack_alpha * (target - curr);
        if next < 1e-12 {
            0.0
        } else {
            next.clamp(0.0, 1.0)
        }
    } else {
        let mut next = curr + release_alpha * (target - curr);
        if target <= 0.0 {
            next -= RELEASE_STEP_FLOOR;
        }
        if next <= 0.0 {
            0.0
        } else {
            next.min(1.0)
        }
    }
}

fn decompose_gci_time(gci_time: f64) -> Option<(u64, f64, u64)> {
    if !gci_time.is_finite() || !(0.0..=MAX_F64_TIME).contains(&gci_time) {
        return None;
    }
    let floored = gci_time.floor();
    let gci_int = floored as u64;
    let mut gci_frac = gci_time - floored;
    if gci_frac < 0.0 {
        gci_frac = 0.0;
    } else if gci_frac >= 1.0 {
        let next = gci_int.checked_add(1)?;
        return Some((next, 0.0, next));
    }
    let gci_ceil = if gci_frac > 0.0 {
        gci_int.checked_add(1)?
    } else {
        gci_int
    };
    Some((gci_int, gci_frac, gci_ceil))
}

#[inline]
fn cmp_time_parts(a_int: u64, a_frac: f64, b_int: u64, b_frac: f64) -> Ordering {
    a_int.cmp(&b_int).then_with(|| a_frac.total_cmp(&b_frac))
}

#[inline]
fn diff_time_parts(a_int: u64, a_frac: f64, b_int: u64, b_frac: f64) -> Option<f64> {
    let int_diff = a_int.checked_sub(b_int)?;
    if int_diff > (RING_LEN as u64) {
        return None;
    }
    let dt = (int_diff as f64) + (a_frac - b_frac);
    if dt > 0.0 && dt.is_finite() {
        Some(dt)
    } else {
        None
    }
}

#[inline]
fn sub_time_parts(gci_int: u64, gci_frac: f64, rel_back: f64) -> Option<(u64, f64)> {
    if !rel_back.is_finite() || rel_back < 0.0 {
        return None;
    }
    let delta = gci_frac - rel_back;
    let floor_delta = delta.floor();
    if !floor_delta.is_finite() || floor_delta > 0.0 {
        return None;
    }
    let back_int = (-floor_delta) as u64;
    let t0 = gci_int.checked_sub(back_int)?;
    let mut frac = delta - floor_delta;
    if frac >= 1.0 {
        return Some((t0.checked_add(1)?, 0.0));
    }
    if frac < 0.0 {
        frac = 0.0;
    }
    Some((t0, frac))
}

#[inline]
fn slice_max_abs(xs: &[f64]) -> f64 {
    let mut max_val = 0.0_f64;
    for &x in xs {
        let a = x.abs();
        if a.is_finite() && a > max_val {
            max_val = a;
        }
    }
    max_val
}

#[inline]
fn slice_l2_norm(xs: &[f64]) -> f64 {
    let scale = slice_max_abs(xs);
    if scale <= NORM_EPS || !scale.is_finite() {
        return 0.0;
    }
    let inv = 1.0 / scale;
    let mut sum_sq = 0.0_f64;
    for &x in xs {
        let s = x * inv;
        sum_sq += s * s;
    }
    let norm = scale * sum_sq.sqrt();
    if norm.is_finite() {
        norm
    } else {
        scale
    }
}

fn scaled_corr_and_gain(xs: &[f64], ys: &[f64]) -> (f64, f64) {
    let sx = slice_max_abs(xs);
    let sy = slice_max_abs(ys);
    if sx <= NORM_EPS || sy <= NORM_EPS || !sx.is_finite() || !sy.is_finite() {
        return (0.0, 1.0);
    }
    let inv_x = 1.0 / sx;
    let inv_y = 1.0 / sy;
    let mut sum_xx = 0.0_f64;
    let mut sum_yy = 0.0_f64;
    let mut sum_xy = 0.0_f64;
    for (&x, &y) in xs.iter().zip(ys.iter()) {
        let ux = x * inv_x;
        let uy = y * inv_y;
        sum_xx += ux * ux;
        sum_yy += uy * uy;
        sum_xy += ux * uy;
    }
    let denom = (sum_xx * sum_yy).sqrt();
    let rho = if denom > 0.0 && denom.is_finite() {
        (sum_xy / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let gain = if sum_yy > 0.0 && sum_yy.is_finite() {
        let g = (sum_xy / sum_yy) * (sx / sy);
        if g.is_finite() {
            g
        } else {
            1.0
        }
    } else {
        1.0
    };
    (rho, gain)
}

#[inline]
fn all_finite(xs: &[f64]) -> bool {
    xs.iter().all(|x| x.is_finite())
}

#[inline]
fn combine_bands_safe(q_lo: f64, p_lo: f64, q_hi: f64, p_hi: f64) -> Option<f64> {
    if !q_lo.is_finite() || !p_lo.is_finite() || !q_hi.is_finite() || !p_hi.is_finite() {
        return None;
    }
    let a = q_lo * p_lo;
    let b = q_hi * p_hi;
    let sum = a + b;
    if sum.is_finite() {
        Some(sum)
    } else {
        None
    }
}

fn scaled_sum_corr(x_lo: &[f64], x_hi: &[f64], y_lo: &[f64], y_hi: &[f64]) -> f64 {
    let sx = slice_max_abs(x_lo).max(slice_max_abs(x_hi));
    let sy = slice_max_abs(y_lo).max(slice_max_abs(y_hi));
    if sx <= NORM_EPS || sy <= NORM_EPS || !sx.is_finite() || !sy.is_finite() {
        return 0.0;
    }
    let inv_x = 1.0 / sx;
    let inv_y = 1.0 / sy;
    let mut sum_xx = 0.0_f64;
    let mut sum_yy = 0.0_f64;
    let mut sum_xy = 0.0_f64;
    let x_pairs = x_lo.iter().zip(x_hi.iter());
    let y_pairs = y_lo.iter().zip(y_hi.iter());
    for ((&xl, &xh), (&yl, &yh)) in x_pairs.zip(y_pairs) {
        let ux = xl * inv_x + xh * inv_x;
        let uy = yl * inv_y + yh * inv_y;
        sum_xx += ux * ux;
        sum_yy += uy * uy;
        sum_xy += ux * uy;
    }
    let denom = (sum_xx * sum_yy).sqrt();
    if denom > 0.0 && denom.is_finite() {
        (sum_xy / denom).clamp(-1.0, 1.0)
    } else {
        0.0
    }
}

#[inline]
fn catmull_rom(ym1: f64, y0: f64, y1: f64, y2: f64, u: f64) -> f64 {
    let u2 = u * u;
    let u3 = u2 * u;
    0.5 * ((2.0 * y0)
        + (-ym1 + y1) * u
        + (2.0 * ym1 - 5.0 * y0 + 4.0 * y1 - y2) * u2
        + (-ym1 + 3.0 * y0 - 3.0 * y1 + y2) * u3)
}

#[inline]
fn eval_periodic(buf: &[f64], len: usize, pos: f64) -> f64 {
    if len == 0 {
        return 0.0;
    }
    if len == 1 {
        return buf[0];
    }

    let len_f = len as f64;
    let mut wrapped = pos.rem_euclid(len_f);
    if wrapped >= len_f || !wrapped.is_finite() {
        wrapped = 0.0;
    }

    let base = wrapped.floor();
    let idx0 = (base as usize) % len;
    let frac = wrapped - base;
    if frac <= 1e-12 {
        return buf[idx0];
    }

    let idx1 = (idx0 + 1) % len;
    if len < 4 {
        return (1.0 - frac) * buf[idx0] + frac * buf[idx1];
    }

    let idx_m1 = if idx0 == 0 { len - 1 } else { idx0 - 1 };
    let idx2 = (idx0 + 2) % len;
    let val = catmull_rom(buf[idx_m1], buf[idx0], buf[idx1], buf[idx2], frac);
    if val.is_finite() {
        val
    } else {
        (1.0 - frac) * buf[idx0] + frac * buf[idx1]
    }
}

fn resample_periodic(src: &[f64], dst: &mut [f64]) {
    let src_len = src.len();
    let dst_len = dst.len();
    if src_len == 0 || dst_len == 0 {
        dst.fill(0.0);
        return;
    }
    if src_len == dst_len {
        dst.copy_from_slice(src);
        return;
    }

    let scale = (src_len as f64) / (dst_len as f64);
    for (m, out) in dst.iter_mut().enumerate() {
        *out = eval_periodic(src, src_len, (m as f64) * scale);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Deterministic xorshift64 PRNG producing zero-mean samples in `[-1.0, 1.0]`.
    struct TestRng(u64);

    impl TestRng {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }

        fn next_unit_signed(&mut self) -> f64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            let u = (x >> 11) as f64 * (1.0 / ((1u64 << 53) as f64));
            2.0 * u - 1.0
        }
    }

    /// Generates a glottal-like excitation pulse sample at phase offset `offset` within `period`.
    fn glottal_pulse_sample(offset: usize, period: usize) -> f64 {
        if offset == 0 {
            1.0
        } else if offset <= 12 {
            let k = offset as f64;
            0.6 * (-0.35 * k).exp() * (0.7 * k).cos()
        } else if offset + 4 >= period {
            let dist = (period - offset) as f64;
            -0.12 * (1.0 - dist / 4.0)
        } else {
            0.0
        }
    }

    /// Smooth continuous-phase glottal pulse on phase `phi in [0, 1)` for fractional GCI tests.
    fn continuous_glottal_pulse(phi: f64) -> f64 {
        let p = phi.rem_euclid(1.0);
        let dist = if p <= 0.5 { p } else { p - 1.0 };
        let x = dist / 0.05;
        let main = (-(x * x)).exp();
        let ring = if p < 0.35 {
            let env = (p / 0.02).min(1.0) * (-p / 0.06).exp();
            0.35 * env * (2.0 * PI * 6.0 * p).sin()
        } else {
            0.0
        };
        main + ring
    }

    #[test]
    fn constructor_validates_low_sample_rate() {
        for invalid in [
            0.0,
            -24_000.0,
            15_999.9,
            26_000.1,
            48_000.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert!(
                CausalPeriodicSeparator::new(invalid).is_err(),
                "expected Err for low_sample_rate={invalid}"
            );
        }

        for valid in [16_000.0, 22_050.0, 24_000.0, 26_000.0] {
            assert!(
                CausalPeriodicSeparator::new(valid).is_ok(),
                "expected Ok for low_sample_rate={valid}"
            );
        }
    }

    #[test]
    fn confident_f0_routes_low_band_before_the_gci_template_is_ready() {
        let mut sep = CausalPeriodicSeparator::new(24_000.0).unwrap();
        let mut fundamental_leak = 0.0;
        let mut high_band_retained = 0.0;
        let mut frames = 0;
        for t in 0..2400 {
            let fundamental = (2.0 * PI * t as f64 / 160.0).sin();
            let high = if t % 2 == 0 { 1.0 } else { -1.0 };
            let residual = 0.2 * fundamental + 0.03 * high;
            let out = sep.process_sample(t, residual, 0.8, 1.0);
            assert!((out.periodic + out.aperiodic - residual).abs() < 1e-15);
            if t >= 800 {
                fundamental_leak += out.aperiodic * fundamental;
                high_band_retained += out.aperiodic * high;
                frames += 1;
            }
        }
        assert!(fundamental_leak.abs() * 2.0 / f64::from(frames) < 0.01);
        assert!((high_band_retained / f64::from(frames) - 0.03).abs() < 1e-6);
        assert_eq!(sep.pulse_localization(), 0.0);
    }

    #[test]
    fn exact_reconstruction_invariant() {
        let fs = 24_000.0;
        let period = 200usize;
        let total_samples = period * 10;

        // 1. Periodic pulses
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..total_samples {
            let r = glottal_pulse_sample(t % period, period);
            let out = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            assert!(
                (out.periodic + out.aperiodic - r).abs() < 1e-12,
                "periodic reconstruction mismatch at t={t}"
            );
            assert!((0.0..=1.0).contains(&out.periodicity));
            assert!((0.0..=1.0).contains(&out.transient));
        }

        // 2. White noise
        sep.reset();
        let mut rng = TestRng::new(0x1234_5678_9abc_def0);
        for t in 0..total_samples {
            let r = rng.next_unit_signed();
            let out = sep.process_sample(t as u64, r, 0.8, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 0.8, 0.9);
            }
            assert!(
                (out.periodic + out.aperiodic - r).abs() < 1e-12,
                "noise reconstruction mismatch at t={t}"
            );
        }

        // 3. Mixed pulse + noise
        sep.reset();
        for t in 0..total_samples {
            let r = glottal_pulse_sample(t % period, period) + 0.05 * rng.next_unit_signed();
            let out = sep.process_sample(t as u64, r, 0.95, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 0.95, 0.95);
            }
            assert!(
                (out.periodic + out.aperiodic - r).abs() < 1e-12,
                "mixed reconstruction mismatch at t={t}"
            );
        }

        // 4. Plosive burst on top of steady pulses
        sep.reset();
        for t in 0..total_samples {
            let mut r = 0.5 * glottal_pulse_sample(t % period, period);
            if (1060..1072).contains(&t) {
                r += 4.0 * rng.next_unit_signed();
            }
            let out = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            assert!(
                (out.periodic + out.aperiodic - r).abs() < 1e-12,
                "plosive reconstruction mismatch at t={t}"
            );
        }

        // 5. Pure silence and active voiced -> noise -> silence -> voiced transitions
        sep.reset();
        for t in 0..(period * 16) {
            let cycle = t / period;
            let pulse = glottal_pulse_sample(t % period, period);
            let is_gci = t % period == 0;
            let (r, v, send_gci) = if cycle < 2 {
                (0.0, 0.0, false)
            } else if cycle < 7 {
                (pulse, 1.0, is_gci)
            } else if cycle < 10 {
                (0.6 * rng.next_unit_signed(), 0.5, is_gci)
            } else if cycle < 13 {
                (0.0, 0.0, false)
            } else {
                (pulse, 1.0, is_gci)
            };
            let out = sep.process_sample(t as u64, r, v, 0.0);
            if send_gci {
                sep.notify_gci(t as f64, period as f64, v, 0.95);
            }
            assert!(
                (out.periodic + out.aperiodic - r).abs() < 1e-12,
                "transition reconstruction mismatch at t={t}"
            );
            assert!((0.0..=1.0).contains(&out.periodicity));
            assert!((0.0..=1.0).contains(&out.transient));
        }
    }

    #[test]
    fn steady_periodic_signal_separation_120hz_and_250hz() {
        let fs = 24_000.0;
        for f0 in [120.0_f64, 250.0_f64] {
            let period = (fs / f0).round() as usize;
            let total_cycles = 10;
            let mut sep = CausalPeriodicSeparator::new(fs).unwrap();

            let mut cycle3_end_q = 0.0;
            let mut cycle4_q_sum = 0.0;
            let mut cycle4_end_q = 0.0;
            let mut cycle4_total_e = 0.0;
            let mut cycle4_per_e = 0.0;
            let mut steady_total_e = 0.0;
            let mut steady_per_e = 0.0;
            let mut steady_q_sum = 0.0;
            let mut steady_count = 0usize;

            for t in 0..(period * total_cycles) {
                let r = glottal_pulse_sample(t % period, period);
                let out = sep.process_sample(t as u64, r, 1.0, 0.0);
                if t % period == 0 {
                    sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
                }

                // 3rd cycle (0-indexed cycle 2): acquisition begins strongly.
                if t == period * 3 - 1 {
                    cycle3_end_q = out.periodicity;
                }
                // 4th cycle (0-indexed cycle 3): directly verify 3-4 cycle acquisition window.
                if (period * 3..period * 4).contains(&t) {
                    cycle4_q_sum += out.periodicity;
                    cycle4_total_e += r * r;
                    cycle4_per_e += out.periodic * out.periodic;
                    if t == period * 4 - 1 {
                        cycle4_end_q = out.periodicity;
                    }
                }
                // Steady state (cycles 4..10).
                if t >= period * 4 {
                    steady_total_e += r * r;
                    steady_per_e += out.periodic * out.periodic;
                    steady_q_sum += out.periodicity;
                    steady_count += 1;
                }
            }

            let cycle4_avg_q = cycle4_q_sum / (period as f64);
            let cycle4_capture = cycle4_per_e / cycle4_total_e;
            let steady_avg_q = steady_q_sum / (steady_count as f64);
            let steady_capture = steady_per_e / steady_total_e;

            assert!(
                cycle3_end_q > 0.55,
                "f0={f0} Hz: expected cycle-3 acquisition q > 0.55, got {cycle3_end_q:.4}"
            );
            assert!(
                cycle4_avg_q > 0.80,
                "f0={f0} Hz: expected cycle-4 avg q > 0.80, got {cycle4_avg_q:.4}"
            );
            assert!(
                cycle4_end_q > 0.90,
                "f0={f0} Hz: expected cycle-4 end q > 0.90, got {cycle4_end_q:.4}"
            );
            assert!(
                cycle4_capture > 0.45,
                "f0={f0} Hz: expected cycle-4 capture > 0.45, got {cycle4_capture:.4}"
            );
            assert!(
                steady_avg_q > 0.85,
                "f0={f0} Hz: expected steady avg periodicity > 0.85, got {steady_avg_q:.4}"
            );
            assert!(
                steady_capture > 0.85,
                "f0={f0} Hz: expected steady periodic capture > 0.85, got {steady_capture:.4}"
            );
            assert!(
                sep.pulse_localization() > 0.60,
                "f0={f0} Hz: expected high pulse localization, got {:.4}",
                sep.pulse_localization()
            );
        }
    }

    #[test]
    fn white_noise_and_fricative_preservation() {
        let fs = 24_000.0;
        let total_samples = 4800;

        // Case A: unvoiced white noise (voicing_confidence = 0.0)
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut rng = TestRng::new(0xfeed_face_cafe_babe);
        let mut total_energy = 0.0;
        let mut aperiodic_energy = 0.0;
        let mut q_sum = 0.0;

        for t in 0..total_samples {
            let r = rng.next_unit_signed();
            let out = sep.process_sample(t as u64, r, 0.0, 0.0);
            if t % 200 == 0 {
                sep.notify_gci(t as f64, 200.0, 0.0, 0.5);
            }
            total_energy += r * r;
            aperiodic_energy += out.aperiodic * out.aperiodic;
            q_sum += out.periodicity;
        }
        assert!(q_sum / (total_samples as f64) < 0.01);
        assert!(aperiodic_energy / total_energy > 0.99);

        // Case B: white noise with erroneously high voicing_confidence = 0.8 and dummy GCIs
        for period in [200usize, 96usize] {
            sep.reset();
            let mut rng = TestRng::new(0x0123_4567_89ab_cdef ^ (period as u64));
            let mut tot = 0.0;
            let mut aper = 0.0;
            let mut per = 0.0;
            let mut q_acc = 0.0;

            for t in 0..total_samples {
                let r = rng.next_unit_signed();
                let out = sep.process_sample(t as u64, r, 0.8, 0.0);
                if t % period == 0 {
                    sep.notify_gci(t as f64, period as f64, 0.8, 0.9);
                }
                tot += r * r;
                aper += out.aperiodic * out.aperiodic;
                per += out.periodic * out.periodic;
                q_acc += out.periodicity;
            }

            let avg_q = q_acc / (total_samples as f64);
            let aper_ratio = aper / tot;
            let per_ratio = per / tot;
            assert!(
                avg_q < 0.15,
                "dummy period={period}: expected low q on white noise, got {avg_q:.4}"
            );
            assert!(
                aper_ratio > 0.85,
                "dummy period={period}: expected > 85% noise power in aperiodic, got {aper_ratio:.4}"
            );
            assert!(
                per_ratio < 0.15,
                "dummy period={period}: expected < 15% noise leak into periodic, got {per_ratio:.4}"
            );
        }

        // Case C: already-voiced lock -> falsely-voiced white noise transition
        sep.reset();
        let period = 200usize;
        let mut rng = TestRng::new(0x9988_7766_5544_3322);
        let mut voiced_q_sum = 0.0;
        let mut voiced_count = 0usize;
        let mut noise_tot = 0.0;
        let mut noise_aper = 0.0;
        let mut noise_per = 0.0;
        let mut noise_q_sum = 0.0;
        let mut noise_count = 0usize;

        for t in 0..(period * 16) {
            let in_voiced = t < period * 6;
            let r = if in_voiced {
                glottal_pulse_sample(t % period, period)
            } else {
                rng.next_unit_signed()
            };
            let v = if in_voiced { 1.0 } else { 0.8 };
            let out = sep.process_sample(t as u64, r, v, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, v, 0.95);
            }
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);

            if (period * 4..period * 6).contains(&t) {
                voiced_q_sum += out.periodicity;
                voiced_count += 1;
            } else if t >= period * 8 {
                noise_tot += r * r;
                noise_aper += out.aperiodic * out.aperiodic;
                noise_per += out.periodic * out.periodic;
                noise_q_sum += out.periodicity;
                noise_count += 1;
            }
        }

        assert!(voiced_q_sum / (voiced_count as f64) > 0.85);
        assert!(
            noise_q_sum / (noise_count as f64) < 0.15,
            "expected unlock on falsely-voiced noise, got {:.4}",
            noise_q_sum / (noise_count as f64)
        );
        assert!(noise_aper / noise_tot > 0.85);
        assert!(noise_per / noise_tot < 0.15);
    }

    #[test]
    fn mixed_voiced_and_breathy_noise_separation() {
        let fs = 24_000.0;
        let period = 200usize;
        let total_cycles = 14;
        let eval_start = period * 5;

        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut rng = TestRng::new(0xdead_beef_1337_4242);

        let mut pulse_energy = 0.0;
        let mut noise_energy = 0.0;
        let mut per_pulse_dot = 0.0;
        let mut per_noise_err_energy = 0.0;
        let mut aper_noise_dot = 0.0;
        let mut aper_energy = 0.0;

        for t in 0..(period * total_cycles) {
            let pulse = glottal_pulse_sample(t % period, period);
            // Uniform [-1, 1] has RMS 1/sqrt(3) ~= 0.577; scale to ~0.04 RMS breathy noise.
            let noise = 0.07 * rng.next_unit_signed();
            let r = pulse + noise;

            let out = sep.process_sample(t as u64, r, 0.95, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 0.95, 0.95);
            }
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);

            if t >= eval_start {
                pulse_energy += pulse * pulse;
                noise_energy += noise * noise;
                per_pulse_dot += out.periodic * pulse;
                let per_err = out.periodic - pulse;
                per_noise_err_energy += per_err * per_err;
                aper_noise_dot += out.aperiodic * noise;
                aper_energy += out.aperiodic * out.aperiodic;
            }
        }

        let pulse_capture = per_pulse_dot / pulse_energy;
        let noise_preserve = aper_noise_dot / noise_energy;
        assert!(
            pulse_capture > 0.75,
            "expected periodic output to capture > 75% of clean pulse, got {pulse_capture:.4}"
        );
        assert!(
            per_noise_err_energy < 0.5 * noise_energy,
            "expected periodic component to suppress breathy noise floor: err={per_noise_err_energy:.4}, noise={noise_energy:.4}"
        );
        assert!(
            noise_preserve > 0.80,
            "expected aperiodic component to preserve noise floor, got {noise_preserve:.4}"
        );
        assert!(
            aper_energy > 0.75 * noise_energy,
            "expected aperiodic energy to preserve noise floor: aper={aper_energy:.4}, noise={noise_energy:.4}"
        );
    }

    #[test]
    fn cycle_extraction_is_coherent_across_delays_fractional_gcis_and_glides() {
        let fs = 24_000.0;
        let period = 200usize;

        // 1. Delayed GCI on a linear ramp must extract ONE coherent cycle [0, 200), never
        //    splicing post-GCI samples [200..=204] with pre-GCI samples [5..199].
        let mut imm = CausalPeriodicSeparator::new(fs).unwrap();
        let mut delayed4 = CausalPeriodicSeparator::new(fs).unwrap();
        let mut delayed30 = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..=230 {
            let r = (t as f64) / (period as f64);
            let _ = imm.process_sample(t as u64, r, 1.0, 0.0);
            let _ = delayed4.process_sample(t as u64, r, 1.0, 0.0);
            let _ = delayed30.process_sample(t as u64, r, 1.0, 0.0);
            if t == 200 {
                imm.notify_gci(200.0, 200.0, 1.0, 1.0);
            }
            if t == 204 {
                delayed4.notify_gci(200.0, 200.0, 1.0, 1.0);
            }
            if t == 230 {
                delayed30.notify_gci(200.0, 200.0, 1.0, 1.0);
            }
        }
        assert!(delayed4.has_seed_template);
        assert!(!delayed4.has_full_template);
        assert_eq!(delayed4.template_len, period);
        for m in 0..period {
            let v_imm = imm.tpl_lo[m] + imm.tpl_hi[m];
            let v_d4 = delayed4.tpl_lo[m] + delayed4.tpl_hi[m];
            let v_d30 = delayed30.tpl_lo[m] + delayed30.tpl_hi[m];
            let expected = (m as f64) / (period as f64);
            assert!(
                (v_d4 - expected).abs() < 1e-12,
                "delayed4 cycle bin {m}: expected {expected}, got {v_d4}"
            );
            assert_eq!(v_imm.to_bits(), v_d4.to_bits());
            assert_eq!(v_imm.to_bits(), v_d30.to_bits());
        }

        // 2. Fractional GCI extraction is bit-identical across confirmation delays, including
        //    GCI 200.999 / period 200.6 when future sample 202 changes between t = 201 and t = 215.
        let mut frac_early = CausalPeriodicSeparator::new(fs).unwrap();
        let mut frac_late = CausalPeriodicSeparator::new(fs).unwrap();
        let mut frac_perturbed = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..=220 {
            let phase = (t as f64) / 200.6;
            let r = (2.0 * PI * phase).sin() + 0.4 * (6.0 * PI * phase).cos();
            let r_pert = if t == 202 { 50.0 } else { r };
            let _ = frac_early.process_sample(t as u64, r, 1.0, 0.0);
            let _ = frac_late.process_sample(t as u64, r, 1.0, 0.0);
            let _ = frac_perturbed.process_sample(t as u64, r_pert, 1.0, 0.0);
            if t == 201 {
                frac_early.notify_gci(200.999, 200.6, 1.0, 1.0);
            }
            if t == 215 {
                frac_late.notify_gci(200.999, 200.6, 1.0, 1.0);
                frac_perturbed.notify_gci(200.999, 200.6, 1.0, 1.0);
            }
        }
        assert!(frac_early.has_seed_template);
        assert!(frac_late.has_seed_template);
        assert!(frac_perturbed.has_seed_template);
        assert_eq!(frac_early.template_len, 201);
        for m in 0..201 {
            assert_eq!(
                frac_early.tpl_lo[m].to_bits(),
                frac_late.tpl_lo[m].to_bits()
            );
            assert_eq!(
                frac_early.tpl_hi[m].to_bits(),
                frac_late.tpl_hi[m].to_bits()
            );
            assert_eq!(
                frac_early.tpl_lo[m].to_bits(),
                frac_perturbed.tpl_lo[m].to_bits()
            );
            assert_eq!(
                frac_early.tpl_hi[m].to_bits(),
                frac_perturbed.tpl_hi[m].to_bits()
            );
        }

        // 3. Pitch glide with fractional GCIs and 6-sample confirmation delay.
        let mut glide_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut gcis = Vec::new();
        let mut g = 0.25_f64;
        for k in 0..11 {
            let p = 160.0 + 1.5 * (k as f64);
            gcis.push((g, p));
            g += p;
        }
        let total_t = g.ceil() as usize;
        let mut next_notify = 0usize;
        let mut eval_tot = 0.0;
        let mut eval_per = 0.0;
        let mut eval_q = 0.0;
        let mut eval_n = 0usize;
        let eval_start_t = gcis[5].0.ceil() as usize;

        for t in 0..total_t {
            let tf = t as f64;
            let mut seg = 0usize;
            while seg + 1 < gcis.len() && tf >= gcis[seg + 1].0 {
                seg += 1;
            }
            let (g_start, p_cur) = gcis[seg];
            let r = continuous_glottal_pulse((tf - g_start) / p_cur);
            let out = glide_sep.process_sample(t as u64, r, 1.0, 0.0);
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);

            while next_notify < gcis.len() && (t as f64) >= gcis[next_notify].0 + 6.0 {
                let (gt, gp) = gcis[next_notify];
                glide_sep.notify_gci(gt, gp, 1.0, 1.0);
                next_notify += 1;
            }

            if t >= eval_start_t {
                eval_tot += r * r;
                eval_per += out.periodic * out.periodic;
                eval_q += out.periodicity;
                eval_n += 1;
            }
        }
        assert!(
            eval_q / (eval_n as f64) > 0.75,
            "glide avg q too low: {:.4}",
            eval_q / (eval_n as f64)
        );
        assert!(
            eval_per / eval_tot > 0.75,
            "glide capture too low: {:.4}",
            eval_per / eval_tot
        );
    }

    #[test]
    fn deferred_gci_transient_blocks_observed_low_band_on_the_confirming_sample() {
        let period = 160;
        let burst_start = 4 * period;
        let confirmation_time = burst_start + period;
        let mut deferred = CausalPeriodicSeparator::new(24_000.0).unwrap();
        let mut control = CausalPeriodicSeparator::new(24_000.0).unwrap();

        for time in 0..confirmation_time {
            let phase = 2.0 * PI * (time % period) as f64 / period as f64;
            // A louder, inverted cycle raises the cycle-level transient on confirmation.
            let amplitude = if time <= burst_start { 0.2 } else { -0.8 };
            let residual = amplitude * phase.cos();
            for separator in [&mut deferred, &mut control] {
                separator.process_sample(time as u64, residual, 1.0, 1.0);
                if time % period == 0 {
                    separator.notify_gci(time as f64, period as f64, 1.0, 1.0);
                }
            }
        }
        assert!(deferred.has_full_template);

        deferred.notify_gci(confirmation_time as f64 - 0.25, period as f64, 1.0, 1.0);
        assert!(deferred.pending_gci.is_some());
        let residual = 0.2;
        let control_out = control.process_sample(confirmation_time as u64, residual, 1.0, 1.0);
        assert!(control_out.transient < 1.0);
        assert!(control_out.periodic.abs() > 0.01);

        let out = deferred.process_sample(confirmation_time as u64, residual, 1.0, 1.0);
        assert!(deferred.pending_gci.is_none());
        assert_eq!(out.transient, 1.0);
        assert_eq!(out.periodic, 0.0);
        assert_eq!(out.aperiodic, residual);
    }

    #[test]
    fn strong_transient_stays_aperiodic_with_full_observed_low_band_mix() {
        let period = 160;
        let burst_time = 8 * period + 36;
        let mut sep = CausalPeriodicSeparator::new(24_000.0).unwrap();
        for time in 0..burst_time {
            let residual = 0.2 * glottal_pulse_sample(time % period, period);
            sep.process_sample(time as u64, residual, 1.0, 1.0);
            if time % period == 0 {
                sep.notify_gci(time as f64, period as f64, 1.0, 1.0);
            }
        }
        assert!(sep.has_full_template);

        let burst = 1.0;
        let out = sep.process_sample(burst_time as u64, burst, 1.0, 1.0);
        assert_eq!(out.transient, 1.0);
        assert_eq!(out.periodic, 0.0);
        assert_eq!(out.aperiodic, burst);
    }

    #[test]
    fn plosive_onset_and_mid_vowel_transient_protection() {
        let fs = 24_000.0;

        // 1. Mid-vowel bursts with both slow (200) and fast (96) periods, immediate and delayed
        //    GCI confirmations, compared directly against an uncontaminated control.
        for (period, delay) in [(200usize, 0usize), (200, 18), (96, 0), (96, 12)] {
            let burst_offset = period / 3;
            let burst_start = period * 6 + burst_offset;
            let burst_end = burst_start + 10;
            let ghost1_start = burst_start + period;
            let ghost1_end = burst_end + period;
            let ghost2_start = burst_start + period * 2;
            let ghost2_end = burst_end + period * 2;
            let total_samples = period * 10;

            let mut burst_sep = CausalPeriodicSeparator::new(fs).unwrap();
            let mut ctrl_sep = CausalPeriodicSeparator::new(fs).unwrap();
            let mut rng = TestRng::new(0x55aa_1234_9988_7766 ^ (period as u64));

            let mut max_burst_transient = 0.0_f64;
            let mut burst_total_energy = 0.0;
            let mut burst_aper_energy = 0.0;
            let mut burst_per_energy = 0.0;
            let mut max_ghost1_diff = 0.0_f64;
            let mut max_ghost2_diff = 0.0_f64;

            for t in 0..total_samples {
                let clean = 0.5 * glottal_pulse_sample(t % period, period);
                let mut r_burst = clean;
                if (burst_start..burst_end).contains(&t) {
                    let sign = if rng.next_unit_signed() >= 0.0 {
                        1.0
                    } else {
                        -1.0
                    };
                    r_burst += 3.5 * sign;
                }

                let out_b = burst_sep.process_sample(t as u64, r_burst, 1.0, 0.0);
                let out_c = ctrl_sep.process_sample(t as u64, clean, 1.0, 0.0);
                if t >= delay && (t - delay) % period == 0 {
                    let gci_t = (t - delay) as f64;
                    burst_sep.notify_gci(gci_t, period as f64, 1.0, 1.0);
                    ctrl_sep.notify_gci(gci_t, period as f64, 1.0, 1.0);
                }
                assert!((out_b.periodic + out_b.aperiodic - r_burst).abs() < 1e-12);

                if (burst_start..burst_end).contains(&t) {
                    max_burst_transient = max_burst_transient.max(out_b.transient);
                    burst_total_energy += r_burst * r_burst;
                    burst_aper_energy += out_b.aperiodic * out_b.aperiodic;
                    burst_per_energy += out_b.periodic * out_b.periodic;
                } else if (ghost1_start..ghost1_end).contains(&t) {
                    max_ghost1_diff = max_ghost1_diff.max((out_b.periodic - out_c.periodic).abs());
                } else if (ghost2_start..ghost2_end).contains(&t) {
                    max_ghost2_diff = max_ghost2_diff.max((out_b.periodic - out_c.periodic).abs());
                }
            }

            assert!(
                max_burst_transient > 0.5,
                "period={period} delay={delay}: expected transient > 0.5, got {max_burst_transient:.4}"
            );
            assert!(
                burst_aper_energy / burst_total_energy > 0.90,
                "period={period} delay={delay}: expected > 90% burst energy in aperiodic"
            );
            assert!(
                burst_per_energy / burst_total_energy < 0.10,
                "period={period} delay={delay}: expected < 10% burst energy in periodic"
            );
            assert!(
                max_ghost1_diff < 1e-6,
                "period={period} delay={delay}: ghost1 leaked into template: {max_ghost1_diff:.6e}"
            );
            assert!(
                max_ghost2_diff < 1e-6,
                "period={period} delay={delay}: ghost2 leaked into template: {max_ghost2_diff:.6e}"
            );
        }

        // 2. Onset burst in cycle 0 must reject seeding and produce zero ghost projection.
        let period = 200usize;
        let mut onset_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut rng = TestRng::new(0x1122_3344_5566_7788);
        let mut ghost_energy = 0.0;
        let mut steady_q_sum = 0.0;
        let mut steady_n = 0usize;

        for t in 0..(period * 9) {
            let mut r = 0.5 * glottal_pulse_sample(t % period, period);
            if (60..70).contains(&t) {
                let sign = if rng.next_unit_signed() >= 0.0 {
                    1.0
                } else {
                    -1.0
                };
                r += 3.5 * sign;
            }
            let out = onset_sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                onset_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
                if t == period {
                    assert!(
                        !onset_sep.has_seed_template && !onset_sep.has_full_template,
                        "seeding should be rejected on high-transient onset cycle"
                    );
                }
            }
            if t >= period && (60..70).contains(&(t % period)) {
                ghost_energy += out.periodic * out.periodic;
            }
            if t >= period * 5 {
                steady_q_sum += out.periodicity;
                steady_n += 1;
            }
        }
        assert!(
            ghost_energy < 1e-12,
            "expected zero ghost projection after onset burst, got {ghost_energy:.6e}"
        );
        assert!(steady_q_sum / (steady_n as f64) > 0.85);

        // 3. Cold-start burst from absolute silence at offset 60..70 before clean vowel cycles.
        let mut cold_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut cold_ghost = 0.0;
        for t in 0..(period * 8) {
            let r = if t < period {
                if (60..70).contains(&t) {
                    let sign = if rng.next_unit_signed() >= 0.0 {
                        1.0
                    } else {
                        -1.0
                    };
                    3.5 * sign
                } else {
                    0.0
                }
            } else {
                0.5 * glottal_pulse_sample(t % period, period)
            };
            let out = cold_sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                cold_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            if t >= period && (60..70).contains(&(t % period)) {
                cold_ghost += out.periodic * out.periodic;
            }
        }
        assert!(
            cold_ghost < 1e-12,
            "expected zero ghost projection after cold-start onset burst, got {cold_ghost:.6e}"
        );
    }

    #[test]
    fn stale_decay_is_monotonic_and_voiced_to_unvoiced_release_is_bounded() {
        let fs = 24_000.0;
        let period = 200usize;
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();

        // Lock onto steady periodic signal for 6 cycles (last GCI at t = 1000).
        for t in 0..(period * 6) {
            let r = glottal_pulse_sample(t % period, period);
            let _ = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }

        // Stop sending GCIs for 3 periods; verify smooth monotonic decay to EXACT 0.0 by 2.25T.
        let last_gci = period * 5;
        let stale_start = last_gci + (period * 3) / 2;
        let stale_end = last_gci + (period * 9) / 4;
        let mut prev_q = 1.0;
        let mut max_step = 0.0_f64;

        for t in (period * 6)..(period * 9) {
            let out = sep.process_sample(t as u64, 0.0, 1.0, 0.0);
            assert!(out.periodic.abs() < 0.05);
            assert!(out.aperiodic.abs() < 0.05);
            if t >= stale_start {
                if t > stale_start {
                    assert!(
                        out.periodicity <= prev_q + 1e-12,
                        "non-monotonic stale decay at t={t}: {} > {}",
                        out.periodicity,
                        prev_q
                    );
                    max_step = max_step.max((prev_q - out.periodicity).abs());
                }
                prev_q = out.periodicity;
            }
            if t >= stale_end {
                assert!(
                    out.periodicity == 0.0,
                    "expected exact 0.0 at stale cutoff t={t}"
                );
                assert_eq!(out.periodic, 0.0);
                assert_eq!(out.aperiodic, 0.0);
                assert_eq!(sep.pulse_localization(), 0.0);
            }
        }
        assert!(
            max_step < 0.03,
            "expected smooth stale decay without step jump, max_step={max_step:.4}"
        );

        // Voiced-to-unvoiced drop to silence right on a predicted GCI (t = period * 6).
        sep.reset();
        for t in 0..(period * 6) {
            let r = glottal_pulse_sample(t % period, period);
            let _ = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        let first_unvoiced = sep.process_sample((period * 6) as u64, 0.0, 0.0, 0.0);
        assert_eq!(first_unvoiced.periodic, 0.0);
        assert_eq!(first_unvoiced.aperiodic, 0.0);
        assert_eq!(first_unvoiced.periodicity, 0.0);
        assert_eq!(sep.pulse_localization(), 0.0);

        // Broad unit cosine -> sudden zero-input unvoiced frame must never synthesize
        // opposite-polarity periodic/aperiodic pairs or expose stale localization.
        sep.reset();
        for t in 0..(period * 6) {
            let r = (2.0 * PI * (t as f64) / (period as f64)).cos();
            let _ = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        let cos_drop = sep.process_sample((period * 6) as u64, 0.0, 0.0, 0.0);
        assert_eq!(cos_drop.periodic, 0.0);
        assert_eq!(cos_drop.aperiodic, 0.0);
        assert_eq!(cos_drop.periodicity, 0.0);
        assert_eq!(sep.pulse_localization(), 0.0);
        // Even a GCI notification while unvoiced must not expose ungated pulse localization.
        sep.notify_gci((period * 6) as f64, period as f64, 1.0, 1.0);
        assert_eq!(sep.pulse_localization(), 0.0);

        // Allow smooth release (5 ms = 120 samples), then verify exact passthrough.
        for k in 1..=120 {
            let _ = sep.process_sample((period * 6 + k) as u64, 0.0, 0.0, 0.0);
        }
        let after_release = sep.process_sample((period * 6 + 121) as u64, 0.35, 0.0, 0.0);
        assert_eq!(after_release.periodic, 0.0);
        assert_eq!(after_release.aperiodic, 0.35);
        assert_eq!(after_release.periodicity, 0.0);
        assert_eq!(sep.pulse_localization(), 0.0);

        // Continuous voicing_confidence & gci_confidence gating (not binary >0).
        let mut q_levels = Vec::new();
        for conf in [0.0_f64, 0.4, 0.8, 1.0] {
            sep.reset();
            let mut last_q = 0.0;
            for t in 0..(period * 7) {
                let r = glottal_pulse_sample(t % period, period);
                let out = sep.process_sample(t as u64, r, conf, 0.0);
                if t % period == 0 {
                    sep.notify_gci(t as f64, period as f64, conf, conf);
                }
                last_q = out.periodicity;
            }
            q_levels.push(last_q);
        }
        assert_eq!(q_levels[0], 0.0);
        assert!(q_levels[1] > 0.25 && q_levels[1] < 0.55);
        assert!(q_levels[2] > q_levels[1] + 0.2);
        assert!(q_levels[3] > q_levels[2] + 0.1);

        // Verify reset() matches a freshly constructed separator bit-for-bit.
        sep.reset();
        let mut fresh = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..(period * 6) {
            let r = glottal_pulse_sample(t % period, period);
            let a = sep.process_sample(t as u64, r, 1.0, 0.0);
            let b = fresh.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
                fresh.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            assert_eq!(a.periodic.to_bits(), b.periodic.to_bits());
            assert_eq!(a.aperiodic.to_bits(), b.aperiodic.to_bits());
            assert_eq!(a.periodicity.to_bits(), b.periodicity.to_bits());
            assert_eq!(a.transient.to_bits(), b.transient.to_bits());
        }
    }

    #[test]
    fn discontinuities_nonmonotonic_gci_ordering_and_large_u64_origins() {
        let fs = 24_000.0;
        let period = 200usize;

        // 1. Out-of-order / duplicate process_sample timestamps after ring wrap must never
        //    overwrite ring slots or corrupt state.
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..=4096u64 {
            let r = glottal_pulse_sample((t as usize) % period, period);
            let _ = sep.process_sample(t, r, 1.0, 0.0);
            if t % (period as u64) == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        let slot0_lo = sep.ring_lo[0];
        let slot0_hi = sep.ring_hi[0];
        for (bad_t, bad_r) in [(0u64, 999.0), (4096u64, 888.0), (2000u64, 777.0)] {
            let out = sep.process_sample(bad_t, bad_r, 1.0, 0.0);
            assert_eq!(out.periodic, 0.0);
            assert_eq!(out.aperiodic, bad_r);
            assert_eq!(out.periodicity, 0.0);
        }
        assert_eq!(sep.latest_time, 4096);
        assert_eq!(sep.ring_lo[0].to_bits(), slot0_lo.to_bits());
        assert_eq!(sep.ring_hi[0].to_bits(), slot0_hi.to_bits());

        // 2. Forward timestamp gaps cleanly reset crossover, correlation, and template state.
        for gap_target in [4150u64, 15_000u64] {
            let out = sep.process_sample(gap_target, 0.5, 1.0, 0.0);
            assert!(!sep.has_seed_template && !sep.has_full_template);
            assert_eq!(out.periodic, 0.0);
            assert_eq!(out.aperiodic, 0.5);
            assert_eq!(out.periodicity, 0.0);
            assert_eq!(sep.pulse_localization(), 0.0);
            sep.notify_gci(gap_target as f64, period as f64, 1.0, 1.0);
            assert!(!sep.has_seed_template && !sep.has_full_template);
        }

        // 3. Failed cycle extraction must never commit phase/period, revive a stale template,
        //    or allow a subsequent older (yet causally resident) backward event to be accepted.
        let mut stale_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let short_p = 60usize;
        for t in 1000..1240u64 {
            let r = glottal_pulse_sample(((t - 1000) as usize) % short_p, short_p);
            let _ = stale_sep.process_sample(t, r, 1.0, 0.0);
            if (t - 1000) % (short_p as u64) == 0 {
                stale_sep.notify_gci(t as f64, short_p as f64, 1.0, 1.0);
            }
        }
        assert!(stale_sep.has_full_template);
        assert_eq!(stale_sep.last_gci_int, 1180);
        for t in 1240..=1330u64 {
            let _ = stale_sep.process_sample(t, 0.0, 1.0, 0.0);
        }
        // 1330 - 450 = 880 < first_time (1000), so extraction fails; watermark still advances.
        stale_sep.notify_gci(1330.0, 450.0, 1.0, 1.0);
        assert_eq!(stale_sep.last_gci_int, 1180);
        assert_eq!(stale_sep.current_period, short_p as f64);
        // Subsequent backward event at 1300.0 (< 1330.0) has resident support [1240, 1300),
        // yet must be rejected by the ordering watermark.
        stale_sep.notify_gci(1300.0, short_p as f64, 1.0, 1.0);
        assert_eq!(stale_sep.last_gci_int, 1180);
        assert_eq!(stale_sep.current_period, short_p as f64);
        let after_fail = stale_sep.process_sample(1331, 0.25, 1.0, 0.0);
        assert_eq!(after_fail.periodic, 0.0);
        assert_eq!(after_fail.periodicity, 0.0);

        // 4. Duplicate and backward notify_gci events are rejected.
        let mut ord_sep = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..600u64 {
            let r = glottal_pulse_sample((t as usize) % period, period);
            let _ = ord_sep.process_sample(t, r, 1.0, 0.0);
            if t % (period as u64) == 0 {
                ord_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        assert_eq!(ord_sep.last_gci_int, 400);
        ord_sep.notify_gci(400.0, 150.0, 0.1, 0.1);
        ord_sep.notify_gci(350.0, 150.0, 0.1, 0.1);
        assert_eq!(ord_sep.last_gci_int, 400);
        assert_eq!(ord_sep.current_period, period as f64);
        assert_eq!(ord_sep.gci_confidence, 1.0);

        // 5. Large u64 origin (2^40) preserves exact sub-sample precision and separation.
        let origin = 1u64 << 40;
        let mut big_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut tot_e = 0.0;
        let mut per_e = 0.0;
        let mut q_sum = 0.0;
        let mut count = 0usize;
        for dt in 0..(period * 8) {
            let t = origin + (dt as u64);
            let phase = ((dt as f64) - 0.25) / (period as f64);
            let r = continuous_glottal_pulse(phase);
            let out = big_sep.process_sample(t, r, 1.0, 0.0);
            if dt >= 1 && (dt - 1) % period == 0 {
                let gci = ((origin + (dt - 1) as u64) as f64) + 0.25;
                big_sep.notify_gci(gci, period as f64, 1.0, 1.0);
            }
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);
            if dt >= period * 4 {
                tot_e += r * r;
                per_e += out.periodic * out.periodic;
                q_sum += out.periodicity;
                count += 1;
            }
        }
        assert!(q_sum / (count as f64) > 0.85);
        assert!(per_e / tot_e > 0.85);

        // 6. Near u64::MAX must never panic or overflow.
        let mut max_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let start = u64::MAX - 250;
        for t in start..=u64::MAX {
            let r = glottal_pulse_sample(((t - start) as usize) % period, period);
            let out = max_sep.process_sample(t, r, 1.0, 0.0);
            max_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            assert!(out.periodic.is_finite());
            assert!(out.aperiodic.is_finite());
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);
        }
    }

    #[test]
    fn pulse_localization_gci_anchoring_and_gating() {
        let fs = 24_000.0;
        let period = 200usize;

        // 1. Sharp GCI-aligned pulse -> high localization.
        let mut aligned = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..(period * 7) {
            let r = glottal_pulse_sample(t % period, period);
            let _ = aligned.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                aligned.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        assert!(
            aligned.pulse_localization() > 0.65,
            "expected high GCI-aligned localization, got {:.4}",
            aligned.pulse_localization()
        );

        // 2. Sharp off-GCI pulse half a period away -> low localization (must not score 0.35).
        let mut off_gci = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..(period * 7) {
            let r = glottal_pulse_sample((t + period / 2) % period, period);
            let _ = off_gci.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                off_gci.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        assert!(
            off_gci.pulse_localization() < 0.05,
            "expected low off-GCI localization, got {:.4}",
            off_gci.pulse_localization()
        );

        // 3. Diffuse / white noise -> low localization.
        let mut noisy = CausalPeriodicSeparator::new(fs).unwrap();
        let mut rng = TestRng::new(0xabcd_ef01_2345_6789);
        for t in 0..(period * 10) {
            let r = rng.next_unit_signed();
            let _ = noisy.process_sample(t as u64, r, 0.8, 0.0);
            if t % period == 0 {
                noisy.notify_gci(t as f64, period as f64, 0.8, 0.9);
            }
        }
        assert!(
            noisy.pulse_localization() < 0.10,
            "expected low diffuse/noisy localization, got {:.4}",
            noisy.pulse_localization()
        );

        // 4. Silence -> exact 0.0.
        let mut silent = CausalPeriodicSeparator::new(fs).unwrap();
        assert_eq!(silent.pulse_localization(), 0.0);
        for t in 0..(period * 6) {
            let _ = silent.process_sample(t as u64, 0.0, 1.0, 0.0);
            if t % period == 0 {
                silent.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
        }
        assert_eq!(silent.pulse_localization(), 0.0);

        // 5. Stale loss decays pulse_localization smoothly to exact 0.0.
        let stale_start = period * 6 + (period * 3) / 2;
        let stale_end = period * 6 + (period * 9) / 4;
        let mut prev_loc = aligned.pulse_localization();
        for t in (period * 7)..(period * 10) {
            let _ = aligned.process_sample(t as u64, 0.0, 1.0, 0.0);
            let loc = aligned.pulse_localization();
            if t >= stale_start {
                if t > stale_start {
                    assert!(loc <= prev_loc + 1e-12);
                }
                prev_loc = loc;
            }
            if t >= stale_end {
                assert_eq!(loc, 0.0);
            }
        }
        assert_eq!(aligned.pulse_localization(), 0.0);
    }

    #[test]
    fn overflow_safe_correlation_and_finite_domain_sanitization() {
        let fs = 24_000.0;
        let period = 200usize;

        // 1. Large finite values (1e155) must never overflow normalized_corr or energy sums.
        for scale in [1e155_f64, 1e-12_f64] {
            let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
            let mut q_sum = 0.0;
            let mut count = 0usize;
            let mut tot_norm_sq = 0.0;
            let mut per_norm_sq = 0.0;
            let inv_scale = 1.0 / scale;

            for t in 0..(period * 8) {
                let r = scale * glottal_pulse_sample(t % period, period);
                let out = sep.process_sample(t as u64, r, 1.0, 0.0);
                if t % period == 0 {
                    sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
                }
                assert!(out.periodic.is_finite());
                assert!(out.aperiodic.is_finite());
                assert!(out.periodicity.is_finite());
                assert!(out.transient.is_finite());
                assert!(
                    (out.periodic + out.aperiodic - r).abs() <= 1e-12 * r.abs().max(scale),
                    "scale={scale:e}: reconstruction mismatch at t={t}"
                );

                if t >= period * 4 {
                    let rs = r * inv_scale;
                    let ps = out.periodic * inv_scale;
                    tot_norm_sq += rs * rs;
                    per_norm_sq += ps * ps;
                    q_sum += out.periodicity;
                    count += 1;
                }
            }
            assert!(
                q_sum / (count as f64) > 0.75,
                "scale={scale:e}: expected avg q > 0.75, got {:.4}",
                q_sum / (count as f64)
            );
            assert!(
                per_norm_sq / tot_norm_sq > 0.80,
                "scale={scale:e}: expected capture > 0.80, got {:.4}",
                per_norm_sq / tot_norm_sq
            );
            assert!(sep.pulse_localization() > 0.60);
        }

        // 2. NaN / Inf inputs are sanitized and the separator recovers cleanly.
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut recovery_q = 0.0;
        let mut recovery_tot = 0.0;
        let mut recovery_per = 0.0;
        let mut recovery_n = 0usize;

        for t in 0..(period * 12) {
            let (r, v) = match t {
                1005 => (f64::NAN, 1.0),
                1006 => (f64::INFINITY, f64::NAN),
                1007 => (f64::NEG_INFINITY, f64::INFINITY),
                _ => (glottal_pulse_sample(t % period, period), 1.0),
            };
            let out = sep.process_sample(t as u64, r, v, 0.0);
            assert!(out.periodic.is_finite());
            assert!(out.aperiodic.is_finite());
            assert!(out.periodicity.is_finite());
            assert!(out.transient.is_finite());
            if r.is_finite() {
                assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);
            }
            if t == 1005 {
                sep.notify_gci(f64::NAN, 200.0, 1.0, 1.0);
                sep.notify_gci(1005.0, f64::INFINITY, 1.0, 1.0);
            } else if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }

            if t >= period * 8 {
                recovery_tot += r * r;
                recovery_per += out.periodic * out.periodic;
                recovery_q += out.periodicity;
                recovery_n += 1;
            }
        }
        assert!(recovery_q / (recovery_n as f64) > 0.80);
        assert!(recovery_per / recovery_tot > 0.80);

        // 3. Extreme finite residuals near f64::MAX must never produce NaN/Inf or corrupt state.
        let mut extreme_sep = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..(period * 4) {
            let r = if t % 2 == 0 { 1e307 } else { -1e307 };
            let out = extreme_sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                extreme_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            assert!(out.periodic.is_finite());
            assert!(out.aperiodic.is_finite());
            assert!(out.periodicity.is_finite());
            assert!(out.transient.is_finite());
            assert!((out.periodic + out.aperiodic - r).abs() <= 1e-12 * r.abs());
        }
    }

    #[test]
    fn cold_start_isolated_impulse_stays_quarantined() {
        let fs = 24_000.0;
        let period = 200usize;

        // Case A: isolated impulse at t = 0 followed by silence and GCI 200 only.
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();
        for t in 0..(period * 4) {
            let r = if t == 0 { 1.0 } else { 0.0 };
            let out = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t == 0 || t == period {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            assert!(!sep.has_full_template);
            assert_eq!(out.periodic, 0.0);
            assert_eq!(out.aperiodic, r);
            assert_eq!(out.periodicity, 0.0);
            assert_eq!(sep.pulse_localization(), 0.0);
        }

        // Case B: isolated impulse at t = 0 followed by silence and repeated dummy GCIs.
        sep.reset();
        for t in 0..(period * 5) {
            let r = if t == 0 { 1.0 } else { 0.0 };
            let out = sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            assert!(!sep.has_full_template);
            assert_eq!(out.periodic, 0.0);
            assert_eq!(out.aperiodic, r);
            assert_eq!(out.periodicity, 0.0);
            assert_eq!(sep.pulse_localization(), 0.0);
        }
    }

    #[test]
    fn vibrato_amplitude_timbre_changes_and_rate_limits() {
        let fs = 24_000.0;

        // 1. Fractional GCI/period + vibrato proves time-aligned template resampling.
        let mut vib_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut gcis = Vec::new();
        let mut g = 0.4_f64;
        for k in 0..16 {
            let p = 160.0 + 6.0 * (0.20 * (k as f64)).sin();
            gcis.push((g, p));
            g += p;
        }
        let total_t = g.ceil() as usize;
        let eval_start = gcis[5].0.ceil() as usize;
        let mut next_gci = 0usize;
        let mut tot_e = 0.0;
        let mut per_e = 0.0;
        let mut q_sum = 0.0;
        let mut count = 0usize;

        for t in 0..total_t {
            let tf = t as f64;
            let mut seg = 0usize;
            while seg + 1 < gcis.len() && tf >= gcis[seg + 1].0 {
                seg += 1;
            }
            let (g_start, p_cur) = gcis[seg];
            let r = continuous_glottal_pulse((tf - g_start) / p_cur);
            let out = vib_sep.process_sample(t as u64, r, 1.0, 0.0);
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);

            while next_gci < gcis.len() && (t as f64) >= gcis[next_gci].0 {
                let (gt, gp) = gcis[next_gci];
                vib_sep.notify_gci(gt, gp, 1.0, 1.0);
                next_gci += 1;
            }
            if t >= eval_start {
                tot_e += r * r;
                per_e += out.periodic * out.periodic;
                q_sum += out.periodicity;
                count += 1;
            }
        }
        assert!(q_sum / (count as f64) > 0.75);
        assert!(per_e / tot_e > 0.80);

        // 2. Amplitude change (1.0 -> 1.8) proves MMSE amplitude alignment.
        let period = 200usize;
        let mut amp_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut post_tot = 0.0;
        let mut post_per = 0.0;
        let mut max_post_per = 0.0_f64;
        for t in 0..(period * 12) {
            let amp = if t < period * 6 { 1.0 } else { 1.8 };
            let r = amp * glottal_pulse_sample(t % period, period);
            let out = amp_sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                amp_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            if t >= period * 7 {
                post_tot += r * r;
                post_per += out.periodic * out.periodic;
                max_post_per = max_post_per.max(out.periodic);
            }
        }
        assert!(post_per / post_tot > 0.85);
        assert!(max_post_per > 1.55);

        // 3. Non-transient timbre change (polarity inversion) proves adaptive lambda drops
        //    on genuine timbre shifts and rapidly re-locks.
        let mut tim_sep = CausalPeriodicSeparator::new(fs).unwrap();
        let mut b_q_sum = 0.0;
        let mut b_dot = 0.0;
        let mut b_e = 0.0;
        let mut b_n = 0usize;
        for t in 0..(period * 14) {
            let sign = if t < period * 6 { 1.0 } else { -1.0 };
            let r = sign * glottal_pulse_sample(t % period, period);
            let out = tim_sep.process_sample(t as u64, r, 1.0, 0.0);
            if t % period == 0 {
                tim_sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            if t >= period * 10 {
                b_q_sum += out.periodicity;
                b_dot += out.periodic * r;
                b_e += r * r;
                b_n += 1;
            }
        }
        assert!(b_q_sum / (b_n as f64) > 0.75);
        assert!(b_dot / b_e > 0.80);

        // 4. Both 22.05 kHz and 24 kHz sample rates with exact fractional periods (including
        //    the exact 22.05-sample period at 22.05 kHz / 1000 Hz).
        let cases: [(f64, f64); 3] = [(22_050.0, 120.0), (22_050.0, 1000.0), (24_000.0, 1000.0)];
        for (rate, f0) in cases {
            let period_exact = rate / f0;
            let total_cycles = 18usize;
            let total_t = ((total_cycles as f64) * period_exact).ceil() as usize;
            let eval_start = (7.0 * period_exact).ceil() as usize;
            let mut rate_sep = CausalPeriodicSeparator::new(rate).unwrap();
            let mut next_gci_k = 0usize;
            let mut r_tot = 0.0;
            let mut r_per = 0.0;
            let mut r_q = 0.0;
            let mut r_n = 0usize;

            for t in 0..total_t {
                let tf = t as f64;
                let r = continuous_glottal_pulse(tf / period_exact);
                let out = rate_sep.process_sample(t as u64, r, 1.0, 0.0);
                while next_gci_k < total_cycles {
                    let gci_t = (next_gci_k as f64) * period_exact;
                    if tf >= gci_t {
                        rate_sep.notify_gci(gci_t, period_exact, 1.0, 1.0);
                        next_gci_k += 1;
                    } else {
                        break;
                    }
                }
                assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);
                if t >= eval_start {
                    r_tot += r * r;
                    r_per += out.periodic * out.periodic;
                    r_q += out.periodicity;
                    r_n += 1;
                }
            }
            assert!(
                r_q / (r_n as f64) > 0.75,
                "rate={rate} f0={f0}: avg q too low: {:.4}",
                r_q / (r_n as f64)
            );
            assert!(
                r_per / r_tot > 0.75,
                "rate={rate} f0={f0}: capture too low: {:.4}",
                r_per / r_tot
            );
        }
    }

    #[test]
    fn notify_gci_before_process_sample_matches_steady_separation() {
        let fs = 24_000.0;
        let period = 200usize;
        let total_cycles = 9;
        let eval_start = period * 4;
        let mut sep = CausalPeriodicSeparator::new(fs).unwrap();

        let mut total_energy = 0.0;
        let mut periodic_energy = 0.0;
        let mut q_sum = 0.0;
        let mut count = 0usize;

        for t in 0..(period * total_cycles) {
            let r = glottal_pulse_sample(t % period, period);
            if t % period == 0 {
                sep.notify_gci(t as f64, period as f64, 1.0, 1.0);
            }
            let out = sep.process_sample(t as u64, r, 1.0, 0.0);
            assert!((out.periodic + out.aperiodic - r).abs() < 1e-12);
            if t >= eval_start {
                total_energy += r * r;
                periodic_energy += out.periodic * out.periodic;
                q_sum += out.periodicity;
                count += 1;
            }
        }

        assert!(q_sum / (count as f64) > 0.75);
        assert!(periodic_energy / total_energy > 0.80);
    }
}
