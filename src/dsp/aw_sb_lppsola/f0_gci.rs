//! Coarse F0 estimation (~12 kHz dual-signal YIN CMNDF) and high-precision
//! sub-sample GCI (Glottal Closure Instant) detection/prediction (~24 kHz)
//! for AW-SB-LPPSOLA.

use std::f64::consts::{LN_2, PI};

/// Minimum supported low-band sample rate (Hz).
const MIN_LOW_SAMPLE_RATE: f64 = 16_000.0;
/// Maximum supported low-band sample rate (Hz).
const MAX_LOW_SAMPLE_RATE: f64 = 26_000.0;

/// Minimum supported fundamental frequency (Hz).
pub(super) const MIN_F0_HZ: f64 = 55.0;
/// Maximum supported fundamental frequency (Hz).
pub(super) const MAX_F0_HZ: f64 = 1_000.0;

/// Length of the low-delay 2x anti-alias FIR decimator (group delay = 4 low-rate samples).
const DECIM_TAPS: usize = 9;

/// Maximum low-rate `u64` timestamp supported for sub-sample `f64` GCI coordinates.
/// At `2^32` (~49.7 hours at 24 kHz), `f64` ULP is `<= 2^-20` (< 1e-6 samples), preserving
/// full sub-sample precision while keeping all integer window arithmetic overflow-free.
#[allow(dead_code)]
pub(crate) const MAX_GCI_TIMESTAMP: u64 = 1u64 << 32;

/// Fixed refinement lookahead (in low-rate samples) for GCI peak parabolic
/// interpolation and immediate post-GCI template correlation.
const GCI_LOOKAHEAD_SAMPLES: usize = 3;
/// Confirmation margin (in low-rate samples) after a strong tracked peak (and `t_pred`)
/// before early finalization, keeping steady-state emission latency well below the full window.
const GCI_EARLY_CONFIRM_MARGIN: u64 = 6;
/// Confirmation margin (in low-rate samples) after a strong onset peak during cold start.
const GCI_ONSET_CONFIRM_MARGIN: u64 = 4;
/// Amplitude floor for voiced residual peaks. LPC can leave a low-amplitude
/// excitation even when the input has strong periodicity.
const GCI_MIN_RESIDUAL_AMP: f64 = 1e-7;
/// Maximum tolerated forward timestamp step before treating the stream as discontinuous
/// and resetting/reacquiring cleanly.
const GCI_MAX_CONTIGUOUS_GAP: u64 = 6;

/// Power-of-two ring buffer length for low-rate LPC residual history.
/// 1024 samples covers ~42.7 ms at 24 kHz (>2 cycles at 55 Hz).
const GCI_RING_LEN: usize = 1024;
const GCI_RING_MASK: usize = GCI_RING_LEN - 1;
/// Fixed capacity for the GCI-centered pulse template.
const GCI_TEMPLATE_LEN: usize = 512;
const GCI_TEMPLATE_CENTER: usize = GCI_TEMPLATE_LEN / 2;
/// Maximum consecutive predicted fallback cycles before resetting GCI tracking.
const MAX_CONSECUTIVE_PREDICTED: usize = 4;
/// Maximum early full-window candidate evaluations per tracked search window,
/// guaranteeing O(W) worst-case work per window (O(1) amortized per sample).
const MAX_EARLY_EVALS_PER_WINDOW: u8 = 3;

/// Output of the coarse F0 estimator.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct F0Estimate {
    /// Estimated fundamental period in low-rate samples (e.g. at 24 kHz or 22.05 kHz).
    pub period_low: f64,
    /// Estimated fundamental frequency in Hz (55.0..=1000.0 when voiced).
    pub f0_hz: f64,
    /// Voicing confidence in [0.0, 1.0], distinct from GCI confidence.
    pub voicing_confidence: f64,
    /// Period change rate (samples per low-rate sample, smoothed trend).
    pub period_rate: f64,
    /// Whether the current frame is considered voiced.
    pub voiced: bool,
}

/// Output of the high-precision sub-sample GCI detector/predictor.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct GciMark {
    /// Fractional sample timestamp in the low-rate timebase (monotonic).
    pub time: f64,
    /// Interval from the previous GCI within the same continuous voiced segment
    /// (in low-rate samples). When `segment_start` is `true` (cold-start onset or
    /// reseed after an unvoiced/gap/max-predicted reset), no continuous prior GCI
    /// exists, so this is initialized to the clamped `f0.period_low` estimate.
    pub period_prev: f64,
    /// Predicted interval to next GCI (in low-rate samples, using F0 + period_rate).
    pub period_next_pred: f64,
    /// GCI localization confidence in [0.0, 1.0].
    pub confidence: f64,
    /// Dominant glottal pulse polarity (+1.0 or -1.0).
    pub polarity: f64,
    /// True if this mark was synthesized by short-term prediction fallback (missing/weak GCI).
    pub predicted: bool,
    /// True if this mark starts a new continuous voiced segment (cold-start onset or reseed).
    /// Onset marks may be emitted retrospectively up to `max_onset_emission_delay_samples(period_low)`
    /// when a full onset cycle scan is required, whereas tracked marks (`segment_start == false`)
    /// are bounded by `max_tracked_emission_delay_samples(period_low)`.
    pub segment_start: bool,
}

fn validate_low_sample_rate(low_sample_rate: f64) -> Result<(), &'static str> {
    if !low_sample_rate.is_finite()
        || !(MIN_LOW_SAMPLE_RATE..=MAX_LOW_SAMPLE_RATE).contains(&low_sample_rate)
    {
        return Err("low_sample_rate must be finite and within 16000..=26000 Hz");
    }
    Ok(())
}

/// Build a normalized symmetric 9-tap Hamming-windowed sinc lowpass FIR for 2x decimation.
/// Cutoff is `0.16 * low_sample_rate`, which equals `0.32 * f0_rate` (`0.64 * f0_nyquist`),
/// keeping 55..1000 Hz and its lower harmonics flat while attenuating aliasing energy and
/// smoothing half-sample CMNDF dips.
fn build_decim_fir() -> [f64; DECIM_TAPS] {
    let mut coeffs = [0.0_f64; DECIM_TAPS];
    let half = (DECIM_TAPS / 2) as isize;
    let fc = 0.16_f64;
    let mut sum = 0.0;
    for (i, c) in coeffs.iter_mut().enumerate() {
        let n = i as isize - half;
        let sinc = if n == 0 {
            2.0 * fc
        } else {
            let x = 2.0 * PI * fc * (n as f64);
            x.sin() / (PI * n as f64)
        };
        let window = 0.54 + 0.46 * (PI * (n as f64) / (half as f64)).cos();
        *c = sinc * window;
        sum += *c;
    }
    for c in &mut coeffs {
        *c /= sum;
    }
    coeffs
}

/// Parabolic interpolation around a discrete extremum `(y0, y1, y2)`.
/// Returns `(delta, y_extremum)` where `delta` is clamped to `[-0.5, 0.5]`.
#[inline]
fn parabolic_extremum(y0: f64, y1: f64, y2: f64, expect_minimum: bool) -> (f64, f64) {
    let denom = y0 - 2.0 * y1 + y2;
    let valid_curvature = if expect_minimum {
        denom > 1e-12
    } else {
        denom < -1e-12
    };
    if !valid_curvature {
        return (0.0, y1);
    }
    let raw_delta = 0.5 * (y0 - y2) / denom;
    let delta = raw_delta.clamp(-0.5, 0.5);
    let y_ext = y1 + 0.5 * (y2 - y0) * delta + 0.5 * denom * delta * delta;
    (delta, y_ext)
}

/// 4-point Catmull-Rom cubic interpolation between `y0` (`f = 0`) and `y1` (`f = 1`).
#[inline]
#[cfg(test)]
fn catmull_rom(ym1: f64, y0: f64, y1: f64, y2: f64, f: f64) -> f64 {
    let [c0, c1, c2, c3] = catmull_rom_coefficients(ym1, y0, y1, y2);
    c0 + f * (c1 + f * (c2 + f * c3))
}

#[test]
fn cached_fractional_stencils_match_scalar_difference() {
    let work: Vec<_> = (0..128)
        .map(|i| (f64::from(i) * 1.731).sin() * 0.12)
        .collect();
    let mut cubic = std::array::from_fn(|_| vec![0.0; 125]);
    F0Estimator::prepare_cubic(&work, &mut cubic);
    let base = 64;
    for span in [63, 64] {
        for lag in [2.0_f64, 2.125, 7.0, 8.73, 55.001, 62.0] {
            let mut error = 0.0;
            let mut ref_energy = 0.0;
            let mut lag_energy = 0.0;
            let whole = lag.floor() as usize;
            let fraction = lag - whole as f64;
            for j in 0..span {
                let r = work[base + j];
                let p = base + j - whole;
                let l = catmull_rom(work[p + 1], work[p], work[p - 1], work[p - 2], fraction);
                let delta = r - l;
                error += delta * delta;
                ref_energy += r * r;
                lag_energy += l * l;
            }
            let expected = (error / (ref_energy + lag_energy)).min(2.0);
            let actual = F0Estimator::eval_frac_diff(&work, &cubic, base, span, lag);
            assert!((actual - expected).abs() < 1e-14);
            let start = base - whole - 2;
            let delayed = cubic.each_ref().map(|c| &c[start..start + span]);
            let portable =
                F0Estimator::fractional_difference(&work[base..base + span], delayed, fraction);
            assert_eq!(actual.to_bits(), portable.to_bits());
        }
    }
}

#[test]
fn cmndf_selected_kernel_matches_portable_bits() {
    let mut seed = 17u32;
    for window in [1usize, 2, 3, 4, 5, 7, 63, 64, 65, 223] {
        for max_lag in [1usize, 2, 3, 4, 8, 17, window.min(32)] {
            let history_len = window + max_lag - 1;
            for offset in [0usize, 1] {
                let storage: Vec<_> = (0..history_len + offset + 1)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed as f64 / u32::MAX as f64 - 0.5) * 0.15
                    })
                    .collect();
                let history = &storage[offset..offset + history_len];
                let reference = &history[history.len() - window..];
                let min_lag = 1.min(max_lag);
                let lag_range = min_lag..=max_lag;
                let mut expected = vec![0.0; max_lag + 1];
                let mut actual = expected.clone();
                let expected_min =
                    F0Estimator::cmndf(reference, history, lag_range.clone(), &mut expected);
                let actual_min =
                    F0Estimator::cmndf_dispatch(reference, history, lag_range, &mut actual);
                assert_eq!(
                    expected_min.to_bits(),
                    actual_min.to_bits(),
                    "window={window} max_lag={max_lag} offset={offset} min"
                );
                for (tau, (a, b)) in expected.iter().zip(&actual).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        b.to_bits(),
                        "window={window} max_lag={max_lag} offset={offset} tau={tau}"
                    );
                }
            }
        }
    }
    for value in [0.0, 1e-15, 0.1, -0.1] {
        let window = 64;
        let max_lag = 16;
        let history = vec![value; window + max_lag - 1];
        let reference = &history[history.len() - window..];
        let lag_range = 1..=max_lag;
        let mut expected = vec![0.0; max_lag + 1];
        let mut actual = expected.clone();
        let expected_min =
            F0Estimator::cmndf(reference, &history, lag_range.clone(), &mut expected);
        let actual_min = F0Estimator::cmndf_dispatch(reference, &history, lag_range, &mut actual);
        assert_eq!(expected_min.to_bits(), actual_min.to_bits());
        assert_eq!(
            expected.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            actual.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
    }
}

#[test]
fn fractional_difference_selected_kernel_matches_portable_bits() {
    let mut seed = 29u32;
    for span in [1usize, 2, 3, 4, 5, 7, 63, 64, 65, 223] {
        for offset in [0usize, 1, 2, 3] {
            let work_len = span + offset + 8;
            let work: Vec<_> = (0..work_len)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed as f64 / u32::MAX as f64 - 0.5) * 0.2
                })
                .collect();
            let mut cubic = std::array::from_fn(|_| vec![0.0; work_len.saturating_sub(3)]);
            if work_len >= 4 {
                F0Estimator::prepare_cubic(&work, &mut cubic);
            }
            let base = offset + 4;
            if base + span > work.len() || base < 2 {
                continue;
            }
            for fraction in [0.0_f64, 0.125, 0.5, 0.875, 1.0 - f64::EPSILON] {
                let start = base - 2;
                if start + span > cubic[0].len() {
                    continue;
                }
                let reference = &work[base..base + span];
                let delayed = cubic.each_ref().map(|c| &c[start..start + span]);
                let portable = F0Estimator::fractional_difference(reference, delayed, fraction);
                let selected =
                    F0Estimator::fractional_difference_dispatch(reference, delayed, fraction);
                assert_eq!(
                    portable.to_bits(),
                    selected.to_bits(),
                    "span={span} offset={offset} fraction={fraction}"
                );
            }
        }
    }
}

#[inline]
fn catmull_rom_coefficients(ym1: f64, y0: f64, y1: f64, y2: f64) -> [f64; 4] {
    let c0 = y0;
    let c1 = 0.5 * (y1 - ym1);
    let c2 = ym1 - 2.5 * y0 + 2.0 * y1 - 0.5 * y2;
    let c3 = -0.5 * ym1 + 1.5 * y0 - 1.5 * y1 + 0.5 * y2;
    [c0, c1, c2, c3]
}

#[inline]
fn sanitize_sample(x: f64) -> f64 {
    if x.is_finite() {
        x
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct F0Candidate {
    lag_f0: f64,
    y_cmndf: f64,
    d_frac: f64,
}

/// Coarse F0 estimator operating at `low_sample_rate / 2` (~12 kHz) with a 2.5 ms update hop.
/// Extracts candidate hypotheses from both low-band audio and LPC residual zero-mean YIN CMNDF,
/// scores the deduplicated union against both curves and fractional-lag periodicity, and applies
/// a continuity prior to suppress octave errors while tracking pitch glides and vibrato.
#[allow(dead_code)]
pub(crate) struct F0Estimator {
    low_sample_rate: f64,
    f0_rate: f64,
    min_lag: usize,
    max_lag: usize,
    max_lag_eval: usize,
    ref_base: usize,
    window_len: usize,
    buf_len: usize,
    hop_f0: usize,
    hop_low: usize,

    fir_coeffs: [f64; DECIM_TAPS],
    decim_audio_hist: [f64; DECIM_TAPS],
    decim_res_hist: [f64; DECIM_TAPS],
    decim_pos: usize,
    decim_phase: bool,
    decim_primed: bool,

    ring_audio: Vec<f64>,
    ring_res: Vec<f64>,
    ring_write: usize,
    f0_samples_seen: usize,
    hop_counter: usize,

    work_audio: Vec<f64>,
    work_res: Vec<f64>,
    cubic_audio: [Vec<f64>; 4],
    cubic_res: [Vec<f64>; 4],
    cmndf_audio: Vec<f64>,
    cmndf_res: Vec<f64>,
    cmndf_combined: Vec<f64>,
    curve_scratch: Vec<(usize, f64)>,
    candidates: Vec<F0Candidate>,

    latest: F0Estimate,
    acoustic_periodicity: f64,
    prev_period_f0: f64,
    prev_voiced: bool,
    unvoiced_hops: usize,
    smoothed_confidence: f64,
    smoothed_period_rate: f64,
}

#[allow(dead_code)]
impl F0Estimator {
    /// Creates a new coarse F0 estimator for the given low-band sample rate (16..=26 kHz).
    pub(crate) fn new(low_sample_rate: f64) -> Result<Self, &'static str> {
        validate_low_sample_rate(low_sample_rate)?;

        let f0_rate = low_sample_rate * 0.5;
        let min_lag = (f0_rate / MAX_F0_HZ).floor().max(4.0) as usize;
        let max_lag = (f0_rate / MIN_F0_HZ).ceil() as usize;
        let max_lag_eval = max_lag + 1;
        // 2 extra samples of past padding ensure 4-point Catmull-Rom interpolation
        // at lag <= max_lag_eval is always strictly in bounds.
        let ref_base = max_lag_eval + 2;
        // Integrate for at least 15 ms and include a full cycle at the pitch floor.
        let window_len = ((f0_rate * 0.015).round() as usize).max(max_lag + 4);
        let buf_len = window_len + ref_base;
        let hop_f0 = ((f0_rate * 0.0025).round() as usize).max(1);
        let hop_low = hop_f0 * 2;

        Ok(Self {
            low_sample_rate,
            f0_rate,
            min_lag,
            max_lag,
            max_lag_eval,
            ref_base,
            window_len,
            buf_len,
            hop_f0,
            hop_low,
            fir_coeffs: build_decim_fir(),
            decim_audio_hist: [0.0; DECIM_TAPS],
            decim_res_hist: [0.0; DECIM_TAPS],
            decim_pos: 0,
            decim_phase: false,
            decim_primed: false,
            ring_audio: vec![0.0; buf_len],
            ring_res: vec![0.0; buf_len],
            ring_write: 0,
            f0_samples_seen: 0,
            hop_counter: 0,
            work_audio: vec![0.0; buf_len],
            work_res: vec![0.0; buf_len],
            cubic_audio: std::array::from_fn(|_| vec![0.0; buf_len - 3]),
            cubic_res: std::array::from_fn(|_| vec![0.0; buf_len - 3]),
            cmndf_audio: vec![1.0; max_lag_eval + 1],
            cmndf_res: vec![1.0; max_lag_eval + 1],
            cmndf_combined: vec![1.0; max_lag_eval + 1],
            curve_scratch: Vec::with_capacity(max_lag_eval),
            candidates: Vec::with_capacity(max_lag_eval * 2 + 16),
            latest: F0Estimate::default(),
            acoustic_periodicity: 0.0,
            prev_period_f0: 0.0,
            prev_voiced: false,
            unvoiced_hops: 0,
            smoothed_confidence: 0.0,
            smoothed_period_rate: 0.0,
        })
    }

    /// Resets all streaming history and tracking state without reallocating.
    pub(crate) fn reset(&mut self) {
        self.decim_audio_hist.fill(0.0);
        self.decim_res_hist.fill(0.0);
        self.decim_pos = 0;
        self.decim_phase = false;
        self.decim_primed = false;

        self.ring_audio.fill(0.0);
        self.ring_res.fill(0.0);
        self.ring_write = 0;
        self.f0_samples_seen = 0;
        self.hop_counter = 0;

        self.work_audio.fill(0.0);
        self.work_res.fill(0.0);
        self.cmndf_audio.fill(1.0);
        self.cmndf_res.fill(1.0);
        self.cmndf_combined.fill(1.0);
        self.curve_scratch.clear();
        self.candidates.clear();

        self.latest = F0Estimate::default();
        self.acoustic_periodicity = 0.0;
        self.prev_period_f0 = 0.0;
        self.prev_voiced = false;
        self.unvoiced_hops = 0;
        self.smoothed_confidence = 0.0;
        self.smoothed_period_rate = 0.0;
    }

    /// Returns the most recent F0 estimate.
    pub(crate) fn latest(&self) -> F0Estimate {
        self.latest
    }

    /// Low-band input evidence at the tracked period, before inverse filtering.
    /// The voicing estimate can itself use this same input channel as its sole evidence.
    pub(crate) fn acoustic_periodicity(&self) -> f64 {
        self.acoustic_periodicity
    }

    /// Pushes one low-rate sample pair `(low_audio, lpc_residual)`, internally decimates by 2,
    /// and returns `Some(F0Estimate)` every 2.5 ms hop (or `None` between hops).
    pub(crate) fn push_low_pair(
        &mut self,
        low_audio: f64,
        lpc_residual: f64,
    ) -> Option<F0Estimate> {
        let a = sanitize_sample(low_audio);
        let r = sanitize_sample(lpc_residual);

        // Prime decimator and analysis ring on the first sample so a constant DC baseline
        // never creates an artificial startup step transient during FIR warm-up.
        if !self.decim_primed {
            self.decim_audio_hist.fill(a);
            self.decim_res_hist.fill(r);
            self.ring_audio.fill(a);
            self.ring_res.fill(r);
            self.decim_primed = true;
        }

        self.decim_audio_hist[self.decim_pos] = a;
        self.decim_res_hist[self.decim_pos] = r;
        self.decim_pos = (self.decim_pos + 1) % DECIM_TAPS;

        self.decim_phase = !self.decim_phase;
        if self.decim_phase {
            return None;
        }

        // Compute anti-aliased decimated sample pair.
        let mut dec_audio = 0.0;
        let mut dec_res = 0.0;
        let mut idx = self.decim_pos;
        for &coeff in &self.fir_coeffs {
            dec_audio += coeff * self.decim_audio_hist[idx];
            dec_res += coeff * self.decim_res_hist[idx];
            idx += 1;
            if idx == DECIM_TAPS {
                idx = 0;
            }
        }

        self.ring_audio[self.ring_write] = dec_audio;
        self.ring_res[self.ring_write] = dec_res;
        self.ring_write += 1;
        if self.ring_write == self.buf_len {
            self.ring_write = 0;
        }
        self.f0_samples_seen = self.f0_samples_seen.saturating_add(1);
        self.hop_counter += 1;

        if self.hop_counter < self.hop_f0 {
            return None;
        }
        self.hop_counter = 0;

        let est = self.estimate_frame();
        self.latest = est;
        Some(est)
    }

    /// Copies ring buffer in chronological order into `work`, removes its DC mean,
    /// and returns the AC RMS of the active reference window `[ref_base .. ref_base + window_len]`.
    fn prepare_zero_mean_window(
        ring: &[f64],
        ring_write: usize,
        ref_base: usize,
        window_len: usize,
        work: &mut [f64],
    ) -> f64 {
        let buf_len = ring.len();
        let first_len = buf_len - ring_write;
        work[..first_len].copy_from_slice(&ring[ring_write..]);
        if ring_write > 0 {
            work[first_len..].copy_from_slice(&ring[..ring_write]);
        }

        let mut sum = 0.0;
        for &v in work.iter() {
            sum += v;
        }
        let mean = sum / (buf_len as f64);
        for v in work.iter_mut() {
            *v -= mean;
        }

        let mut ref_sum = 0.0;
        for &v in &work[ref_base..ref_base + window_len] {
            ref_sum += v;
        }
        let ref_mean = ref_sum / (window_len as f64);

        let mut energy = 0.0;
        for &v in &work[ref_base..ref_base + window_len] {
            let ac = v - ref_mean;
            energy += ac * ac;
        }
        (energy / (window_len as f64)).sqrt()
    }

    /// Computes YIN CMNDF into `cmndf[0..=max_lag_eval]` and returns the minimum CMNDF value
    /// across `min_lag..=max_lag`.
    fn compute_cmndf(
        work: &[f64],
        min_lag: usize,
        max_lag: usize,
        max_lag_eval: usize,
        ref_base: usize,
        window_len: usize,
        cmndf: &mut [f64],
    ) -> f64 {
        let reference = &work[ref_base..ref_base + window_len];
        let lag_range = min_lag..=max_lag;
        let history = &work[ref_base - max_lag_eval..ref_base + window_len - 1];
        let curve = &mut cmndf[..=max_lag_eval];
        Self::cmndf_dispatch(reference, history, lag_range, curve)
    }

    fn cmndf_dispatch(
        reference: &[f64],
        history: &[f64],
        lag_range: std::ops::RangeInclusive<usize>,
        curve: &mut [f64],
    ) -> f64 {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was detected on the current host.
            return unsafe { Self::cmndf_avx2(reference, history, lag_range, curve) };
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("neon") {
            // SAFETY: NEON is required on aarch64 and was confirmed at runtime.
            return unsafe { Self::cmndf_neon(reference, history, lag_range, curve) };
        }
        Self::cmndf(reference, history, lag_range, curve)
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2")]
    unsafe fn cmndf_avx2(
        reference: &[f64],
        history: &[f64],
        lag_range: std::ops::RangeInclusive<usize>,
        curve: &mut [f64],
    ) -> f64 {
        #[cfg(target_arch = "x86")]
        use std::arch::x86::*;
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::*;

        // Lag-parallel squared differences: each AVX2 lane owns one tau and accumulates
        // samples in scalar order, then a serial pass forms the cumulative CMNDF.
        curve[0] = 1.0;
        let n = reference.len();
        let max_tau = curve.len() - 1;
        debug_assert_eq!(history.len() + 1, n + max_tau);
        let history_base = history.as_ptr();
        // SAFETY: selected after AVX2 detection. For tau_base..tau_base+3 the delayed
        // origins are history[(max_tau - tau_base - 3)..] through history[(max_tau - tau_base)..],
        // so an unaligned four-wide load at history_base + (max_tau - tau_base - 3) + i stays
        // inside `history` for every sample index i < n.
        unsafe {
            let mut tau_base = 1;
            while tau_base + 3 <= max_tau {
                let mut diff = _mm256_setzero_pd();
                let origin = max_tau - tau_base - 3;
                for (i, &sample) in reference.iter().enumerate() {
                    let a = _mm256_set1_pd(sample);
                    let b = _mm256_loadu_pd(history_base.add(origin + i));
                    let d = _mm256_sub_pd(a, b);
                    diff = _mm256_add_pd(diff, _mm256_mul_pd(d, d));
                }
                let mut lanes = [0.0; 4];
                _mm256_storeu_pd(lanes.as_mut_ptr(), diff);
                // Memory order is [tau+3, tau+2, tau+1, tau]; reverse into ascending tau.
                curve[tau_base] = lanes[3];
                curve[tau_base + 1] = lanes[2];
                curve[tau_base + 2] = lanes[1];
                curve[tau_base + 3] = lanes[0];
                tau_base += 4;
            }
            while tau_base <= max_tau {
                let delayed = history.windows(n).nth(max_tau - tau_base).unwrap();
                let mut diff_sum = 0.0;
                for (&r, &l) in reference.iter().zip(delayed) {
                    let d = r - l;
                    diff_sum += d * d;
                }
                curve[tau_base] = diff_sum;
                tau_base += 1;
            }
        }
        Self::cmndf_normalize(curve, lag_range)
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    unsafe fn cmndf_neon(
        reference: &[f64],
        history: &[f64],
        lag_range: std::ops::RangeInclusive<usize>,
        curve: &mut [f64],
    ) -> f64 {
        use std::arch::aarch64::*;

        curve[0] = 1.0;
        let n = reference.len();
        let max_tau = curve.len() - 1;
        debug_assert_eq!(history.len() + 1, n + max_tau);
        let history_base = history.as_ptr();
        // SAFETY: selected after NEON detection; each two-lag batch loads contiguous
        // delayed origins that stay inside `history` for every sample index.
        unsafe {
            let mut tau_base = 1;
            while tau_base < max_tau {
                let mut diff = vdupq_n_f64(0.0);
                let origin = max_tau - tau_base - 1;
                for (i, &sample) in reference.iter().enumerate() {
                    let a = vdupq_n_f64(sample);
                    let b = vld1q_f64(history_base.add(origin + i));
                    let d = vsubq_f64(a, b);
                    diff = vaddq_f64(diff, vmulq_f64(d, d));
                }
                let mut lanes = [0.0; 2];
                vst1q_f64(lanes.as_mut_ptr(), diff);
                curve[tau_base] = lanes[1];
                curve[tau_base + 1] = lanes[0];
                tau_base += 2;
            }
            while tau_base <= max_tau {
                let delayed = history.windows(n).nth(max_tau - tau_base).unwrap();
                let mut diff_sum = 0.0;
                for (&r, &l) in reference.iter().zip(delayed) {
                    let d = r - l;
                    diff_sum += d * d;
                }
                curve[tau_base] = diff_sum;
                tau_base += 1;
            }
        }
        Self::cmndf_normalize(curve, lag_range)
    }

    /// Portable CMNDF: serial-per-lag squared differences (bit-identical with lag-parallel SIMD).
    fn cmndf(
        reference: &[f64],
        history: &[f64],
        lag_range: std::ops::RangeInclusive<usize>,
        curve: &mut [f64],
    ) -> f64 {
        curve[0] = 1.0;
        for (offset, (value, delayed)) in curve[1..]
            .iter_mut()
            .zip(history.windows(reference.len()).rev())
            .enumerate()
        {
            let _tau = offset + 1;
            let mut diff_sum = 0.0;
            for (&r, &l) in reference.iter().zip(delayed) {
                let d = r - l;
                diff_sum += d * d;
            }
            *value = diff_sum;
        }
        Self::cmndf_normalize(curve, lag_range)
    }

    #[inline]
    fn cmndf_normalize(curve: &mut [f64], lag_range: std::ops::RangeInclusive<usize>) -> f64 {
        let mut running_sum = 0.0;
        let mut min_val = 1.0_f64;
        for (tau, value) in curve.iter_mut().enumerate().skip(1) {
            let diff_sum = *value;
            running_sum += diff_sum;
            let val = if running_sum <= 1e-18 {
                1.0
            } else {
                (diff_sum * (tau as f64) / running_sum).min(2.0)
            };
            *value = val;
            if lag_range.contains(&tau) && val < min_val {
                min_val = val;
            }
        }
        min_val
    }

    /// Evaluates a CMNDF curve at a fractional lag using 3-point quadratic interpolation.
    #[inline]
    fn eval_curve_at_lag(curve: &[f64], lag: f64, min_lag: usize, max_lag: usize) -> f64 {
        let tau = (lag.round() as usize).clamp(min_lag, max_lag);
        let delta = (lag - tau as f64).clamp(-0.5, 0.5);
        let y0 = curve[tau - 1];
        let y1 = curve[tau];
        let y2 = curve[tau + 1];
        let a = 0.5 * (y0 - 2.0 * y1 + y2);
        let b = 0.5 * (y2 - y0);
        (y1 + b * delta + a * delta * delta).clamp(0.0, 2.0)
    }

    fn prepare_cubic(work: &[f64], output: &mut [Vec<f64>; 4]) {
        let [c0, c1, c2, c3] = output;
        for (i, taps) in work.windows(4).enumerate() {
            [c0[i], c1[i], c2[i], c3[i]] =
                catmull_rom_coefficients(taps[3], taps[2], taps[1], taps[0]);
        }
    }

    /// Computes energy-normalized fractional-lag squared difference using 4-point Catmull-Rom
    /// interpolation so half-integer fundamentals are evaluated without integer-grid bias.
    fn eval_frac_diff(
        work: &[f64],
        cubic: &[Vec<f64>; 4],
        ref_base: usize,
        window_len: usize,
        lag: f64,
    ) -> f64 {
        let max_safe = (ref_base - 2) as f64;
        let clamped_lag = lag.clamp(2.0, max_safe);
        let m = clamped_lag.floor() as usize;
        let f = clamped_lag - (m as f64);

        let reference = &work[ref_base..ref_base + window_len];
        let start = ref_base - m - 2;
        let delayed = cubic.each_ref().map(|c| &c[start..start + window_len]);
        Self::fractional_difference_dispatch(reference, delayed, f)
    }

    fn fractional_difference_dispatch(
        reference: &[f64],
        delayed: [&[f64]; 4],
        fraction: f64,
    ) -> f64 {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was detected on the current host.
            return unsafe { Self::fractional_difference_avx2(reference, delayed, fraction) };
        }
        #[cfg(target_arch = "aarch64")]
        if std::arch::is_aarch64_feature_detected!("neon") {
            // SAFETY: NEON is required on aarch64 and was confirmed at runtime.
            return unsafe { Self::fractional_difference_neon(reference, delayed, fraction) };
        }
        Self::fractional_difference(reference, delayed, fraction)
    }

    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    #[target_feature(enable = "avx2")]
    unsafe fn fractional_difference_avx2(
        reference: &[f64],
        [c0, c1, c2, c3]: [&[f64]; 4],
        fraction: f64,
    ) -> f64 {
        #[cfg(target_arch = "x86")]
        use std::arch::x86::*;
        #[cfg(target_arch = "x86_64")]
        use std::arch::x86_64::*;

        let n = reference.len();
        let batches = n / 4 * 4;
        // SAFETY: selected after AVX2 detection; each four-wide load stays inside
        // equal-length coefficient/reference slices, preserving portable Horner order.
        unsafe {
            let f = _mm256_set1_pd(fraction);
            let mut diff = _mm256_setzero_pd();
            let mut ref_energy = _mm256_setzero_pd();
            let mut lag_energy = _mm256_setzero_pd();
            let mut i = 0;
            while i < batches {
                let r = _mm256_loadu_pd(reference.as_ptr().add(i));
                let a = _mm256_loadu_pd(c0.as_ptr().add(i));
                let b = _mm256_loadu_pd(c1.as_ptr().add(i));
                let c = _mm256_loadu_pd(c2.as_ptr().add(i));
                let d = _mm256_loadu_pd(c3.as_ptr().add(i));
                let l = _mm256_add_pd(
                    a,
                    _mm256_mul_pd(
                        f,
                        _mm256_add_pd(b, _mm256_mul_pd(f, _mm256_add_pd(c, _mm256_mul_pd(f, d)))),
                    ),
                );
                let delta = _mm256_sub_pd(r, l);
                diff = _mm256_add_pd(diff, _mm256_mul_pd(delta, delta));
                ref_energy = _mm256_add_pd(ref_energy, _mm256_mul_pd(r, r));
                lag_energy = _mm256_add_pd(lag_energy, _mm256_mul_pd(l, l));
                i += 4;
            }
            let mut diff_lanes = [0.0; 4];
            let mut ref_lanes = [0.0; 4];
            let mut lag_lanes = [0.0; 4];
            _mm256_storeu_pd(diff_lanes.as_mut_ptr(), diff);
            _mm256_storeu_pd(ref_lanes.as_mut_ptr(), ref_energy);
            _mm256_storeu_pd(lag_lanes.as_mut_ptr(), lag_energy);
            let mut diff_sum: f64 = diff_lanes.into_iter().sum();
            let mut e_ref: f64 = ref_lanes.into_iter().sum();
            let mut e_lag: f64 = lag_lanes.into_iter().sum();
            for j in batches..n {
                let r = reference[j];
                let l = c0[j] + fraction * (c1[j] + fraction * (c2[j] + fraction * c3[j]));
                let delta = r - l;
                diff_sum += delta * delta;
                e_ref += r * r;
                e_lag += l * l;
            }
            let denom = e_ref + e_lag;
            if denom <= 1e-18 {
                1.0
            } else {
                (diff_sum / denom).min(2.0)
            }
        }
    }

    #[cfg(target_arch = "aarch64")]
    #[target_feature(enable = "neon")]
    unsafe fn fractional_difference_neon(
        reference: &[f64],
        [c0, c1, c2, c3]: [&[f64]; 4],
        fraction: f64,
    ) -> f64 {
        use std::arch::aarch64::*;

        let n = reference.len();
        let batches = n / 4 * 4;
        // SAFETY: selected after NEON detection; dual float64x2 registers keep the
        // same four-lane Horner accumulation as the portable scalar path.
        unsafe {
            let f = vdupq_n_f64(fraction);
            let mut diff0 = vdupq_n_f64(0.0);
            let mut diff1 = vdupq_n_f64(0.0);
            let mut ref0 = vdupq_n_f64(0.0);
            let mut ref1 = vdupq_n_f64(0.0);
            let mut lag0 = vdupq_n_f64(0.0);
            let mut lag1 = vdupq_n_f64(0.0);
            let mut i = 0;
            while i < batches {
                let r = vld1q_f64(reference.as_ptr().add(i));
                let a = vld1q_f64(c0.as_ptr().add(i));
                let b = vld1q_f64(c1.as_ptr().add(i));
                let c = vld1q_f64(c2.as_ptr().add(i));
                let d = vld1q_f64(c3.as_ptr().add(i));
                let l = vaddq_f64(
                    a,
                    vmulq_f64(f, vaddq_f64(b, vmulq_f64(f, vaddq_f64(c, vmulq_f64(f, d))))),
                );
                let delta = vsubq_f64(r, l);
                diff0 = vaddq_f64(diff0, vmulq_f64(delta, delta));
                ref0 = vaddq_f64(ref0, vmulq_f64(r, r));
                lag0 = vaddq_f64(lag0, vmulq_f64(l, l));

                let r = vld1q_f64(reference.as_ptr().add(i + 2));
                let a = vld1q_f64(c0.as_ptr().add(i + 2));
                let b = vld1q_f64(c1.as_ptr().add(i + 2));
                let c = vld1q_f64(c2.as_ptr().add(i + 2));
                let d = vld1q_f64(c3.as_ptr().add(i + 2));
                let l = vaddq_f64(
                    a,
                    vmulq_f64(f, vaddq_f64(b, vmulq_f64(f, vaddq_f64(c, vmulq_f64(f, d))))),
                );
                let delta = vsubq_f64(r, l);
                diff1 = vaddq_f64(diff1, vmulq_f64(delta, delta));
                ref1 = vaddq_f64(ref1, vmulq_f64(r, r));
                lag1 = vaddq_f64(lag1, vmulq_f64(l, l));
                i += 4;
            }
            let mut diff_lanes = [0.0; 4];
            let mut ref_lanes = [0.0; 4];
            let mut lag_lanes = [0.0; 4];
            vst1q_f64(diff_lanes.as_mut_ptr(), diff0);
            vst1q_f64(diff_lanes.as_mut_ptr().add(2), diff1);
            vst1q_f64(ref_lanes.as_mut_ptr(), ref0);
            vst1q_f64(ref_lanes.as_mut_ptr().add(2), ref1);
            vst1q_f64(lag_lanes.as_mut_ptr(), lag0);
            vst1q_f64(lag_lanes.as_mut_ptr().add(2), lag1);
            let mut diff_sum: f64 = diff_lanes.into_iter().sum();
            let mut e_ref: f64 = ref_lanes.into_iter().sum();
            let mut e_lag: f64 = lag_lanes.into_iter().sum();
            for j in batches..n {
                let r = reference[j];
                let l = c0[j] + fraction * (c1[j] + fraction * (c2[j] + fraction * c3[j]));
                let delta = r - l;
                diff_sum += delta * delta;
                e_ref += r * r;
                e_lag += l * l;
            }
            let denom = e_ref + e_lag;
            if denom <= 1e-18 {
                1.0
            } else {
                (diff_sum / denom).min(2.0)
            }
        }
    }

    #[inline(always)]
    fn fractional_difference(reference: &[f64], [c0, c1, c2, c3]: [&[f64]; 4], f: f64) -> f64 {
        // Independent accumulators allow vectorization of the Horner evaluations and
        // avoid serial floating-point addition across adjacent samples.
        const LANES: usize = 4;
        let mut diff = [0.0; LANES];
        let mut ref_energy = [0.0; LANES];
        let mut lag_energy = [0.0; LANES];
        let (reference_chunks, tail) = reference.as_chunks::<LANES>();
        let [c0_chunks, c1_chunks, c2_chunks, c3_chunks] =
            [c0, c1, c2, c3].map(|c| c.as_chunks::<LANES>().0);
        for (r, (((a, b), c), d)) in reference_chunks.iter().zip(
            c0_chunks
                .iter()
                .zip(c1_chunks)
                .zip(c2_chunks)
                .zip(c3_chunks),
        ) {
            for lane in 0..LANES {
                let l = a[lane] + f * (b[lane] + f * (c[lane] + f * d[lane]));
                let delta = r[lane] - l;
                diff[lane] += delta * delta;
                ref_energy[lane] += r[lane] * r[lane];
                lag_energy[lane] += l * l;
            }
        }
        let mut diff_sum: f64 = diff.into_iter().sum();
        let mut e_ref: f64 = ref_energy.into_iter().sum();
        let mut e_lag: f64 = lag_energy.into_iter().sum();
        for (i, &r) in (reference.len() - tail.len()..).zip(tail) {
            let l = c0[i] + f * (c1[i] + f * (c2[i] + f * c3[i]));
            let delta = r - l;
            diff_sum += delta * delta;
            e_ref += r * r;
            e_lag += l * l;
        }
        let denom = e_ref + e_lag;
        if denom <= 1e-18 {
            1.0
        } else {
            (diff_sum / denom).min(2.0)
        }
    }

    /// Extracts all local minima from `curve[min_lag..=max_lag]` into preallocated `out`
    /// without capping, so no valid fundamental hypothesis is ever evicted before scoring.
    fn collect_curve_minima(
        curve: &[f64],
        min_lag: usize,
        max_lag: usize,
        out: &mut Vec<(usize, f64)>,
    ) -> usize {
        out.clear();
        let mut global_tau = min_lag;
        let mut global_val = f64::INFINITY;

        for tau in min_lag..=max_lag {
            let y0 = curve[tau - 1];
            let y1 = curve[tau];
            let y2 = curve[tau + 1];
            if y1 < global_val {
                global_val = y1;
                global_tau = tau;
            }
            let is_local_min = y1 <= y0 && y1 <= y2 && (y1 < y0 || y1 < y2);
            if !is_local_min {
                continue;
            }
            let (delta, _) = parabolic_extremum(y0, y1, y2, true);
            out.push((tau, tau as f64 + delta));
        }

        if out.is_empty() {
            let y0 = curve[global_tau - 1];
            let y1 = curve[global_tau];
            let y2 = curve[global_tau + 1];
            let (delta, _) = parabolic_extremum(y0, y1, y2, true);
            out.push((global_tau, global_tau as f64 + delta));
        }
        out.len()
    }

    fn fused_frac_diff(
        &self,
        lag: f64,
        audio_active: bool,
        res_active: bool,
        w_audio: f64,
        w_res: f64,
    ) -> f64 {
        let d_a = if audio_active {
            Self::eval_frac_diff(
                &self.work_audio,
                &self.cubic_audio,
                self.ref_base,
                self.window_len,
                lag,
            )
        } else {
            1.0
        };
        let d_r = if res_active {
            Self::eval_frac_diff(
                &self.work_res,
                &self.cubic_res,
                self.ref_base,
                self.window_len,
                lag,
            )
        } else {
            1.0
        };
        w_audio * d_a + w_res * d_r
    }

    /// Evaluates adjacent-cycle fractional-lag difference over the most recent `span` samples
    /// (`span <= window_len`), preventing older pre-transition energy from biasing subharmonic
    /// checks during harmonic-balance shifts.
    fn fused_recent_frac_diff(
        &self,
        lag: f64,
        span: usize,
        audio_active: bool,
        res_active: bool,
        w_audio: f64,
        w_res: f64,
    ) -> f64 {
        let recent_base = self.buf_len - span;
        let d_a = if audio_active {
            Self::eval_frac_diff(&self.work_audio, &self.cubic_audio, recent_base, span, lag)
        } else {
            1.0
        };
        let d_r = if res_active {
            Self::eval_frac_diff(&self.work_res, &self.cubic_res, recent_base, span, lag)
        } else {
            1.0
        };
        w_audio * d_a + w_res * d_r
    }

    /// Independently refines a fractional lag around its own local minimum of `fused_frac_diff`
    /// using nearest-integer comparison plus 2-step parabolic interpolation, returning `(lag, d)`.
    fn refine_lag_local(
        &self,
        raw_lag: f64,
        audio_active: bool,
        res_active: bool,
        w_audio: f64,
        w_res: f64,
    ) -> (f64, f64) {
        let min_lag_f = self.f0_rate / MAX_F0_HZ;
        let max_lag_f = self.f0_rate / MIN_F0_HZ;
        let mut best_lag = raw_lag.clamp(min_lag_f, max_lag_f);
        let mut best_d = self.fused_frac_diff(best_lag, audio_active, res_active, w_audio, w_res);

        // Check nearest integer lag so sharp integer periods are never missed.
        let int_lag = best_lag.round().clamp(min_lag_f, max_lag_f);
        if (int_lag - best_lag).abs() > 1e-6 {
            let d_int = self.fused_frac_diff(int_lag, audio_active, res_active, w_audio, w_res);
            if d_int < best_d {
                best_lag = int_lag;
                best_d = d_int;
            }
        }

        // Two-step 3-point parabolic refinement around the local minimum.
        for step in [0.5_f64, 0.25_f64] {
            if best_d >= 0.30 {
                break;
            }
            let lo = best_lag - step;
            let hi = best_lag + step;
            let dm = self.fused_frac_diff(lo, audio_active, res_active, w_audio, w_res);
            let dp = self.fused_frac_diff(hi, audio_active, res_active, w_audio, w_res);
            let (delta_unit, _) = parabolic_extremum(dm, best_d, dp, true);
            let cand_lag = (best_lag + step * delta_unit).clamp(min_lag_f, max_lag_f);
            let d_cand = self.fused_frac_diff(cand_lag, audio_active, res_active, w_audio, w_res);
            if d_cand < best_d {
                best_lag = cand_lag;
                best_d = d_cand;
            }
        }

        (best_lag, best_d)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_union_candidate(
        &mut self,
        tau: usize,
        raw_lag_f0: f64,
        audio_active: bool,
        res_active: bool,
        w_audio: f64,
        w_res: f64,
        force_keep: bool,
    ) {
        let min_lag_f = self.f0_rate / MAX_F0_HZ;
        let max_lag_f = self.f0_rate / MIN_F0_HZ;
        let mut lag_f0 = raw_lag_f0.clamp(min_lag_f, max_lag_f);
        let mut d_frac = self.fused_frac_diff(lag_f0, audio_active, res_active, w_audio, w_res);

        // Guard against CMNDF window-edge asymmetry pushing a sharp integer period off its
        // exact minimum by comparing directly against the integer lag `tau`.
        if !force_keep {
            let int_lag = (tau as f64).clamp(min_lag_f, max_lag_f);
            if (int_lag - lag_f0).abs() > 1e-6 {
                let d_int = self.fused_frac_diff(int_lag, audio_active, res_active, w_audio, w_res);
                if d_int < d_frac {
                    lag_f0 = int_lag;
                    d_frac = d_int;
                }
            }
        }

        let y_a = if audio_active {
            Self::eval_curve_at_lag(&self.cmndf_audio, lag_f0, self.min_lag, self.max_lag)
        } else {
            1.0
        };
        let y_r = if res_active {
            Self::eval_curve_at_lag(&self.cmndf_res, lag_f0, self.min_lag, self.max_lag)
        } else {
            1.0
        };
        let y_cmndf = w_audio * y_a + w_res * y_r;
        let cand = F0Candidate {
            lag_f0,
            y_cmndf,
            d_frac,
        };

        if !force_keep {
            for existing in &mut self.candidates {
                if (existing.lag_f0 - lag_f0).abs() <= 0.75 {
                    if cand.d_frac < existing.d_frac {
                        *existing = cand;
                    }
                    return;
                }
            }
        }
        self.candidates.push(cand);
    }

    fn estimate_frame(&mut self) -> F0Estimate {
        const MIN_RMS: f64 = 1e-5;
        const FULL_RMS: f64 = 1e-4;
        const UNVOICED_CMNDF: f64 = 0.55;
        self.acoustic_periodicity = 0.0;

        let rms_audio = Self::prepare_zero_mean_window(
            &self.ring_audio,
            self.ring_write,
            self.ref_base,
            self.window_len,
            &mut self.work_audio,
        );
        let rms_res = Self::prepare_zero_mean_window(
            &self.ring_res,
            self.ring_write,
            self.ref_base,
            self.window_len,
            &mut self.work_res,
        );

        let max_rms = rms_audio.max(rms_res);
        let energy_gate = if max_rms <= MIN_RMS {
            0.0
        } else {
            ((max_rms - MIN_RMS) / (FULL_RMS - MIN_RMS)).clamp(0.0, 1.0)
        };

        // Fast silence path: no signal energy in either channel.
        if energy_gate == 0.0 || self.f0_samples_seen < self.min_lag * 2 {
            self.smoothed_confidence = if energy_gate == 0.0 {
                let decayed = self.smoothed_confidence * 0.25;
                if decayed < 1e-3 {
                    0.0
                } else {
                    decayed
                }
            } else {
                0.0
            };
            self.prev_voiced = false;
            self.unvoiced_hops = self.unvoiced_hops.saturating_add(1);
            if self.unvoiced_hops > 4 {
                self.prev_period_f0 = 0.0;
                self.smoothed_period_rate = 0.0;
            }
            return F0Estimate {
                period_low: 0.0,
                f0_hz: 0.0,
                voicing_confidence: self.smoothed_confidence,
                period_rate: 0.0,
                voiced: false,
            };
        }

        let audio_active = rms_audio > MIN_RMS;
        let res_active = rms_res > MIN_RMS;

        // Many candidates reuse the same interpolation stencils within this hop.
        // Prepare the same Horner coefficients once, including inactive channels used
        // by the candidate diagnostics.
        Self::prepare_cubic(&self.work_audio, &mut self.cubic_audio);
        Self::prepare_cubic(&self.work_res, &mut self.cubic_res);

        let min_audio = if audio_active {
            Self::compute_cmndf(
                &self.work_audio,
                self.min_lag,
                self.max_lag,
                self.max_lag_eval,
                self.ref_base,
                self.window_len,
                &mut self.cmndf_audio,
            )
        } else {
            self.cmndf_audio.fill(1.0);
            1.0
        };

        let min_res = if res_active {
            Self::compute_cmndf(
                &self.work_res,
                self.min_lag,
                self.max_lag,
                self.max_lag_eval,
                self.ref_base,
                self.window_len,
                &mut self.cmndf_res,
            )
        } else {
            self.cmndf_res.fill(1.0);
            1.0
        };

        // Reliability-weighted fusion: zero-weights an unvoiced/noisy channel whenever the other
        // channel is clearly periodic so white noise cannot bias single-channel F0 refinement.
        let (w_audio, w_res) = match (audio_active, res_active) {
            (true, true) => {
                let rel_audio = ((UNVOICED_CMNDF - min_audio) / UNVOICED_CMNDF).clamp(0.0, 1.0);
                let rel_res = ((UNVOICED_CMNDF - min_res) / UNVOICED_CMNDF).clamp(0.0, 1.0);
                if rel_audio > 0.0 || rel_res > 0.0 {
                    let wa = 0.45 * rel_audio * rel_audio;
                    let wr = 0.55 * rel_res * rel_res;
                    let inv = 1.0 / (wa + wr);
                    (wa * inv, wr * inv)
                } else {
                    (0.45, 0.55)
                }
            }
            (true, false) => (1.0, 0.0),
            (false, true) => (0.0, 1.0),
            (false, false) => (0.5, 0.5),
        };

        self.cmndf_combined[0] = 1.0;
        for tau in 1..=self.max_lag_eval {
            self.cmndf_combined[tau] =
                w_audio * self.cmndf_audio[tau] + w_res * self.cmndf_res[tau];
        }

        // Continuity prior: keep the exact previous measured lag separate from its trend
        // prediction so harmonic-balance transitions can guard the true measured fundamental.
        let min_lag_f = self.f0_rate / MAX_F0_HZ;
        let max_lag_f = self.f0_rate / MIN_F0_HZ;
        let has_prior = self.prev_period_f0 > 0.0 && self.unvoiced_hops <= 4;
        let prev_lag_f0 = if has_prior {
            self.prev_period_f0.clamp(min_lag_f, max_lag_f)
        } else {
            0.0
        };
        let pred_lag_f0 = if has_prior {
            (self.prev_period_f0 + self.smoothed_period_rate * (self.hop_f0 as f64))
                .clamp(min_lag_f, max_lag_f)
        } else {
            0.0
        };
        let prior_strength = if self.prev_voiced {
            0.06 * self.smoothed_confidence.clamp(0.3, 1.0)
        } else if has_prior {
            0.03
        } else {
            0.0
        };

        // Build the deduplicated union of local-minimum candidate hypotheses from:
        // (1) low-band audio CMNDF, (2) LPC residual CMNDF, (3) fused CMNDF,
        // (4) independently refined integer submultiples, and (5) exact locked priors.
        self.candidates.clear();

        if audio_active {
            let n = Self::collect_curve_minima(
                &self.cmndf_audio,
                self.min_lag,
                self.max_lag,
                &mut self.curve_scratch,
            );
            for i in 0..n {
                let (tau, lag_f0) = self.curve_scratch[i];
                self.insert_union_candidate(
                    tau,
                    lag_f0,
                    audio_active,
                    res_active,
                    w_audio,
                    w_res,
                    false,
                );
            }
        }

        if res_active {
            let n = Self::collect_curve_minima(
                &self.cmndf_res,
                self.min_lag,
                self.max_lag,
                &mut self.curve_scratch,
            );
            for i in 0..n {
                let (tau, lag_f0) = self.curve_scratch[i];
                self.insert_union_candidate(
                    tau,
                    lag_f0,
                    audio_active,
                    res_active,
                    w_audio,
                    w_res,
                    false,
                );
            }
        }

        {
            let n = Self::collect_curve_minima(
                &self.cmndf_combined,
                self.min_lag,
                self.max_lag,
                &mut self.curve_scratch,
            );
            for i in 0..n {
                let (tau, lag_f0) = self.curve_scratch[i];
                self.insert_union_candidate(
                    tau,
                    lag_f0,
                    audio_active,
                    res_active,
                    w_audio,
                    w_res,
                    false,
                );
            }
        }

        // Propose independently refined integer submultiples of strong periodic candidates so
        // a distorted CMNDF dip at T0 can never let 2*T0 win unopposed.
        let base_count = self.candidates.len();
        for i in 0..base_count {
            let cand = self.candidates[i];
            if cand.d_frac > 0.25 {
                continue;
            }
            for k in 2..=4 {
                let sub_lag = cand.lag_f0 / (k as f64);
                if sub_lag < min_lag_f - 0.25 {
                    break;
                }
                let (sub_ref, _) =
                    self.refine_lag_local(sub_lag, audio_active, res_active, w_audio, w_res);
                let sub_tau = (sub_ref.round() as usize).clamp(self.min_lag, self.max_lag);
                self.insert_union_candidate(
                    sub_tau,
                    sub_ref,
                    audio_active,
                    res_active,
                    w_audio,
                    w_res,
                    false,
                );
            }
        }

        // Force-keep the exact previous measured lag (and distinct trend prediction) so neither
        // generic dedup nor rounding can displace the locked fundamental during transitions.
        if has_prior {
            let prev_tau = (prev_lag_f0.round() as usize).clamp(self.min_lag, self.max_lag);
            self.insert_union_candidate(
                prev_tau,
                prev_lag_f0,
                audio_active,
                res_active,
                w_audio,
                w_res,
                true,
            );
            if (pred_lag_f0 - prev_lag_f0).abs() > 1e-6 {
                let pred_tau = (pred_lag_f0.round() as usize).clamp(self.min_lag, self.max_lag);
                self.insert_union_candidate(
                    pred_tau,
                    pred_lag_f0,
                    audio_active,
                    res_active,
                    w_audio,
                    w_res,
                    true,
                );
            }
        }

        // Precompute recent-cycle periodicity at the exact measured prior lag so octave-up
        // guarding tests the measured fundamental directly on its own recent-cycle span.
        let prev_span = if has_prior {
            (prev_lag_f0.round() as usize).clamp(32, self.window_len)
        } else {
            32
        };
        let d_prev_recent = if has_prior {
            self.fused_recent_frac_diff(
                prev_lag_f0,
                prev_span,
                audio_active,
                res_active,
                w_audio,
                w_res,
            )
        } else {
            1.0
        };

        // Score all union candidates using apples-to-apples full-window periodicity, independently
        // refined same-span subharmonic comparison, and the soft continuity prior.
        let mut best_idx = 0usize;
        let mut best_score = f64::INFINITY;

        for (i, &cand) in self.candidates.iter().enumerate() {
            let lag_f0 = cand.lag_f0;
            let d_cur = cand.d_frac;
            let recent_span = (lag_f0.round() as usize).clamp(32, self.window_len);
            let d_cur_recent = self.fused_recent_frac_diff(
                lag_f0,
                recent_span,
                audio_active,
                res_active,
                w_audio,
                w_res,
            );

            let oct_dist = if pred_lag_f0 > 0.0 {
                ((lag_f0 / pred_lag_f0).ln().abs() / LN_2).min(1.5)
            } else {
                0.0
            };
            let is_locked_prior = self.prev_voiced && pred_lag_f0 > 0.0 && oct_dist < 0.15;

            // Penalize `lag_f0` as an integer multiple of `sub_lag = lag_f0 / k` whenever the
            // independently refined shorter submultiple matches `lag_f0` closely on BOTH the full
            // window AND the same recent cycle span.
            let mut subharmonic_penalty = 0.0;
            for k in 2..=8 {
                let sub_lag = lag_f0 / (k as f64);
                if sub_lag < min_lag_f - 0.5 {
                    break;
                }
                let (sub_eval, d_sub) =
                    self.refine_lag_local(sub_lag, audio_active, res_active, w_audio, w_res);
                let tol = if is_locked_prior { 0.015 } else { 0.022 };
                if d_sub <= 0.25 && d_sub <= d_cur + tol {
                    let d_sub_recent = self.fused_recent_frac_diff(
                        sub_eval,
                        recent_span,
                        audio_active,
                        res_active,
                        w_audio,
                        w_res,
                    );
                    if d_sub_recent <= d_cur_recent + tol {
                        subharmonic_penalty = 0.22;
                        break;
                    }
                }
            }

            // Harmonic-balance guard: when the measured prior fundamental `prev_lag_f0` still
            // has strong recent-cycle periodicity (`<= 0.15`) and a shorter octave-up candidate
            // has strictly worse recent-cycle periodicity on the same span, odd-harmonic energy
            // is still present (e.g. `0.2*sin(150) + sin(300)`), so block false octave-up jumps.
            let harmonic_up_guard =
                if has_prior && lag_f0 < 0.75 * prev_lag_f0 && d_prev_recent <= 0.15 {
                    let d_cand_on_prev = self.fused_recent_frac_diff(
                        lag_f0,
                        prev_span,
                        audio_active,
                        res_active,
                        w_audio,
                        w_res,
                    );
                    if d_cand_on_prev > d_prev_recent + 0.015 {
                        0.35
                    } else {
                        0.0
                    }
                } else {
                    0.0
                };

            let prior_penalty = if prior_strength > 0.0 && pred_lag_f0 > 0.0 {
                let base = prior_strength * oct_dist;
                // Refuse large octave jumps to poorly periodic transient candidates.
                let transient_guard = if self.prev_voiced && oct_dist > 0.45 && d_cur > 0.16 {
                    0.45
                } else {
                    0.0
                };
                base + transient_guard
            } else {
                0.0
            };

            let base_err = 0.70 * d_cur + 0.30 * cand.y_cmndf;
            let score = base_err
                + subharmonic_penalty
                + harmonic_up_guard
                + prior_penalty
                + 1e-4 * (lag_f0 / self.max_lag as f64);
            if score < best_score {
                best_score = score;
                best_idx = i;
            }
        }

        let best = self.candidates[best_idx];
        let mut lag_f0 = best.lag_f0.clamp(min_lag_f, max_lag_f);

        // Compute local channel clarity weights right at the winning lag so a noisy/uninformative
        // channel's random slope never biases final parabolic sub-sample refinement.
        let (rw_audio, rw_res) = match (audio_active, res_active) {
            (true, true) => {
                let d_a = Self::eval_frac_diff(
                    &self.work_audio,
                    &self.cubic_audio,
                    self.ref_base,
                    self.window_len,
                    lag_f0,
                );
                let d_r = Self::eval_frac_diff(
                    &self.work_res,
                    &self.cubic_res,
                    self.ref_base,
                    self.window_len,
                    lag_f0,
                );
                if d_a < 0.15 && (d_r > 0.35 || d_r > 4.0 * d_a + 0.15) {
                    (1.0, 0.0)
                } else if d_r < 0.15 && (d_a > 0.35 || d_a > 4.0 * d_r + 0.15) {
                    (0.0, 1.0)
                } else {
                    let ca = ((UNVOICED_CMNDF - d_a) / UNVOICED_CMNDF).clamp(0.0, 1.0);
                    let cr = ((UNVOICED_CMNDF - d_r) / UNVOICED_CMNDF).clamp(0.0, 1.0);
                    let wa = w_audio * ca * ca;
                    let wr = w_res * cr * cr;
                    if wa + wr > 1e-12 {
                        let inv = 1.0 / (wa + wr);
                        (wa * inv, wr * inv)
                    } else {
                        (w_audio, w_res)
                    }
                }
            }
            (true, false) => (1.0, 0.0),
            (false, true) => (0.0, 1.0),
            (false, false) => (0.5, 0.5),
        };
        let ref_audio_active = audio_active && rw_audio > 0.0;
        let ref_res_active = res_active && rw_res > 0.0;

        // Refine the winning lag using the clean/clarity-weighted curve (eliminating both
        // CMNDF cumulative-normalization tilt and noisy-channel slope bias).
        let d_center =
            self.fused_frac_diff(lag_f0, ref_audio_active, ref_res_active, rw_audio, rw_res);
        let mut d_refined = d_center;
        if d_center < 0.25 {
            let (ref_lag, d_ref) =
                self.refine_lag_local(lag_f0, ref_audio_active, ref_res_active, rw_audio, rw_res);
            if d_ref <= d_center {
                lag_f0 = ref_lag;
                d_refined = d_ref;
            }
        }

        // Explicitly prefer an independently refined shorter submultiple when comparably
        // periodic and not blocked by the harmonic-balance fundamental guard.
        if d_refined <= 0.25 {
            let cur_span = (lag_f0.round() as usize).clamp(32, self.window_len);
            let d_cur_recent = self.fused_recent_frac_diff(
                lag_f0,
                cur_span,
                ref_audio_active,
                ref_res_active,
                rw_audio,
                rw_res,
            );
            let mut chosen_sub: Option<(f64, f64)> = None;
            for k in 2..=4 {
                let sub_raw = lag_f0 / (k as f64);
                if sub_raw < min_lag_f - 0.25 {
                    break;
                }
                let (sub_ref, d_sub) = self.refine_lag_local(
                    sub_raw,
                    ref_audio_active,
                    ref_res_active,
                    rw_audio,
                    rw_res,
                );
                if d_sub > 0.20 || d_sub > d_refined + 0.018 {
                    continue;
                }
                let d_sub_recent = self.fused_recent_frac_diff(
                    sub_ref,
                    cur_span,
                    ref_audio_active,
                    ref_res_active,
                    rw_audio,
                    rw_res,
                );
                if d_sub_recent > d_cur_recent + 0.018 {
                    continue;
                }
                if has_prior && sub_ref < 0.75 * prev_lag_f0 && d_prev_recent <= 0.15 {
                    let d_sub_on_prev = self.fused_recent_frac_diff(
                        sub_ref,
                        prev_span,
                        audio_active,
                        res_active,
                        w_audio,
                        w_res,
                    );
                    if d_sub_on_prev > d_prev_recent + 0.015 {
                        continue;
                    }
                }
                chosen_sub = Some((sub_ref, d_sub));
            }
            if let Some((sub_ref, d_sub)) = chosen_sub {
                lag_f0 = sub_ref;
                d_refined = d_sub;
            }
        }

        // CMNDF ranks candidates well, but its cumulative denominator can give
        // noise an artificially low score at long lags. Base voicing confidence
        // on the symmetric energy-normalized difference at the refined period.
        const MAX_VOICING_DIFF: f64 = 0.48;
        let raw_periodicity = ((MAX_VOICING_DIFF - d_refined) / MAX_VOICING_DIFF).clamp(0.0, 1.0);
        let raw_conf = raw_periodicity * energy_gate;

        let alpha = if raw_conf >= self.smoothed_confidence {
            0.55
        } else {
            0.35
        };
        self.smoothed_confidence = (self.smoothed_confidence
            + alpha * (raw_conf - self.smoothed_confidence))
            .clamp(0.0, 1.0);
        if self.smoothed_confidence < 1e-4 && raw_conf == 0.0 {
            self.smoothed_confidence = 0.0;
        }

        // Hysteresis for voiced decision.
        let voiced = if self.prev_voiced {
            self.smoothed_confidence >= 0.25 && energy_gate > 0.0
        } else {
            self.smoothed_confidence >= 0.45 && raw_conf >= 0.35
        };

        if voiced {
            // Gate lag updates during harmonic-balance step transients where frame periodicity
            // collapses, long-window and recent-cycle periodicity disagree strongly, or a strong
            // measured prior fundamental blocks a false octave-up jump.
            if has_prior && prev_lag_f0 > 0.0 {
                let best_span = (lag_f0.round() as usize).clamp(32, self.window_len);
                let d_best_long = d_refined.min(d_center);
                let d_best_recent = self.fused_recent_frac_diff(
                    lag_f0,
                    best_span,
                    audio_active,
                    res_active,
                    w_audio,
                    w_res,
                );
                let oct_from_prior = (lag_f0 / pred_lag_f0).ln().abs() / LN_2;
                let low_frame_periodicity =
                    self.prev_voiced && (raw_conf < 0.25 || d_best_long > 0.35);
                let transient_disagreement = self.prev_voiced
                    && oct_from_prior > 0.015
                    && (d_best_long - d_best_recent).abs() > 0.15
                    && d_best_recent > 0.12;
                let blocked_octave_up = if lag_f0 < 0.75 * prev_lag_f0 && d_prev_recent <= 0.15 {
                    let d_cand_on_prev = self.fused_recent_frac_diff(
                        lag_f0,
                        prev_span,
                        audio_active,
                        res_active,
                        w_audio,
                        w_res,
                    );
                    d_cand_on_prev > d_prev_recent + 0.015
                } else {
                    false
                };
                if blocked_octave_up {
                    lag_f0 = prev_lag_f0;
                } else if low_frame_periodicity || transient_disagreement {
                    lag_f0 = pred_lag_f0;
                }
            }

            let period_low = 2.0 * lag_f0;
            let f0_hz = (self.low_sample_rate / period_low).clamp(MIN_F0_HZ, MAX_F0_HZ);
            if audio_active {
                let acoustic_diff = Self::eval_frac_diff(
                    &self.work_audio,
                    &self.cubic_audio,
                    self.ref_base,
                    self.window_len,
                    lag_f0,
                );
                self.acoustic_periodicity =
                    ((MAX_VOICING_DIFF - acoustic_diff) / MAX_VOICING_DIFF).clamp(0.0, 1.0);
            }

            if self.prev_voiced && self.prev_period_f0 > 0.0 {
                let prev_period_low = 2.0 * self.prev_period_f0;
                let diff = period_low - prev_period_low;
                if diff.abs() <= 0.25 * prev_period_low {
                    let inst_rate = (diff / (self.hop_low as f64)).clamp(-0.15, 0.15);
                    self.smoothed_period_rate = 0.70 * self.smoothed_period_rate + 0.30 * inst_rate;
                } else {
                    self.smoothed_period_rate *= 0.3;
                }
            } else {
                self.smoothed_period_rate = 0.0;
            }

            self.prev_period_f0 = lag_f0;
            self.prev_voiced = true;
            self.unvoiced_hops = 0;

            F0Estimate {
                period_low,
                f0_hz,
                voicing_confidence: self.smoothed_confidence,
                period_rate: self.smoothed_period_rate,
                voiced: true,
            }
        } else {
            self.prev_voiced = false;
            self.unvoiced_hops = self.unvoiced_hops.saturating_add(1);
            if self.unvoiced_hops > 4 {
                self.prev_period_f0 = 0.0;
                self.smoothed_period_rate = 0.0;
            }
            F0Estimate {
                period_low: 0.0,
                f0_hz: 0.0,
                voicing_confidence: self.smoothed_confidence,
                period_rate: 0.0,
                voiced: false,
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum TrackState {
    Untracked,
    Seeding {
        start_time: u64,
        end_time: u64,
        stats_sq: f64,
        stats_abs: f64,
        stats_count: usize,
        stats_last_time: u64,
        next_check: u64,
        best_peak: Option<(u64, f64)>,
    },
    Tracking {
        prev_time: f64,
        next_early_check: u64,
        has_untested_peak: bool,
        last_early_eval: u64,
        early_evals: u8,
    },
}

#[derive(Debug, Clone, Copy)]
struct SearchWindow {
    prev_time: f64,
    t_pred: f64,
    period_pred: f64,
    win_start: u64,
    win_end: u64,
    half_win: f64,
}

#[derive(Debug, Clone, Copy)]
struct TrackedCandidate {
    t_int: u64,
    refined_time: f64,
    score: f64,
    s_peak: f64,
    s_corr: f64,
    s_timing: f64,
    crest: f64,
    abs_amp: f64,
}

/// High-precision sub-sample GCI detector and short-term predictor operating at the
/// low-band sample rate (~24 kHz or ~22.05 kHz).
#[allow(dead_code)]
pub(crate) struct GciDetector {
    low_sample_rate: f64,
    min_period_low: f64,
    max_period_low: f64,

    ring_residual: Vec<f64>,
    ring_time: Vec<u64>,
    has_samples: bool,
    latest_time: u64,
    samples_since_reset: usize,

    template: Vec<f64>,
    template_valid: bool,
    template_past: usize,
    template_future: usize,

    polarity_ema: f64,
    dominant_polarity: f64,
    recent_peak_amp: f64,

    state: TrackState,
    last_confidence: f64,
    consecutive_predicted: usize,
    last_emitted_time: Option<f64>,
}

#[allow(dead_code)]
impl GciDetector {
    /// Creates a new GCI detector for the given low-band sample rate (16..=26 kHz).
    pub(crate) fn new(low_sample_rate: f64) -> Result<Self, &'static str> {
        validate_low_sample_rate(low_sample_rate)?;

        Ok(Self {
            low_sample_rate,
            min_period_low: low_sample_rate / MAX_F0_HZ,
            max_period_low: low_sample_rate / MIN_F0_HZ,
            ring_residual: vec![0.0; GCI_RING_LEN],
            ring_time: vec![u64::MAX; GCI_RING_LEN],
            has_samples: false,
            latest_time: 0,
            samples_since_reset: 0,
            template: vec![0.0; GCI_TEMPLATE_LEN],
            template_valid: false,
            template_past: 0,
            template_future: GCI_LOOKAHEAD_SAMPLES,
            polarity_ema: 0.0,
            dominant_polarity: 1.0,
            recent_peak_amp: 0.0,
            state: TrackState::Untracked,
            last_confidence: 0.0,
            consecutive_predicted: 0,
            last_emitted_time: None,
        })
    }

    /// Fixed refinement margin (in low-rate samples) required after a candidate peak
    /// for parabolic interpolation and immediate post-GCI correlation.
    pub(crate) fn lookahead_samples(&self) -> usize {
        GCI_LOOKAHEAD_SAMPLES
    }

    /// Worst-case emission delay (`emit_time - mark.time`, in low-rate samples) for a
    /// tracked or predicted GCI mark (`!mark.segment_start`) given the emission-time
    /// `f0.period_low` passed to `push_residual(emit_time, residual, f0)`.
    /// Strong steady peaks typically finalize earlier, within
    /// `GCI_EARLY_CONFIRM_MARGIN + lookahead_samples()` samples after `max(t_peak, t_pred)`.
    /// Any pending window rendered overdue by an abrupt F0 jump or timestamp skip is reset
    /// and reacquired cleanly so this bound is strictly preserved.
    pub(crate) fn max_tracked_emission_delay_samples(&self, period_low: f64) -> usize {
        let t0 = if period_low.is_finite() {
            period_low.clamp(self.min_period_low, self.max_period_low)
        } else {
            self.max_period_low
        };
        let max_period_pred = (1.25 * t0).min(self.max_period_low);
        let max_window_span = (2.0 * 0.32 * max_period_pred).ceil() as usize;
        max_window_span + GCI_LOOKAHEAD_SAMPLES + 2
    }

    /// Worst-case retrospective emission age (`emit_time - mark.time`, in low-rate samples)
    /// for a cold-start or post-unvoiced onset mark (`mark.segment_start == true`) given the
    /// emission-time `f0.period_low` when online strong-peak acquisition does not fire early
    /// and a full onset cycle scan is required.
    pub(crate) fn max_onset_emission_delay_samples(&self, period_low: f64) -> usize {
        let t0 = if period_low.is_finite() {
            period_low.clamp(self.min_period_low, self.max_period_low)
        } else {
            self.max_period_low
        };
        (1.05 * t0).ceil() as usize + GCI_LOOKAHEAD_SAMPLES + 2
    }

    /// Resets all streaming history and tracking state without reallocating.
    pub(crate) fn reset(&mut self) {
        self.ring_residual.fill(0.0);
        self.ring_time.fill(u64::MAX);
        self.has_samples = false;
        self.latest_time = 0;
        self.samples_since_reset = 0;

        self.template.fill(0.0);
        self.template_valid = false;
        self.template_past = 0;
        self.template_future = GCI_LOOKAHEAD_SAMPLES;

        self.polarity_ema = 0.0;
        self.dominant_polarity = 1.0;
        self.recent_peak_amp = 0.0;

        self.state = TrackState::Untracked;
        self.last_confidence = 0.0;
        self.consecutive_predicted = 0;
        self.last_emitted_time = None;
    }

    #[inline]
    fn sample_at(&self, time: u64) -> f64 {
        let idx = (time as usize) & GCI_RING_MASK;
        if self.ring_time[idx] == time {
            self.ring_residual[idx]
        } else {
            0.0
        }
    }

    #[inline]
    fn has_sample(&self, time: u64) -> bool {
        let idx = (time as usize) & GCI_RING_MASK;
        self.ring_time[idx] == time
    }

    #[inline]
    fn sample_before(&self, time: u64) -> f64 {
        match time.checked_sub(1) {
            Some(prev) => self.sample_at(prev),
            None => 0.0,
        }
    }

    #[inline]
    fn sample_after(&self, time: u64) -> f64 {
        match time.checked_add(1) {
            Some(next) => self.sample_at(next),
            None => 0.0,
        }
    }

    /// Instantaneous local envelope (polarity-invariant) using central-difference quadrature.
    #[inline]
    fn local_envelope(&self, time: u64) -> f64 {
        let c = self.sample_at(time);
        let prev = self.sample_before(time);
        let next = self.sample_after(time);
        let q = 0.5 * (next - prev);
        (c * c + q * q).sqrt()
    }

    fn compute_period_pred(&self, f0: &F0Estimate) -> f64 {
        let base = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let rate = if f0.period_rate.is_finite() {
            f0.period_rate.clamp(-0.15, 0.15)
        } else {
            0.0
        };
        (base + rate * base)
            .clamp(0.75 * base, 1.25 * base)
            .clamp(self.min_period_low, self.max_period_low)
    }

    fn compute_search_window(&self, prev_time: f64, f0: &F0Estimate) -> SearchWindow {
        let period_pred = self.compute_period_pred(f0);
        let t_pred = prev_time + period_pred;

        let rate_abs = if f0.period_rate.is_finite() {
            f0.period_rate.abs()
        } else {
            0.0
        };
        let conf = if f0.voicing_confidence.is_finite() {
            f0.voicing_confidence.clamp(0.0, 1.0)
        } else {
            0.5
        };
        let half_win_frac =
            (0.20 + (rate_abs * 2.0).min(0.08) + ((1.0 - conf) * 0.06).min(0.06)).min(0.32);
        let half_win = (half_win_frac * period_pred).max(2.0);

        let base_t0 = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let min_next = prev_time + 0.55 * base_t0;
        let start_f = (t_pred - half_win).max(min_next);
        let end_f = (t_pred + half_win).max(start_f + 2.0);

        let win_start = if start_f <= 0.0 {
            0
        } else {
            (start_f.ceil() as u64).min(MAX_GCI_TIMESTAMP)
        };
        let win_end = if end_f <= 0.0 {
            1
        } else {
            (end_f.floor() as u64)
                .max(win_start.saturating_add(1))
                .min(MAX_GCI_TIMESTAMP)
        };

        SearchWindow {
            prev_time,
            t_pred,
            period_pred,
            win_start,
            win_end,
            half_win,
        }
    }

    fn template_past_for_period(&self, period_low: f64) -> usize {
        ((0.25 * period_low).round() as usize).clamp(4, 32)
    }

    fn update_template(&mut self, center_time: u64, period_low: f64, blend: f64) {
        let past = self.template_past_for_period(period_low);
        let future = GCI_LOOKAHEAD_SAMPLES;

        let mut energy = 0.0;
        for offset in -(past as i64)..=(future as i64) {
            if let Some(t) = center_time.checked_add_signed(offset) {
                let s = self.sample_at(t);
                energy += s * s;
            }
        }
        let norm = energy.sqrt();
        if norm <= 1e-12 {
            return;
        }
        let inv_norm = 1.0 / norm;

        if !self.template_valid {
            self.template.fill(0.0);
            for offset in -(past as i64)..=(future as i64) {
                let s = match center_time.checked_add_signed(offset) {
                    Some(t) => self.sample_at(t) * inv_norm,
                    None => 0.0,
                };
                self.template[(GCI_TEMPLATE_CENTER as i64 + offset) as usize] = s;
            }
            self.template_past = past;
            self.template_future = future;
            self.template_valid = true;
        } else {
            let keep = 1.0 - blend;
            let max_past = self.template_past.max(past);
            for offset in -(max_past as i64)..=(future as i64) {
                let idx = (GCI_TEMPLATE_CENTER as i64 + offset) as usize;
                let s = if -offset <= past as i64 {
                    match center_time.checked_add_signed(offset) {
                        Some(t) => self.sample_at(t) * inv_norm,
                        None => 0.0,
                    }
                } else {
                    0.0
                };
                self.template[idx] = keep * self.template[idx] + blend * s;
            }
            self.template_past = past;
            self.template_future = future;
        }
    }

    fn correlate_with_template(&self, cand_time: u64, period_low: f64) -> f64 {
        if !self.template_valid {
            return 0.0;
        }
        let past = self
            .template_past
            .min(self.template_past_for_period(period_low));
        let future = self.template_future.min(GCI_LOOKAHEAD_SAMPLES);

        let mut dot = 0.0;
        let mut e_sig = 0.0;
        let mut e_tpl = 0.0;
        for offset in -(past as i64)..=(future as i64) {
            let Some(t) = cand_time.checked_add_signed(offset) else {
                continue;
            };
            let s = self.sample_at(t);
            let p = self.template[(GCI_TEMPLATE_CENTER as i64 + offset) as usize];
            dot += s * p;
            e_sig += s * s;
            e_tpl += p * p;
        }
        let denom = (e_sig * e_tpl).sqrt();
        if denom > 1e-18 {
            (dot / denom).clamp(-1.0, 1.0)
        } else {
            0.0
        }
    }

    /// Normalized cross-correlation between a cycle-length span ending at `cand_time + lookahead`
    /// and one estimated period earlier (`cand_time - T0`, searching `±1` sample for fractional
    /// periods). Used to distinguish smooth periodic voiced residuals (e.g. falsetto) from
    /// stationary white noise across all supported F0 values.
    fn previous_cycle_correlation(&self, cand_time: u64, period_low: f64) -> f64 {
        let t0_int = period_low.round().max(4.0) as u64;
        if cand_time < t0_int {
            return 0.0;
        }
        let span = (t0_int as usize).clamp(48, 200);
        let future = GCI_LOOKAHEAD_SAMPLES;
        let min_valid = (span / 2).max(40);

        let mut best_corr = -1.0_f64;
        for lag_shift in -1i64..=1i64 {
            let Some(prev_center) = cand_time
                .checked_sub(t0_int)
                .and_then(|v| v.checked_add_signed(lag_shift))
            else {
                continue;
            };
            if !self.has_sample(prev_center) {
                continue;
            }
            let mut dot = 0.0;
            let mut e_cur = 0.0;
            let mut e_prev = 0.0;
            let mut valid_samples = 0usize;
            for offset in -(span as i64)..=(future as i64) {
                let (Some(tc), Some(tp)) = (
                    cand_time.checked_add_signed(offset),
                    prev_center.checked_add_signed(offset),
                ) else {
                    continue;
                };
                if !self.has_sample(tc) || !self.has_sample(tp) {
                    continue;
                }
                let sc = self.sample_at(tc);
                let sp = self.sample_at(tp);
                dot += sc * sp;
                e_cur += sc * sc;
                e_prev += sp * sp;
                valid_samples += 1;
            }
            if valid_samples >= min_valid {
                let denom = (e_cur * e_prev).sqrt();
                if denom > 1e-18 {
                    let corr = (dot / denom).clamp(-1.0, 1.0);
                    if corr > best_corr {
                        best_corr = corr;
                    }
                }
            }
        }
        best_corr.max(0.0)
    }

    /// Refines an integer candidate peak to sub-sample accuracy via parabolic interpolation.
    /// Safely handles boundary `t_int == 0` using causal zero padding for `t = -1`.
    fn refine_peak_time(&self, t_int: u64, polarity: f64) -> f64 {
        let has_next = t_int
            .checked_add(1)
            .map(|n| self.has_sample(n))
            .unwrap_or(false);
        if !has_next {
            return t_int as f64;
        }
        let has_prev = t_int == 0 || self.has_sample(t_int - 1);
        if !has_prev {
            return t_int as f64;
        }

        let y0 = polarity * self.sample_before(t_int);
        let y1 = polarity * self.sample_at(t_int);
        let y2 = polarity * self.sample_after(t_int);
        if y1 > 0.0 && y1 >= y0 && y1 >= y2 {
            let (delta, _) = parabolic_extremum(y0, y1, y2, false);
            let clamped_delta = if t_int == 0 { delta.max(0.0) } else { delta };
            return t_int as f64 + clamped_delta;
        }

        // Fallback to local envelope parabolic interpolation if signed sample is not a peak.
        let e0 = match t_int.checked_sub(1) {
            Some(prev) => self.local_envelope(prev),
            None => 0.0,
        };
        let e1 = self.local_envelope(t_int);
        let e2 = match t_int.checked_add(1) {
            Some(next) => self.local_envelope(next),
            None => 0.0,
        };
        if e1 >= e0 && e1 >= e2 {
            let (delta, _) = parabolic_extremum(e0, e1, e2, false);
            let clamped_delta = if t_int == 0 { delta.max(0.0) } else { delta };
            return t_int as f64 + clamped_delta;
        }

        t_int as f64
    }

    #[inline]
    fn oldest_safe_time(&self) -> u64 {
        self.latest_time.saturating_sub((GCI_RING_LEN - 64) as u64)
    }

    #[inline]
    fn is_local_peak(&self, t: u64, polarity: f64) -> bool {
        let r_cur = self.sample_at(t);
        let s_prev = polarity * self.sample_before(t);
        let s_cur = polarity * r_cur;
        let s_next = polarity * self.sample_after(t);
        let signed_strict = s_cur > s_prev || s_cur > s_next;
        if s_cur > 0.0 && s_cur >= s_prev && s_cur >= s_next && signed_strict {
            return true;
        }
        let e_prev = match t.checked_sub(1) {
            Some(prev) => self.local_envelope(prev),
            None => 0.0,
        };
        let e_cur = self.local_envelope(t);
        let e_next = match t.checked_add(1) {
            Some(next) => self.local_envelope(next),
            None => 0.0,
        };
        let env_strict = e_cur > e_prev || e_cur > e_next;
        e_cur > 0.0 && e_cur >= e_prev && e_cur >= e_next && env_strict
    }

    fn reset_tracking(&mut self) {
        self.state = TrackState::Untracked;
        self.template_valid = false;
        self.consecutive_predicted = 0;
        self.last_confidence = 0.0;
        self.recent_peak_amp = 0.0;
        self.polarity_ema = 0.0;
    }

    /// Pushes one low-rate LPC residual sample at monotonic timestamp `time`
    /// (`time <= MAX_GCI_TIMESTAMP`), returning `Some(GciMark)` whenever a GCI is finalized.
    pub(crate) fn push_residual(
        &mut self,
        time: u64,
        residual: f64,
        f0: &F0Estimate,
    ) -> Option<GciMark> {
        // Reject out-of-range timestamps without panicking or corrupting state.
        if time > MAX_GCI_TIMESTAMP {
            return None;
        }
        // Ignore duplicate or decreasing timestamps cleanly without mutating state.
        if self.has_samples && time <= self.latest_time {
            return None;
        }

        // Detect forward timestamp gaps (e.g. buffer overrun or stream discontinuity) and
        // reacquire cleanly instead of emitting stale historical predicted marks.
        if self.has_samples {
            let dt = time - self.latest_time;
            if dt > GCI_MAX_CONTIGUOUS_GAP {
                self.reset_tracking();
                self.ring_residual.fill(0.0);
                self.ring_time.fill(u64::MAX);
                self.samples_since_reset = 0;
            }
        }

        let r = sanitize_sample(residual);
        let idx = (time as usize) & GCI_RING_MASK;
        self.ring_residual[idx] = r;
        self.ring_time[idx] = time;
        self.has_samples = true;
        self.latest_time = time;
        self.samples_since_reset = self.samples_since_reset.saturating_add(1);

        let min_f0_period = self.min_period_low * 0.9;
        let max_f0_period = self.max_period_low * 1.1;
        let f0_valid = f0.voiced
            && f0.period_low.is_finite()
            && (min_f0_period..=max_f0_period).contains(&f0.period_low);

        if !f0_valid {
            self.reset_tracking();
            return None;
        }

        let lookahead_u64 = GCI_LOOKAHEAD_SAMPLES as u64;
        if self.samples_since_reset <= GCI_LOOKAHEAD_SAMPLES || time < lookahead_u64 {
            return None;
        }
        let eval_time = time - lookahead_u64;
        let t0 = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let oldest_safe = self.oldest_safe_time();

        match self.state {
            TrackState::Untracked => {
                let mut start_time = eval_time;
                if let Some(last_t) = self.last_emitted_time {
                    let guard_floor = (last_t + 0.55 * t0).ceil();
                    if guard_floor > 0.0 && (guard_floor as u64) > start_time {
                        start_time = (guard_floor as u64).min(MAX_GCI_TIMESTAMP);
                    }
                }
                let end_time = start_time
                    .saturating_add((1.05 * t0).ceil() as u64)
                    .min(MAX_GCI_TIMESTAMP);

                // Initialize incremental onset history stats once when opening the seed window.
                let hist_span = (t0.ceil() as u64).clamp(32, 360);
                let hist_start = eval_time.saturating_sub(hist_span).max(oldest_safe);
                let mut stats_sq = 0.0;
                let mut stats_abs = 0.0;
                let mut stats_count = 0usize;
                for t in hist_start..=eval_time {
                    if self.has_sample(t) {
                        let s = self.sample_at(t);
                        stats_sq += s * s;
                        stats_abs += s.abs();
                        stats_count += 1;
                    }
                }

                self.state = TrackState::Seeding {
                    start_time,
                    end_time,
                    stats_sq,
                    stats_abs,
                    stats_count,
                    stats_last_time: eval_time,
                    next_check: start_time,
                    best_peak: None,
                };
                None
            }
            TrackState::Seeding {
                start_time,
                end_time,
                mut stats_sq,
                mut stats_abs,
                mut stats_count,
                mut stats_last_time,
                mut next_check,
                mut best_peak,
            } => {
                // Incrementally update running onset history stats in O(1) per sample.
                if eval_time > stats_last_time {
                    let from = stats_last_time.saturating_add(1).max(oldest_safe);
                    for t in from..=eval_time {
                        if self.has_sample(t) {
                            let s = self.sample_at(t);
                            stats_sq += s * s;
                            stats_abs += s.abs();
                            stats_count += 1;
                        }
                    }
                    stats_last_time = eval_time;
                }

                let max_onset_delay = self.max_onset_emission_delay_samples(t0) as f64;
                if eval_time < start_time {
                    self.state = TrackState::Seeding {
                        start_time,
                        end_time,
                        stats_sq,
                        stats_abs,
                        stats_count,
                        stats_last_time,
                        next_check,
                        best_peak,
                    };
                    return None;
                }

                // If an abrupt F0 jump shortened the published onset delay budget past the
                // pending window start, reset and reacquire cleanly.
                if (time as f64) - (start_time as f64) > max_onset_delay {
                    self.reset_tracking();
                    return None;
                }

                if eval_time < end_time {
                    // Incrementally inspect only newly confirmed samples for online onset lock.
                    let mark = self.try_online_seed_step(
                        start_time,
                        eval_time,
                        time,
                        max_onset_delay,
                        stats_sq,
                        stats_abs,
                        stats_count,
                        &mut next_check,
                        &mut best_peak,
                        f0,
                    );
                    if mark.is_some() {
                        return mark;
                    }
                    self.state = TrackState::Seeding {
                        start_time,
                        end_time,
                        stats_sq,
                        stats_abs,
                        stats_count,
                        stats_last_time,
                        next_check,
                        best_peak,
                    };
                    return None;
                }
                self.finalize_seed(start_time, end_time, time, max_onset_delay, f0)
            }
            TrackState::Tracking {
                prev_time,
                mut next_early_check,
                mut has_untested_peak,
                mut last_early_eval,
                mut early_evals,
            } => {
                let max_delay = self.max_tracked_emission_delay_samples(t0) as f64;
                let mut win = self.compute_search_window(prev_time, f0);
                win.win_start = win.win_start.max(oldest_safe);
                win.win_end = win.win_end.max(win.win_start.saturating_add(1));

                // Guard against overdue windows (e.g. abrupt F0 jump 70 Hz -> 1000 Hz or
                // skipped timestamps) so the published emission delay bound always holds.
                let overdue_end = win.win_end.saturating_add(GCI_MAX_CONTIGUOUS_GAP);
                if (time as f64) - win.t_pred > max_delay || eval_time > overdue_end {
                    self.reset_tracking();
                    return None;
                }

                if eval_time < win.win_end {
                    // Incrementally watch newly confirmed samples in O(1); cap early full-window
                    // checks to `MAX_EARLY_EVALS_PER_WINDOW` so worst-case work per window is O(W).
                    let win_confirm = win.win_start.saturating_add(GCI_EARLY_CONFIRM_MARGIN);
                    if eval_time >= win_confirm && early_evals < MAX_EARLY_EVALS_PER_WINDOW {
                        let confirm_end = eval_time - GCI_EARLY_CONFIRM_MARGIN;
                        let scan_from = next_early_check.max(win.win_start);
                        let min_early_amp = (0.45 * self.recent_peak_amp).max(GCI_MIN_RESIDUAL_AMP);
                        let polarity = self.dominant_polarity;
                        if scan_from <= confirm_end {
                            for t in scan_from..=confirm_end {
                                if self.has_sample(t)
                                    && self.sample_at(t).abs() >= min_early_amp
                                    && self.is_local_peak(t, polarity)
                                {
                                    has_untested_peak = true;
                                }
                            }
                            next_early_check = confirm_end.saturating_add(1);
                        }

                        let pred_floor = win.t_pred.floor().max(0.0) as u64;
                        let pred_confirm = pred_floor.saturating_add(GCI_EARLY_CONFIRM_MARGIN);
                        let next_allowed_eval =
                            last_early_eval.saturating_add(GCI_EARLY_CONFIRM_MARGIN);
                        let throttle_ok = last_early_eval == 0 || eval_time >= next_allowed_eval;

                        if eval_time >= pred_confirm && has_untested_peak && throttle_ok {
                            has_untested_peak = false;
                            last_early_eval = eval_time;
                            early_evals += 1;
                            self.state = TrackState::Tracking {
                                prev_time,
                                next_early_check,
                                has_untested_peak,
                                last_early_eval,
                                early_evals,
                            };
                            return self.try_early_tracked(&win, eval_time, time, max_delay, f0);
                        }
                    }

                    self.state = TrackState::Tracking {
                        prev_time,
                        next_early_check,
                        has_untested_peak,
                        last_early_eval,
                        early_evals,
                    };
                    return None;
                }

                self.finalize_tracked(&win, time, max_delay, f0)
            }
        }
    }

    /// Incrementally checks newly confirmed onset samples in O(1) per sample, avoiding
    /// quadratic per-sample rescanning during cold start while locking promptly on strong peaks.
    #[allow(clippy::too_many_arguments)]
    fn try_online_seed_step(
        &mut self,
        start_time: u64,
        eval_time: u64,
        emit_time: u64,
        max_onset_delay: f64,
        stats_sq: f64,
        stats_abs: f64,
        stats_count: usize,
        next_check: &mut u64,
        best_peak: &mut Option<(u64, f64)>,
        f0: &F0Estimate,
    ) -> Option<GciMark> {
        const MIN_HISTORY_SAMPLES: usize = 32;

        if eval_time < start_time.saturating_add(GCI_ONSET_CONFIRM_MARGIN) {
            return None;
        }
        let confirm_end = eval_time - GCI_ONSET_CONFIRM_MARGIN;
        let t0 = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let oldest_safe = self.oldest_safe_time();
        let guard = 0.55 * t0;

        let scan_from = (*next_check).max(start_time).max(oldest_safe);
        if scan_from <= confirm_end {
            for t in scan_from..=confirm_end {
                if !self.has_sample(t) {
                    continue;
                }
                let r = self.sample_at(t);
                let a_cur = r.abs();
                if a_cur <= GCI_MIN_RESIDUAL_AMP {
                    continue;
                }
                let a_prev = self.sample_before(t).abs();
                let a_next = self.sample_after(t).abs();
                if a_cur < a_prev || a_cur < a_next {
                    continue;
                }

                let polarity = if r >= 0.0 { 1.0 } else { -1.0 };
                let refined_time = self.refine_peak_time(t, polarity);
                if let Some(last_t) = self.last_emitted_time {
                    if refined_time <= last_t || (refined_time - last_t) < guard {
                        continue;
                    }
                }

                let env = self.local_envelope(t);
                let metric = 0.75 * a_cur + 0.25 * env;
                let better = match *best_peak {
                    Some((_, best_metric)) => metric > best_metric,
                    None => true,
                };
                if better {
                    *best_peak = Some((t, metric));
                }
            }
            *next_check = confirm_end.saturating_add(1);
        }

        if stats_count < MIN_HISTORY_SAMPLES {
            return None;
        }
        let (t_int, _) = (*best_peak)?;
        if t_int < oldest_safe || !self.has_sample(t_int) {
            *best_peak = None;
            return None;
        }

        let rms = (stats_sq / (stats_count as f64)).sqrt();
        let mean_abs = stats_abs / (stats_count as f64);
        if rms <= 1e-12 || mean_abs <= 1e-12 {
            return None;
        }

        let r = self.sample_at(t_int);
        let a_cur = r.abs();
        let crest = a_cur / rms;
        let peak_to_mad = a_cur / mean_abs;
        if crest < 3.0 || peak_to_mad < 4.2 {
            return None;
        }

        // Verify this peak dominates its immediate confirmation neighborhood (9 samples, O(1)).
        let nb_lo = t_int
            .saturating_sub(GCI_ONSET_CONFIRM_MARGIN)
            .max(oldest_safe);
        let nb_hi = t_int
            .saturating_add(GCI_ONSET_CONFIRM_MARGIN)
            .min(eval_time);
        for nb in nb_lo..=nb_hi {
            if nb != t_int && self.sample_at(nb).abs() > a_cur {
                return None;
            }
        }

        let polarity = if r >= 0.0 { 1.0 } else { -1.0 };
        let refined_time = self.refine_peak_time(t_int, polarity);
        if (emit_time as f64) - refined_time > max_onset_delay {
            return None;
        }
        if let Some(last_t) = self.last_emitted_time {
            if refined_time <= last_t || (refined_time - last_t) < guard {
                return None;
            }
        }

        Some(self.commit_seed_mark(t_int, refined_time, crest, 0.0, f0))
    }

    fn finalize_seed(
        &mut self,
        start_time: u64,
        end_time: u64,
        emit_time: u64,
        max_onset_delay: f64,
        f0: &F0Estimate,
    ) -> Option<GciMark> {
        let t0 = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let oldest_safe = self.oldest_safe_time();
        let scan_start = start_time.max(oldest_safe);
        let scan_end = end_time.min(
            self.latest_time
                .saturating_sub(GCI_LOOKAHEAD_SAMPLES as u64),
        );
        if scan_start > scan_end {
            self.reset_tracking();
            return None;
        }

        let mut win_rms_acc = 0.0;
        let mut win_abs_acc = 0.0;
        let mut count = 0usize;
        for t in scan_start..=scan_end {
            if !self.has_sample(t) {
                continue;
            }
            let r = self.sample_at(t);
            win_rms_acc += r * r;
            win_abs_acc += r.abs();
            count += 1;
        }
        if count == 0 {
            self.reset_tracking();
            return None;
        }
        let rms = (win_rms_acc / (count as f64)).sqrt();
        let mean_abs = win_abs_acc / (count as f64);
        if rms <= 1e-12 || mean_abs <= 1e-12 {
            self.reset_tracking();
            return None;
        }

        let guard = 0.55 * t0;
        let mut best: Option<(u64, f64, f64, f64, f64)> = None; // (t, refined, metric, crest, pcorr)

        for t in scan_start..=scan_end {
            if !self.has_sample(t) {
                continue;
            }
            let r = self.sample_at(t);
            let a_cur = r.abs();
            if a_cur <= GCI_MIN_RESIDUAL_AMP {
                continue;
            }
            let a_prev = self.sample_before(t).abs();
            let a_next = self.sample_after(t).abs();
            if a_cur < a_prev || a_cur < a_next {
                continue;
            }

            // Scale-invariant pulse evidence gate: either genuinely impulsive OR
            // cycle-consistent with `t - T0` (accepts smooth falsetto, rejects white noise).
            let crest = a_cur / rms;
            let peak_to_mad = a_cur / mean_abs;
            let impulsive = crest >= 3.0 && peak_to_mad >= 4.2;
            let prev_corr = if impulsive {
                0.0
            } else {
                self.previous_cycle_correlation(t, t0)
            };
            let periodic_smooth = crest >= 1.25 && prev_corr >= 0.65;
            if !impulsive && !periodic_smooth {
                continue;
            }

            let polarity = if r >= 0.0 { 1.0 } else { -1.0 };
            let refined_time = self.refine_peak_time(t, polarity);
            if (emit_time as f64) - refined_time > max_onset_delay {
                continue;
            }
            if let Some(last_t) = self.last_emitted_time {
                if refined_time <= last_t || (refined_time - last_t) < guard {
                    continue;
                }
            }

            let env = self.local_envelope(t);
            // Strictly even in r -> 100% polarity-invariant onset selection.
            let metric = 0.75 * a_cur + 0.25 * env;
            let is_better = match best {
                Some((_, _, best_metric, _, _)) => metric > best_metric,
                None => true,
            };
            if is_better {
                best = Some((t, refined_time, metric, crest, prev_corr));
            }
        }

        let Some((t_int, refined_time, _, crest, prev_corr)) = best else {
            self.reset_tracking();
            return None;
        };

        Some(self.commit_seed_mark(t_int, refined_time, crest, prev_corr, f0))
    }

    fn commit_seed_mark(
        &mut self,
        t_int: u64,
        refined_time: f64,
        crest: f64,
        prev_corr: f64,
        f0: &F0Estimate,
    ) -> GciMark {
        let r_peak = self.sample_at(t_int);
        let polarity = if r_peak >= 0.0 { 1.0 } else { -1.0 };
        let crest_conf = ((crest.clamp(1.0, 5.0) - 1.0) / 3.0).clamp(0.35, 0.95);
        let corr_conf = (0.35 + 0.55 * prev_corr).clamp(0.35, 0.90);
        let confidence = crest_conf.max(corr_conf);

        let period_pred = self.compute_period_pred(f0);
        // Segment onset contract: no continuous prior GCI exists, so `period_prev` is
        // initialized to the clamped single-cycle `f0.period_low` estimate.
        let period_prev = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);

        self.dominant_polarity = polarity;
        self.polarity_ema = polarity;
        self.recent_peak_amp = r_peak.abs();
        self.last_confidence = confidence;
        self.consecutive_predicted = 0;
        self.last_emitted_time = Some(refined_time);
        self.update_template(t_int, period_prev, 1.0);

        self.state = TrackState::Tracking {
            prev_time: refined_time,
            next_early_check: 0,
            has_untested_peak: false,
            last_early_eval: 0,
            early_evals: 0,
        };

        GciMark {
            time: refined_time,
            period_prev,
            period_next_pred: period_pred,
            confidence,
            polarity,
            predicted: false,
            segment_start: true,
        }
    }

    /// Evaluates all eligible candidates within `win.win_start..=scan_end`, applying
    /// amplitude, full-cycle prominence/correlation, emission-delay bound, and refined
    /// double-detection guards BEFORE selecting the highest-J candidate.
    fn select_best_tracked_candidate(
        &self,
        win: &SearchWindow,
        scan_end: u64,
        emit_time: u64,
        max_delay: f64,
        f0: &F0Estimate,
        early_mode: bool,
    ) -> Option<(TrackedCandidate, f64)> {
        const W_PEAK: f64 = 0.50;
        const W_CORR: f64 = 0.35;
        const W_TIMING: f64 = 0.25;
        const DETECT_THRESHOLD: f64 = 0.30;

        if win.win_start > scan_end {
            return None;
        }

        let base_t0 = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let oldest_safe = self.oldest_safe_time();

        // Pass 1a: compute search-window peak normalization (strictly even in residual).
        let mut win_max_abs = 0.0_f64;
        let mut win_max_env = 0.0_f64;
        let mut win_count = 0usize;

        for t in win.win_start..=scan_end {
            if !self.has_sample(t) {
                continue;
            }
            let a = self.sample_at(t).abs();
            if a > win_max_abs {
                win_max_abs = a;
            }
            let e = self.local_envelope(t);
            if e > win_max_env {
                win_max_env = e;
            }
            win_count += 1;
        }
        if win_count == 0 {
            return None;
        }

        // Pass 1b: compute full-cycle RMS and mean-abs over one estimated period ending at
        // `scan_end` so crest factor reflects the full glottal cycle rather than only the narrow
        // peak-centered search window (essential for smooth falsetto residuals).
        let cycle_start = scan_end
            .saturating_sub(base_t0.round().max(16.0) as u64)
            .max(oldest_safe);
        let mut rms_acc = 0.0_f64;
        let mut abs_acc = 0.0_f64;
        let mut cycle_count = 0usize;
        for t in cycle_start..=scan_end {
            if !self.has_sample(t) {
                continue;
            }
            let r = self.sample_at(t);
            rms_acc += r * r;
            abs_acc += r.abs();
            cycle_count += 1;
        }
        if cycle_count == 0 {
            return None;
        }

        let cycle_rms = (rms_acc / (cycle_count as f64)).sqrt();
        let cycle_mean_abs = abs_acc / (cycle_count as f64);

        // In early-finalization mode, anchor amplitude normalization closer to recent_peak_amp
        // so a weaker pre-peak artifact cannot look artificially strong before the true peak.
        let recent_floor = if early_mode { 0.85 } else { 0.35 };
        let amp_scale = win_max_abs
            .max(recent_floor * self.recent_peak_amp)
            .max(1e-12);
        let env_scale = win_max_env
            .max(recent_floor * self.recent_peak_amp)
            .max(1e-12);
        let polarity = self.dominant_polarity;
        let min_guard_time = win.prev_time + 0.55 * base_t0;

        // Pass 2: filter every candidate for eligibility BEFORE selecting max J(t).
        let mut best: Option<TrackedCandidate> = None;

        for t in win.win_start..=scan_end {
            if !self.has_sample(t) {
                continue;
            }
            let r_cur = self.sample_at(t);
            let abs_amp = r_cur.abs();
            if abs_amp <= GCI_MIN_RESIDUAL_AMP || abs_amp < 0.18 * self.recent_peak_amp {
                continue;
            }
            if !self.is_local_peak(t, polarity) {
                continue;
            }

            // Refine peak timestamp and enforce delay bound + monotonicity + double-detection
            // guard BEFORE selecting J(t).
            let refined_time = self.refine_peak_time(t, polarity);
            if (emit_time as f64) - refined_time > max_delay || refined_time < min_guard_time {
                continue;
            }
            if let Some(last_t) = self.last_emitted_time {
                if refined_time <= last_t {
                    continue;
                }
            }

            // Scale-invariant pulse evidence gate: reject stationary noise while accepting
            // both impulsive glottal spikes and smooth periodic (falsetto-like) residuals.
            let crest = abs_amp / (cycle_rms + 1e-12);
            let peak_to_mad = abs_amp / (cycle_mean_abs + 1e-12);
            let s_corr = self.correlate_with_template(t, win.period_pred);
            let impulsive_ok = crest >= 2.8 && peak_to_mad >= 3.8 && s_corr >= 0.25;
            let smooth_periodic_ok = !impulsive_ok
                && s_corr >= 0.65
                && crest >= 1.25
                && self.previous_cycle_correlation(t, win.period_pred) >= 0.60;
            if !impulsive_ok && !smooth_periodic_ok {
                continue;
            }

            let s_cur = polarity * r_cur;
            let e_cur = self.local_envelope(t);
            let signed_norm = (s_cur.max(0.0) / amp_scale).min(1.0);
            let env_norm = (e_cur / env_scale).min(1.0);
            let s_peak = 0.75 * signed_norm + 0.25 * env_norm;
            let s_timing = (((t as f64) - win.t_pred).abs() / win.half_win).clamp(0.0, 1.5);
            let score = W_PEAK * s_peak + W_CORR * s_corr - W_TIMING * s_timing;

            if score < DETECT_THRESHOLD {
                continue;
            }

            let is_better = match best {
                Some(prev_best) => score > prev_best.score,
                None => true,
            };
            if is_better {
                best = Some(TrackedCandidate {
                    t_int: t,
                    refined_time,
                    score,
                    s_peak,
                    s_corr,
                    s_timing,
                    crest,
                    abs_amp,
                });
            }
        }

        best.map(|cand| (cand, amp_scale))
    }

    fn try_early_tracked(
        &mut self,
        win: &SearchWindow,
        eval_time: u64,
        emit_time: u64,
        max_delay: f64,
        f0: &F0Estimate,
    ) -> Option<GciMark> {
        let (cand, amp_scale) =
            self.select_best_tracked_candidate(win, eval_time, emit_time, max_delay, f0, true)?;
        let confirmed_past_peak = eval_time >= cand.t_int.saturating_add(GCI_EARLY_CONFIRM_MARGIN);
        let clear_peak = cand.score >= 0.58
            && cand.s_corr >= 0.55
            && cand.s_peak >= 0.70
            && cand.abs_amp >= 0.45 * self.recent_peak_amp;

        if confirmed_past_peak && clear_peak {
            return Some(self.commit_tracked_mark(win, cand, amp_scale, f0));
        }
        None
    }

    fn finalize_tracked(
        &mut self,
        win: &SearchWindow,
        emit_time: u64,
        max_delay: f64,
        f0: &F0Estimate,
    ) -> Option<GciMark> {
        let scan_end = win.win_end.min(
            self.latest_time
                .saturating_sub(GCI_LOOKAHEAD_SAMPLES as u64),
        );
        if let Some((cand, amp_scale)) =
            self.select_best_tracked_candidate(win, scan_end, emit_time, max_delay, f0, false)
        {
            return Some(self.commit_tracked_mark(win, cand, amp_scale, f0));
        }

        // No eligible peak found in the search window -> short-term predicted fallback.
        self.emit_predicted_fallback(win.prev_time, win.t_pred, emit_time, max_delay, f0)
    }

    fn commit_tracked_mark(
        &mut self,
        win: &SearchWindow,
        cand: TrackedCandidate,
        amp_scale: f64,
        f0: &F0Estimate,
    ) -> GciMark {
        let period_prev = cand.refined_time - win.prev_time;
        let prominence_clarity = ((cand.crest - 1.3) / 3.0)
            .clamp(0.0, 1.0)
            .max(cand.s_corr.clamp(0.0, 1.0));
        let peak_clarity = (0.65 * cand.s_peak + 0.35 * prominence_clarity).clamp(0.0, 1.0);
        let corr_clarity = ((cand.s_corr + 0.1) / 1.1).clamp(0.0, 1.0);
        let timing_clarity = (1.0 - 0.5 * cand.s_timing).clamp(0.0, 1.0);
        let confidence =
            (0.40 * peak_clarity + 0.40 * corr_clarity + 0.20 * timing_clarity).clamp(0.0, 1.0);

        // Smooth polarity update (sign-symmetric under global waveform inversion).
        let signed_ratio = self.sample_at(cand.t_int) / amp_scale;
        self.polarity_ema = 0.85 * self.polarity_ema + 0.15 * signed_ratio;
        if self.polarity_ema.abs() > 0.05 {
            self.dominant_polarity = if self.polarity_ema >= 0.0 { 1.0 } else { -1.0 };
        }

        self.recent_peak_amp = 0.75 * self.recent_peak_amp + 0.25 * cand.abs_amp;
        self.last_confidence = confidence;
        self.consecutive_predicted = 0;
        self.last_emitted_time = Some(cand.refined_time);

        // Update cycle template faster when correlation is lower, smoother when steady.
        let tpl_blend = (0.35 + 0.25 * (1.0 - corr_clarity)).clamp(0.25, 0.60);
        self.update_template(cand.t_int, win.period_pred, tpl_blend);

        let next_period_pred = self.compute_period_pred(f0);
        self.state = TrackState::Tracking {
            prev_time: cand.refined_time,
            next_early_check: 0,
            has_untested_peak: false,
            last_early_eval: 0,
            early_evals: 0,
        };

        GciMark {
            time: cand.refined_time,
            period_prev,
            period_next_pred: next_period_pred,
            confidence,
            polarity: self.dominant_polarity,
            predicted: false,
            segment_start: false,
        }
    }

    fn emit_predicted_fallback(
        &mut self,
        prev_time: f64,
        t_pred: f64,
        emit_time: u64,
        max_delay: f64,
        f0: &F0Estimate,
    ) -> Option<GciMark> {
        if self.consecutive_predicted >= MAX_CONSECUTIVE_PREDICTED {
            self.reset_tracking();
            return None;
        }

        let base_t0 = f0
            .period_low
            .clamp(self.min_period_low, self.max_period_low);
        let min_guard_time = prev_time + 0.55 * base_t0;
        let fallback_time = t_pred.max(min_guard_time);
        let overdue = (emit_time as f64) - fallback_time > max_delay;
        if fallback_time > MAX_GCI_TIMESTAMP as f64 || overdue {
            self.reset_tracking();
            return None;
        }
        if let Some(last_t) = self.last_emitted_time {
            if fallback_time <= last_t {
                self.reset_tracking();
                return None;
            }
        }

        self.consecutive_predicted += 1;
        let confidence = (self.last_confidence * 0.72).clamp(0.05, 0.75);
        self.last_confidence = confidence;
        // Gently relax peak amplitude expectation during dropout so real recovery re-locks cleanly.
        self.recent_peak_amp *= 0.90;
        self.last_emitted_time = Some(fallback_time);

        let next_period_pred = self.compute_period_pred(f0);
        self.state = TrackState::Tracking {
            prev_time: fallback_time,
            next_early_check: 0,
            has_untested_peak: false,
            last_early_eval: 0,
            early_evals: 0,
        };

        Some(GciMark {
            time: fallback_time,
            period_prev: fallback_time - prev_time,
            period_next_pred: next_period_pred,
            confidence,
            polarity: self.dominant_polarity,
            predicted: true,
            segment_start: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Simple deterministic PRNG (xorshift64*) for reproducible white-noise tests.
    struct XorShift64(u64);
    impl XorShift64 {
        fn new(seed: u64) -> Self {
            Self(seed.max(1))
        }
        fn next_f64(&mut self) -> f64 {
            let mut x = self.0;
            x ^= x >> 12;
            x ^= x << 25;
            x ^= x >> 27;
            self.0 = x;
            let u = (x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 11) as f64 / ((1u64 << 53) as f64);
            2.0 * u - 1.0
        }
    }

    /// Band-limited fractional-position glottal-like excitation pulse (raised-cosine-windowed sinc).
    /// Peak sits cleanly at `t == center` with positive polarity.
    fn eval_glottal_pulse(t: f64, center: f64) -> f64 {
        let d = t - center;
        let radius = 4.0;
        if d.abs() >= radius {
            return 0.0;
        }
        let sinc = if d.abs() < 1e-9 {
            1.0
        } else {
            let x = PI * d * 0.65;
            x.sin() / x
        };
        let win = 0.5 * (1.0 + (PI * d / radius).cos());
        sinc * win
    }

    /// Synthesize a fractional-period pulse train and its exact ground-truth GCI instants.
    fn synth_pulse_train(sample_rate: f64, f0_hz: f64, num_samples: usize) -> (Vec<f64>, Vec<f64>) {
        let period = sample_rate / f0_hz;
        let mut gcis = Vec::new();
        let mut pos = 0.4 * period + 5.3;
        while pos < (num_samples as f64) - 5.0 {
            gcis.push(pos);
            pos += period;
        }
        let mut signal = vec![0.0; num_samples];
        for &c in &gcis {
            let lo = ((c - 4.0).floor().max(0.0)) as usize;
            let hi = ((c + 4.0).ceil().min((num_samples - 1) as f64)) as usize;
            for (n, s) in signal[lo..=hi].iter_mut().enumerate() {
                *s += eval_glottal_pulse((lo + n) as f64, c);
            }
        }
        (signal, gcis)
    }

    /// Two-formant all-pole vocal-tract filter (F1 = 550 Hz, F2 = 1650 Hz) to test formant robustness.
    fn apply_two_formant_filter(input: &[f64], sample_rate: f64) -> Vec<f64> {
        let mut out = input.to_vec();
        for &(freq, bw) in &[(550.0_f64, 70.0_f64), (1650.0_f64, 110.0_f64)] {
            let r = (-PI * bw / sample_rate).exp();
            let a1 = -2.0 * r * (2.0 * PI * freq / sample_rate).cos();
            let a2 = r * r;
            let mut y1 = 0.0;
            let mut y2 = 0.0;
            for x in &mut out {
                let y = *x - a1 * y1 - a2 * y2;
                y2 = y1;
                y1 = y;
                *x = y;
            }
        }
        let rms = (out.iter().map(|v| v * v).sum::<f64>() / out.len().max(1) as f64).sqrt();
        if rms > 1e-12 {
            let gain = 0.3 / rms;
            for v in &mut out {
                *v *= gain;
            }
        }
        out
    }

    fn cents_error(measured_hz: f64, true_hz: f64) -> f64 {
        (1200.0 * (measured_hz / true_hz).log2()).abs()
    }

    #[test]
    fn invalid_sample_rates_fail_fast() {
        for &bad_sr in &[
            0.0,
            -24_000.0,
            8_000.0,
            15_999.0,
            26_001.0,
            48_000.0,
            f64::NAN,
            f64::INFINITY,
        ] {
            assert!(
                F0Estimator::new(bad_sr).is_err(),
                "F0Estimator should reject {bad_sr}"
            );
            assert!(
                GciDetector::new(bad_sr).is_err(),
                "GciDetector should reject {bad_sr}"
            );
        }
        assert!(F0Estimator::new(22_050.0).is_ok());
        assert!(F0Estimator::new(24_000.0).is_ok());
        assert!(GciDetector::new(22_050.0).is_ok());
        assert!(GciDetector::new(24_000.0).is_ok());
    }

    #[test]
    fn input_periodicity_uses_only_audio_even_when_either_channel_can_track_f0() {
        let rate = 24_000.0;
        let mut estimator = F0Estimator::new(rate).unwrap();
        for input_has_tone in [true, false] {
            estimator.reset();
            for time in 0..4800 {
                let tone = (2.0 * PI * 150.0 * f64::from(time) / rate).sin();
                let (audio, residual) = if input_has_tone {
                    (tone, 0.0)
                } else {
                    (0.0, tone)
                };
                estimator.push_low_pair(audio, residual);
            }
            let f0 = estimator.latest();
            assert!(f0.voiced && f0.voicing_confidence > 0.9);
            assert!((f0.f0_hz - 150.0).abs() < 1.0);
            if input_has_tone {
                assert!(estimator.acoustic_periodicity() > 0.9);
            } else {
                assert_eq!(estimator.acoustic_periodicity(), 0.0);
            }
        }
    }

    #[test]
    fn f0_accuracy_across_full_range() {
        let freqs = [
            55.0, 60.0, 65.0, 70.0, 100.0, 150.0, 250.0, 400.0, 800.0, 1_000.0,
        ];
        let rates = [24_000.0, 22_050.0];

        for &sr in &rates {
            for &f0_true in &freqs {
                let num_samples = (sr * 0.25) as usize;
                let (residual, _) = synth_pulse_train(sr, f0_true, num_samples);
                let formant_audio = apply_two_formant_filter(&residual, sr);

                for (label, audio) in [("pulse", &residual), ("formant", &formant_audio)] {
                    let mut est = F0Estimator::new(sr).unwrap();
                    let steady_start = (sr * 0.08) as usize;
                    let mut steady_estimates = Vec::new();

                    for n in 0..num_samples {
                        let dc_audio = audio[n] + 0.25;
                        let dc_res = residual[n] - 0.15;
                        if let Some(f0) = est.push_low_pair(dc_audio, dc_res) {
                            if n >= steady_start {
                                steady_estimates.push(f0);
                            }
                        }
                    }

                    assert!(
                        !steady_estimates.is_empty(),
                        "expected steady estimates for sr={sr}, f0={f0_true}, mode={label}"
                    );

                    for f0 in &steady_estimates {
                        assert!(
                            f0.voiced,
                            "expected voiced for sr={sr}, f0={f0_true}, mode={label}, conf={}",
                            f0.voicing_confidence
                        );
                        let err = cents_error(f0.f0_hz, f0_true);
                        assert!(
                            err < 15.0,
                            "F0 error too high for sr={sr}, f0={f0_true}, mode={label}: got {:.2} Hz ({:.2} cents)",
                            f0.f0_hz,
                            err
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn f0_harmonic_balance_shift_and_genuine_octave_transitions() {
        let sr = 24_000.0;

        // 1) Regression: starting both inputs with 0.2*sin(150 Hz) and adding sin(300 Hz) at
        // sample 4800 preserves the true 150 Hz fundamental and must NOT jump to ~300 Hz.
        {
            let mut est = F0Estimator::new(sr).unwrap();
            let total = 12_000usize;
            for n in 0..total {
                let t = (n as f64) / sr;
                let base = 0.2 * (2.0 * PI * 150.0 * t).sin();
                let x = if n >= 4_800 {
                    base + (2.0 * PI * 300.0 * t).sin()
                } else {
                    base
                };
                if let Some(f0) = est.push_low_pair(x, x) {
                    if (1_800..4_800).contains(&n) {
                        assert!(f0.voiced);
                        assert!(
                            cents_error(f0.f0_hz, 150.0) < 15.0,
                            "pre-shift F0 drifted at n={n}: {:.2} Hz",
                            f0.f0_hz
                        );
                    } else if n >= 4_800 {
                        if f0.voiced {
                            assert!(
                                cents_error(f0.f0_hz, 150.0) < 25.0,
                                "false octave jump during/after harmonic shift at n={n}: {:.2} Hz",
                                f0.f0_hz
                            );
                        }
                        if n >= 5_600 {
                            assert!(f0.voiced);
                            assert!(
                                cents_error(f0.f0_hz, 150.0) < 15.0,
                                "false octave-up after adding 2nd harmonic at n={n}: {:.2} Hz",
                                f0.f0_hz
                            );
                        }
                    }
                }
            }
        }

        // 2) Both inputs active and clean, where one carries only the 2nd harmonic (300 Hz)
        // and the other carries the true 150 Hz fundamental + 300 Hz: union scoring must keep
        // the 150 Hz hypothesis from the informative channel regardless of which channel it is.
        for fundamental_in_audio in [true, false] {
            let mut est = F0Estimator::new(sr).unwrap();
            for n in 0..8_000usize {
                let t = (n as f64) / sr;
                let w = 2.0 * PI * 150.0 * t;
                let with_f0 = 0.6 * w.sin() + 0.25 * (2.0 * w).sin();
                let second_only = 0.6 * (2.0 * w).sin();
                let (audio, res) = if fundamental_in_audio {
                    (with_f0, second_only)
                } else {
                    (second_only, with_f0)
                };
                if let Some(f0) = est.push_low_pair(audio, res) {
                    if n >= 2_400 {
                        assert!(f0.voiced);
                        assert!(
                            cents_error(f0.f0_hz, 150.0) < 15.0,
                            "dual-channel candidate union failed (fundamental_in_audio={fundamental_in_audio}) at n={n}: {:.2} Hz",
                            f0.f0_hz
                        );
                    }
                }
            }
        }

        // 3) Genuine octave-up (150 -> 300 Hz) and octave-down (300 -> 150 Hz) transitions
        // when only one input (either low-band audio OR LPC residual) is clean and the other
        // is white noise, verifying per-input candidate union and reliability weighting.
        for clean_audio_only in [true, false] {
            let mut est = F0Estimator::new(sr).unwrap();
            let mut rng = XorShift64::new(if clean_audio_only { 101 } else { 202 });
            let total = 18_000usize;
            let mut phase = 0.0_f64;

            for n in 0..total {
                let target_hz = if n < 6_000 {
                    150.0
                } else if n < 12_000 {
                    300.0
                } else {
                    150.0
                };
                phase += 2.0 * PI * target_hz / sr;
                let clean = 0.6 * phase.sin() + 0.25 * (2.0 * phase).sin();
                let noise = 0.25 * rng.next_f64();
                let (audio, res) = if clean_audio_only {
                    (clean, noise)
                } else {
                    (noise, clean)
                };

                if let Some(f0) = est.push_low_pair(audio, res) {
                    let in_seg1 = (1_800..5_800).contains(&n);
                    let in_seg2 = (7_800..11_800).contains(&n);
                    if in_seg1 || in_seg2 || n >= 13_800 {
                        assert!(
                            f0.voiced,
                            "expected voiced at n={n} (clean_audio_only={clean_audio_only})"
                        );
                        let err = cents_error(f0.f0_hz, target_hz);
                        assert!(
                            err < 15.0,
                            "octave transition error at n={n} (target={target_hz}, clean_audio_only={clean_audio_only}): got {:.2} Hz ({:.2} cents)",
                            f0.f0_hz,
                            err
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn f0_odd_block_split_and_reset_continuity() {
        let sr = 24_000.0;
        let num_samples = (sr * 0.25) as usize;
        let (residual, _) = synth_pulse_train(sr, 173.5, num_samples);
        let audio = apply_two_formant_filter(&residual, sr);

        // Reference continuous sample-by-sample run.
        let mut ref_est = F0Estimator::new(sr).unwrap();
        let mut ref_out = Vec::new();
        for n in 0..num_samples {
            if let Some(f0) = ref_est.push_low_pair(audio[n], residual[n]) {
                ref_out.push((n, f0));
            }
        }
        assert!(ref_out.len() > 80);

        // Odd/irregular block split run must yield bit-for-bit identical hop timestamps and values.
        let block_sizes = [1usize, 3, 7, 13, 5, 19, 11, 29, 2, 17, 37, 23];
        let mut split_est = F0Estimator::new(sr).unwrap();
        let mut split_out = Vec::new();
        let mut pos = 0usize;
        let mut b_idx = 0usize;
        while pos < num_samples {
            let len = block_sizes[b_idx % block_sizes.len()].min(num_samples - pos);
            b_idx += 1;
            for n in pos..pos + len {
                if let Some(f0) = split_est.push_low_pair(audio[n], residual[n]) {
                    split_out.push((n, f0));
                }
            }
            pos += len;
        }
        assert_eq!(ref_out.len(), split_out.len());
        for ((rn, rf), (sn, sf)) in ref_out.iter().zip(split_out.iter()) {
            assert_eq!(rn, sn);
            assert_eq!(rf.voiced, sf.voiced);
            assert_eq!(rf.f0_hz.to_bits(), sf.f0_hz.to_bits());
            assert_eq!(rf.period_low.to_bits(), sf.period_low.to_bits());
            assert_eq!(
                rf.voicing_confidence.to_bits(),
                sf.voicing_confidence.to_bits()
            );
            assert_eq!(rf.period_rate.to_bits(), sf.period_rate.to_bits());
        }

        // Reset mid-hop / mid-decimation-phase and rerun: output must match fresh run bit-for-bit.
        ref_est.push_low_pair(0.42, -0.37); // leave odd decim_phase and nonzero hop_counter
        ref_est.reset();
        assert!(!ref_est.latest().voiced);
        let mut rerun_out = Vec::new();
        for n in 0..num_samples {
            if let Some(f0) = ref_est.push_low_pair(audio[n], residual[n]) {
                rerun_out.push((n, f0));
            }
        }
        assert_eq!(ref_out.len(), rerun_out.len());
        for ((rn, rf), (an, af)) in ref_out.iter().zip(rerun_out.iter()) {
            assert_eq!(rn, an);
            assert_eq!(rf.f0_hz.to_bits(), af.f0_hz.to_bits());
            assert_eq!(rf.period_low.to_bits(), af.period_low.to_bits());
            assert_eq!(
                rf.voicing_confidence.to_bits(),
                af.voicing_confidence.to_bits()
            );
        }
    }

    #[test]
    fn gci_subsample_accuracy_both_rates() {
        let rates = [24_000.0, 22_050.0];
        let freqs = [85.0, 113.7, 130.0, 220.0, 440.0];

        for &sr in &rates {
            for &f0_true in &freqs {
                let num_samples = (sr * 0.30) as usize;
                let (residual, true_gcis) = synth_pulse_train(sr, f0_true, num_samples);
                let formant_audio = apply_two_formant_filter(&residual, sr);

                let mut f0_est = F0Estimator::new(sr).unwrap();
                let mut gci_det = GciDetector::new(sr).unwrap();
                assert!((1..=6).contains(&gci_det.lookahead_samples()));

                let mut marks = Vec::new();
                for n in 0..num_samples {
                    let _ = f0_est.push_low_pair(formant_audio[n], residual[n]);
                    let f0 = f0_est.latest();
                    if let Some(m) = gci_det.push_residual(n as u64, residual[n], &f0) {
                        marks.push(m);
                    }
                }

                // 1-to-1 ground-truth matching across steady interval [0.08 s .. end - 0.02 s].
                let lock_t = sr * 0.08;
                let end_t = (num_samples as f64) - sr * 0.02;
                let expected: Vec<f64> = true_gcis
                    .iter()
                    .copied()
                    .filter(|t| (lock_t..=end_t).contains(t))
                    .collect();
                let detected: Vec<&GciMark> = marks
                    .iter()
                    .filter(|m| (lock_t..=end_t).contains(&m.time))
                    .collect();

                assert!(
                    expected.len() >= 10,
                    "expected >= 10 steady cycles for sr={sr}, f0={f0_true}"
                );
                assert_eq!(
                    detected.len(),
                    expected.len(),
                    "1-to-1 GCI count mismatch for sr={sr}, f0={f0_true}: detected={}, expected={}",
                    detected.len(),
                    expected.len()
                );

                let mut prev_t = -1.0_f64;
                let mut max_err = 0.0_f64;
                let mut predicted_count = 0usize;
                for (m, &gt) in detected.iter().zip(expected.iter()) {
                    assert!(m.time > prev_t, "GCI timestamps must be strictly monotonic");
                    prev_t = m.time;
                    if m.predicted {
                        predicted_count += 1;
                    }
                    assert!(
                        m.confidence > 0.5,
                        "low GCI confidence on clean sr={sr}, f0={f0_true}: {}",
                        m.confidence
                    );
                    let err = (m.time - gt).abs();
                    if err > max_err {
                        max_err = err;
                    }
                }

                assert_eq!(
                    predicted_count, 0,
                    "expected all steady GCIs to be measured for sr={sr}, f0={f0_true}"
                );
                assert!(
                    max_err < 0.5,
                    "GCI sub-sample error too high for sr={sr}, f0={f0_true}: max_err={max_err:.4}"
                );
            }
        }
    }

    #[test]
    fn gci_polarity_invariance_both_rates() {
        for &sr in &[24_000.0, 22_050.0] {
            let f0_true = 147.3;
            let num_samples = (sr * 0.25) as usize;
            let (residual, _) = synth_pulse_train(sr, f0_true, num_samples);
            let audio = apply_two_formant_filter(&residual, sr);

            let run = |sign: f64| -> Vec<GciMark> {
                let mut f0_est = F0Estimator::new(sr).unwrap();
                let mut gci_det = GciDetector::new(sr).unwrap();
                let mut marks = Vec::new();
                for n in 0..num_samples {
                    let _ = f0_est.push_low_pair(sign * audio[n], sign * residual[n]);
                    let f0 = f0_est.latest();
                    if let Some(m) = gci_det.push_residual(n as u64, sign * residual[n], &f0) {
                        marks.push(m);
                    }
                }
                marks
            };

            let pos_marks = run(1.0);
            let neg_marks = run(-1.0);

            assert_eq!(
                pos_marks.len(),
                neg_marks.len(),
                "mark count should match under sign flip at sr={sr}"
            );
            assert!(pos_marks.len() > 15);

            for (p, n) in pos_marks.iter().zip(neg_marks.iter()) {
                assert!(
                    (p.time - n.time).abs() < 1e-9,
                    "GCI time shifted under sign flip at sr={sr}: pos={} vs neg={}",
                    p.time,
                    n.time
                );
                assert!(
                    (p.polarity + n.polarity).abs() < 1e-12,
                    "polarity must flip cleanly at sr={sr}: pos={} vs neg={}",
                    p.polarity,
                    n.polarity
                );
                assert!((p.confidence - n.confidence).abs() < 1e-9);
                assert_eq!(p.predicted, n.predicted);
                assert_eq!(p.segment_start, n.segment_start);
            }
        }
    }

    #[test]
    fn pitch_glide_and_vibrato_tracking() {
        let sr = 24_000.0;

        // 1) Linear chirp 100 Hz -> 250 Hz over 0.5 seconds.
        {
            let duration = 0.5_f64;
            let num_samples = (sr * duration) as usize;
            let f_start = 100.0;
            let f_end = 250.0;
            let mut gcis = Vec::new();
            let mut phase = 0.0_f64;
            for n in 0..num_samples {
                let t = (n as f64) / sr;
                let f_inst = f_start + (f_end - f_start) * (t / duration);
                let next_phase = phase + f_inst / sr;
                if next_phase >= 1.0 {
                    let frac = (1.0 - phase) / (next_phase - phase);
                    let gci_t = (n as f64) + frac;
                    if gci_t < (num_samples - 5) as f64 {
                        gcis.push(gci_t);
                    }
                    phase = next_phase - 1.0;
                } else {
                    phase = next_phase;
                }
            }

            let mut residual = vec![0.0; num_samples];
            for &c in &gcis {
                let lo = ((c - 4.0).floor().max(0.0)) as usize;
                let hi = ((c + 4.0).ceil().min((num_samples - 1) as f64)) as usize;
                for (i, s) in residual[lo..=hi].iter_mut().enumerate() {
                    *s += eval_glottal_pulse((lo + i) as f64, c);
                }
            }
            let audio = apply_two_formant_filter(&residual, sr);

            let mut f0_est = F0Estimator::new(sr).unwrap();
            let mut gci_det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for n in 0..num_samples {
                let _ = f0_est.push_low_pair(audio[n], residual[n]);
                let f0 = f0_est.latest();
                if let Some(m) = gci_det.push_residual(n as u64, residual[n], &f0) {
                    marks.push(m);
                }
            }

            let lock_t = sr * 0.08;
            let end_t = (num_samples as f64) - sr * 0.02;
            let expected_gcis: Vec<f64> = gcis
                .iter()
                .copied()
                .filter(|t| (lock_t..=end_t).contains(t))
                .collect();
            let detected_gcis: Vec<&GciMark> = marks
                .iter()
                .filter(|m| (lock_t..=end_t).contains(&m.time))
                .collect();

            assert_eq!(
                detected_gcis.len(),
                expected_gcis.len(),
                "chirp should have no missed or doubled GCIs (detected={}, expected={})",
                detected_gcis.len(),
                expected_gcis.len()
            );

            let predicted_count = detected_gcis.iter().filter(|m| m.predicted).count();
            assert_eq!(
                predicted_count, 0,
                "chirp steady marks should all be measured, got {predicted_count} predicted"
            );

            for (m, &gt) in detected_gcis.iter().zip(expected_gcis.iter()) {
                assert!(
                    (m.time - gt).abs() < 0.75,
                    "chirp GCI error too large: detected={:.2}, expected={:.2}",
                    m.time,
                    gt
                );
            }
        }

        // 2) 5 Hz vibrato (±1 semitone around 200 Hz) over 0.6 seconds.
        {
            let duration = 0.6_f64;
            let num_samples = (sr * duration) as usize;
            let f_base = 200.0;
            let mut gcis = Vec::new();
            let mut phase = 0.0_f64;
            for n in 0..num_samples {
                let t = (n as f64) / sr;
                let semitones = (2.0 * PI * 5.0 * t).sin();
                let f_inst = f_base * 2.0_f64.powf(semitones / 12.0);
                let next_phase = phase + f_inst / sr;
                if next_phase >= 1.0 {
                    let frac = (1.0 - phase) / (next_phase - phase);
                    let gci_t = (n as f64) + frac;
                    if gci_t < (num_samples - 5) as f64 {
                        gcis.push(gci_t);
                    }
                    phase = next_phase - 1.0;
                } else {
                    phase = next_phase;
                }
            }

            let mut residual = vec![0.0; num_samples];
            for &c in &gcis {
                let lo = ((c - 4.0).floor().max(0.0)) as usize;
                let hi = ((c + 4.0).ceil().min((num_samples - 1) as f64)) as usize;
                for (i, s) in residual[lo..=hi].iter_mut().enumerate() {
                    *s += eval_glottal_pulse((lo + i) as f64, c);
                }
            }
            let audio = apply_two_formant_filter(&residual, sr);

            let mut f0_est = F0Estimator::new(sr).unwrap();
            let mut gci_det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for n in 0..num_samples {
                let _ = f0_est.push_low_pair(audio[n], residual[n]);
                let f0 = f0_est.latest();
                if let Some(m) = gci_det.push_residual(n as u64, residual[n], &f0) {
                    marks.push(m);
                }
            }

            let lock_t = sr * 0.08;
            let end_t = (num_samples as f64) - sr * 0.02;
            let expected_gcis: Vec<f64> = gcis
                .iter()
                .copied()
                .filter(|t| (lock_t..=end_t).contains(t))
                .collect();
            let detected_gcis: Vec<&GciMark> = marks
                .iter()
                .filter(|m| (lock_t..=end_t).contains(&m.time))
                .collect();

            assert_eq!(
                detected_gcis.len(),
                expected_gcis.len(),
                "vibrato should have no missed or doubled GCIs (detected={}, expected={})",
                detected_gcis.len(),
                expected_gcis.len()
            );

            let predicted_count = detected_gcis.iter().filter(|m| m.predicted).count();
            assert_eq!(
                predicted_count, 0,
                "vibrato steady marks should all be measured, got {predicted_count} predicted"
            );

            for (m, &gt) in detected_gcis.iter().zip(expected_gcis.iter()) {
                assert!(
                    (m.time - gt).abs() < 0.75,
                    "vibrato GCI error too large: detected={:.2}, expected={:.2}",
                    m.time,
                    gt
                );
            }
        }
    }

    #[test]
    fn gci_emission_latency_and_cold_start_bounds() {
        let sr = 24_000.0;
        let freqs = [70.0, 150.0, 400.0, 800.0];

        for &f0_true in &freqs {
            let period = sr / f0_true;
            let f0 = F0Estimate {
                period_low: period,
                f0_hz: f0_true,
                voicing_confidence: 0.95,
                period_rate: 0.0,
                voiced: true,
            };

            // Place the first pulse promptly near sample 45 so online cold-start acquisition
            // can lock well before waiting a full 1.05 * T0 cycle (especially at 70 Hz).
            let num_samples = (sr * 0.25) as usize;
            let mut gcis = Vec::new();
            let mut pos = 45.3_f64;
            while pos < (num_samples as f64) - 5.0 {
                gcis.push(pos);
                pos += period;
            }
            let mut residual = vec![0.0; num_samples];
            for &c in &gcis {
                let lo = ((c - 4.0).floor().max(0.0)) as usize;
                let hi = ((c + 4.0).ceil().min((num_samples - 1) as f64)) as usize;
                for (i, s) in residual[lo..=hi].iter_mut().enumerate() {
                    *s += eval_glottal_pulse((lo + i) as f64, c);
                }
            }

            let mut det = GciDetector::new(sr).unwrap();
            let max_tracked_budget = det.max_tracked_emission_delay_samples(period) as f64;
            let max_onset_budget = det.max_onset_emission_delay_samples(period) as f64;

            let mut emitted = Vec::new();
            for (n, &r) in residual.iter().enumerate() {
                if let Some(m) = det.push_residual(n as u64, r, &f0) {
                    emitted.push((n as f64, m));
                }
            }

            assert!(emitted.len() >= 8);
            let (first_emit_n, first_mark) = emitted[0];
            assert!(
                first_mark.segment_start,
                "cold-start onset mark must set segment_start=true"
            );
            let first_delay = first_emit_n - first_mark.time;
            let min_delay = det.lookahead_samples() as f64 - 0.5;
            assert!(
                (min_delay..=max_onset_budget).contains(&first_delay),
                "onset emission delay out of bounds at f0={f0_true}: {first_delay:.2}"
            );
            // At 70 Hz, online onset should acquire well below the full 15.7 ms (377 sample) stall.
            if f0_true <= 80.0 {
                assert!(
                    first_emit_n < 120.0,
                    "70 Hz cold start stalled too long: emitted at sample {first_emit_n}"
                );
            }

            // Tracked steady marks must finalize early (well below full 0.2 * T0 + lookahead),
            // clear segment_start, and always stay within max_tracked_emission_delay_samples.
            let early_cap =
                (GCI_EARLY_CONFIRM_MARGIN as f64) + (det.lookahead_samples() as f64) + 3.0;
            for &(emit_n, mark) in emitted.iter().skip(1) {
                assert!(!mark.segment_start);
                let delay = emit_n - mark.time;
                assert!(
                    (min_delay..=max_tracked_budget).contains(&delay),
                    "tracked emission delay out of budget at f0={f0_true}: delay={delay:.2}, budget={max_tracked_budget}"
                );
                assert!(
                    delay <= early_cap,
                    "steady clean peak at f0={f0_true} did not early-finalize: delay={delay:.2}"
                );
            }
        }

        // Retrospective onset path (smooth sinusoidal falsetto where full-cycle onset scan
        // is required): onset mark must be flagged with segment_start=true and remain strictly
        // within max_onset_emission_delay_samples, while subsequent tracked marks finalize early.
        {
            let period = sr / 150.0;
            let f0 = F0Estimate {
                period_low: period,
                f0_hz: 150.0,
                voicing_confidence: 0.95,
                period_rate: 0.0,
                voiced: true,
            };
            let mut det = GciDetector::new(sr).unwrap();
            let max_onset_budget = det.max_onset_emission_delay_samples(period) as f64;
            let max_tracked_budget = det.max_tracked_emission_delay_samples(period) as f64;
            let min_delay = det.lookahead_samples() as f64 - 0.5;
            let mut emitted = Vec::new();
            for n in 0..(sr * 0.15) as usize {
                let phase = 2.0 * PI * 150.0 * (n as f64) / sr;
                let r = 0.05 * phase.sin();
                if let Some(m) = det.push_residual(n as u64, r, &f0) {
                    emitted.push((n as f64, m));
                }
            }
            assert!(emitted.len() >= 10);
            let (onset_n, onset_mark) = emitted[0];
            assert!(onset_mark.segment_start);
            let onset_delay = onset_n - onset_mark.time;
            assert!(
                (min_delay..=max_onset_budget).contains(&onset_delay),
                "retrospective onset delay out of bounds: {onset_delay:.2} > {max_onset_budget}"
            );
            for &(emit_n, mark) in emitted.iter().skip(1) {
                assert!(!mark.segment_start);
                let delay = emit_n - mark.time;
                assert!((min_delay..=max_tracked_budget).contains(&delay));
            }
        }

        // Variable-F0 abrupt jump (70 Hz -> 1000 Hz at sample 94, then back to 70 Hz) and
        // contiguous skipped timestamps (dt = 2..=6): published emission delay bounds must hold
        // for EVERY emitted mark relative to the emission-time `f0.period_low`.
        {
            let f0_70 = F0Estimate {
                period_low: sr / 70.0,
                f0_hz: 70.0,
                voicing_confidence: 0.95,
                period_rate: 0.0,
                voiced: true,
            };
            let f0_1000 = F0Estimate {
                period_low: sr / 1_000.0,
                f0_hz: 1_000.0,
                voicing_confidence: 0.95,
                period_rate: 0.0,
                voiced: true,
            };

            let mut det = GciDetector::new(sr).unwrap();
            let mut total_marks = 0usize;
            for t in 0..800u64 {
                let f0 = if (94..400).contains(&t) {
                    &f0_1000
                } else {
                    &f0_70
                };
                let p_init = t == 40;
                let p_fast = (94..400).contains(&t) && (t - 94) % 24 == 10;
                let p_slow = t >= 400 && (t - 400) % 343 == 40;
                let r = if p_init || p_fast || p_slow { 1.0 } else { 0.0 };
                if let Some(m) = det.push_residual(t, r, f0) {
                    total_marks += 1;
                    let delay = (t as f64) - m.time;
                    let budget = if m.segment_start {
                        det.max_onset_emission_delay_samples(f0.period_low) as f64
                    } else {
                        det.max_tracked_emission_delay_samples(f0.period_low) as f64
                    };
                    assert!(
                        delay <= budget,
                        "abrupt F0 jump violated delay bound at t={t}: delay={delay:.2} > budget={budget:.2} ({m:?})"
                    );
                }
            }
            assert!(
                total_marks >= 8,
                "expected clean reacquisition after abrupt F0 jumps, got {total_marks}"
            );

            // Contiguous small skips (dt up to GCI_MAX_CONTIGUOUS_GAP) must also preserve
            // the published tracked and onset delay bounds.
            let mut det_skip = GciDetector::new(sr).unwrap();
            let f0_150 = F0Estimate {
                period_low: 160.0,
                f0_hz: 150.0,
                voicing_confidence: 0.95,
                period_rate: 0.0,
                voiced: true,
            };
            let mut t = 0u64;
            let mut skip_marks = 0usize;
            while t < 2_000 {
                let r = if t % 160 == 40 { 1.0 } else { 0.0 };
                if let Some(m) = det_skip.push_residual(t, r, &f0_150) {
                    skip_marks += 1;
                    let delay = (t as f64) - m.time;
                    let budget = if m.segment_start {
                        det_skip.max_onset_emission_delay_samples(f0_150.period_low) as f64
                    } else {
                        det_skip.max_tracked_emission_delay_samples(f0_150.period_low) as f64
                    };
                    assert!(
                        delay <= budget,
                        "skipped-timestamp delay violated bound at t={t}: delay={delay:.2} > budget={budget:.2}"
                    );
                }
                let step = if t == 220 {
                    5
                } else if t == 540 {
                    6
                } else {
                    1
                };
                t += step;
            }
            assert!(skip_marks >= 6);
        }
    }

    #[test]
    fn gci_ineligible_peak_does_not_suppress_valid_runner_up() {
        // Exact review regression: 24 kHz, fixed 150 Hz F0 (T0 = 160),
        // impulses +1 at 40 and 200, weak +0.17 at 360, bipolar -0.5 at 390, +0.5 at 391.
        // The weak ineligible peak at 360 must NOT suppress the eligible peak at ~391.17.
        let sr = 24_000.0;
        let f0 = F0Estimate {
            period_low: 160.0,
            f0_hz: 150.0,
            voicing_confidence: 0.95,
            period_rate: 0.0,
            voiced: true,
        };
        let mut residual = vec![0.0_f64; 420];
        residual[40] = 1.0;
        residual[200] = 1.0;
        residual[360] = 0.17;
        residual[390] = -0.5;
        residual[391] = 0.5;

        let mut det = GciDetector::new(sr).unwrap();
        let mut marks = Vec::new();
        for (n, &r) in residual.iter().enumerate() {
            if let Some(m) = det.push_residual(n as u64, r, &f0) {
                marks.push(m);
            }
        }

        assert_eq!(marks.len(), 3, "expected 3 marks, got {marks:?}");
        assert!((marks[0].time - 40.0).abs() < 1e-6 && !marks[0].predicted);
        assert!((marks[1].time - 200.0).abs() < 1e-6 && !marks[1].predicted);
        assert!(
            !marks[2].predicted,
            "third mark must be measured runner-up, not predicted fallback at 360: {:?}",
            marks[2]
        );
        assert!(
            (marks[2].time - (391.0 + 1.0 / 6.0)).abs() < 0.05,
            "expected third GCI near 391.17, got {:.4}",
            marks[2].time
        );
    }

    #[test]
    fn gci_noise_rejection_falsetto_and_breathy_recovery() {
        let sr = 24_000.0;
        let f0_150 = F0Estimate {
            period_low: 160.0,
            f0_hz: 150.0,
            voicing_confidence: 0.95,
            period_rate: 0.0,
            voiced: true,
        };

        // 1) Stationary weak white noise (±0.0001) with voiced F0 (150 Hz and 400 Hz) must NOT
        // emit false measured GCIs.
        let noise_cases = [
            (150.0_f64, 0x1234_5678_9ABC_DEF0_u64),
            (400.0, 0xFEED_FACE_1234),
        ];
        for &(hz, seed) in &noise_cases {
            let f0_noise = F0Estimate {
                period_low: sr / hz,
                f0_hz: hz,
                voicing_confidence: 0.95,
                period_rate: 0.0,
                voiced: true,
            };
            let mut det = GciDetector::new(sr).unwrap();
            let mut rng = XorShift64::new(seed);
            let mut measured_count = 0usize;
            for n in 0..7_200u64 {
                let noise = 0.0001 * rng.next_f64();
                if let Some(m) = det.push_residual(n, noise, &f0_noise) {
                    if !m.predicted {
                        measured_count += 1;
                    }
                }
            }
            assert_eq!(
                measured_count, 0,
                "stationary weak white noise at {hz} Hz must not produce measured GCIs (got {measured_count})"
            );
        }

        // 2) Smooth falsetto-like sinusoidal voiced residuals (both pure sine and 2-harmonic)
        // must acquire and track measured GCIs reliably.
        for pure_sine in [false, true] {
            let mut det = GciDetector::new(sr).unwrap();
            let num_samples = (sr * 0.25) as usize;
            let mut marks = Vec::new();
            for n in 0..num_samples {
                let phase = 2.0 * PI * 150.0 * (n as f64) / sr;
                let r = if pure_sine {
                    0.05 * phase.sin()
                } else {
                    0.05 * phase.sin() + 0.015 * (2.0 * phase).sin()
                };
                if let Some(m) = det.push_residual(n as u64, r, &f0_150) {
                    marks.push(m);
                }
            }
            let measured = marks.iter().filter(|m| !m.predicted).count();
            assert!(
                measured >= 20,
                "falsetto-like smooth periodic residual (pure_sine={pure_sine}) should track measured GCIs, got {measured}"
            );
        }

        // 3) Vocal-fry / attenuated-pulse recovery: weak sharp pulses (~25% peak) remain tracked,
        // while a stationary noise dropout triggers bounded predicted fallback and clean re-lock.
        {
            let num_samples = (sr * 0.35) as usize;
            let (mut residual, _) = synth_pulse_train(sr, 150.0, num_samples);
            let mut rng = XorShift64::new(99);

            // Attenuate pulses in [0.08s..0.14s] to 25% amplitude (fry-like weak pulses).
            let weak_start = (sr * 0.08) as usize;
            let weak_end = (sr * 0.14) as usize;
            for r in &mut residual[weak_start..weak_end] {
                *r *= 0.25;
            }
            // Replace [0.16s..0.18s] (~3 cycles) with stationary noise dropout.
            let drop_start = (sr * 0.16) as usize;
            let drop_end = (sr * 0.18) as usize;
            for r in &mut residual[drop_start..drop_end] {
                *r = 0.01 * rng.next_f64();
            }

            let mut det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for (n, &r) in residual.iter().enumerate() {
                if let Some(m) = det.push_residual(n as u64, r, &f0_150) {
                    marks.push(m);
                }
            }

            let weak_measured = marks
                .iter()
                .filter(|m| (weak_start as f64..=weak_end as f64).contains(&m.time) && !m.predicted)
                .count();
            assert!(
                weak_measured >= 5,
                "weak sharp pulses should remain tracked, got {weak_measured}"
            );

            let drop_predicted = marks
                .iter()
                .filter(|m| (drop_start as f64..=drop_end as f64).contains(&m.time) && m.predicted)
                .count();
            assert!(
                drop_predicted >= 1,
                "noise dropout should trigger predicted fallback"
            );

            let post_recovery = marks
                .iter()
                .filter(|m| m.time > (drop_end as f64) + 200.0 && !m.predicted)
                .count();
            assert!(
                post_recovery >= 15,
                "expected clean recovery after noise dropout, got {post_recovery}"
            );
        }
    }

    #[test]
    fn gci_timestamps_edge_cases_gaps_and_zero_origin() {
        let sr = 24_000.0;
        let f0 = F0Estimate {
            period_low: 160.0,
            f0_hz: 150.0,
            voicing_confidence: 0.95,
            period_rate: 0.0,
            voiced: true,
        };

        // 1) Zero-origin impulse at sample 0 must be detected cleanly at time == 0.0.
        {
            let mut det = GciDetector::new(sr).unwrap();
            let mut residual = vec![0.0_f64; 400];
            residual[0] = 1.0;
            residual[160] = 1.0;
            residual[320] = 1.0;
            let mut marks = Vec::new();
            for (n, &r) in residual.iter().enumerate() {
                if let Some(m) = det.push_residual(n as u64, r, &f0) {
                    marks.push(m);
                }
            }
            assert!(marks.len() >= 2, "expected marks including sample 0");
            assert!(
                marks[0].time.abs() < 1e-6,
                "expected first GCI at sample 0.0, got {}",
                marks[0].time
            );
            assert!(
                (marks[1].time - 160.0).abs() < 1e-6,
                "expected second GCI at sample 160.0, got {}",
                marks[1].time
            );
        }

        // 2) Forward timestamp gap (239 -> 1000) must reset/reacquire cleanly without emitting
        // stale historical predicted marks (360, 520, 680, 840).
        {
            let mut det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for t in 0..=239u64 {
                let r = if t == 40 || t == 200 { 1.0 } else { 0.0 };
                if let Some(m) = det.push_residual(t, r, &f0) {
                    marks.push(m);
                }
            }
            assert_eq!(marks.len(), 2);

            let mut post_gap_marks = Vec::new();
            for t in 1_000..=1_420u64 {
                let r = if t == 1_040 || t == 1_200 || t == 1_360 {
                    1.0
                } else {
                    0.0
                };
                if let Some(m) = det.push_residual(t, r, &f0) {
                    post_gap_marks.push(m);
                }
            }

            assert!(
                post_gap_marks.len() >= 2,
                "expected clean reacquisition after gap, got {post_gap_marks:?}"
            );
            for m in &post_gap_marks {
                assert!(
                    m.time >= 1_000.0,
                    "stale historical mark emitted after forward gap: {m:?}"
                );
                assert!(!m.predicted, "reacquired marks should be measured: {m:?}");
            }
        }

        // 3) Duplicate, decreasing, and extreme u64::MAX-20 timestamps must not panic or
        // corrupt tracking state.
        {
            let mut det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for t in 0..=420u64 {
                let r = if t == 40 || t == 200 || t == 360 {
                    1.0
                } else {
                    0.0
                };
                if let Some(m) = det.push_residual(t, r, &f0) {
                    marks.push(m);
                }
                if t == 100 {
                    // Duplicate, decreasing, and out-of-range calls must all return None.
                    assert!(det.push_residual(100, 10.0, &f0).is_none());
                    assert!(det.push_residual(50, 10.0, &f0).is_none());
                    assert!(det.push_residual(MAX_GCI_TIMESTAMP + 1, 1.0, &f0).is_none());
                    assert!(det.push_residual(1_000_000_000_000, 1.0, &f0).is_none());
                    assert!(det.push_residual(u64::MAX - 20, 1.0, &f0).is_none());
                    assert!(det.push_residual(u64::MAX, 1.0, &f0).is_none());
                }
            }
            assert_eq!(marks.len(), 3);
            assert!((marks[2].time - 360.0).abs() < 1e-6);
        }

        // 4) Non-integer sub-sample GCI marks near `MAX_GCI_TIMESTAMP` match an origin-0
        // baseline run to `< 1e-5` samples (f64 ULP < 1e-6 at 2^32) and reset cleanly.
        {
            let origin: u64 = MAX_GCI_TIMESTAMP - 600;
            let run_at_origin = |base: u64| -> Vec<GciMark> {
                let mut det = GciDetector::new(sr).unwrap();
                let mut marks = Vec::new();
                for offset in 0..=600u64 {
                    let t = base + offset;
                    let r = eval_glottal_pulse(offset as f64, 50.25)
                        + eval_glottal_pulse(offset as f64, 210.25)
                        + eval_glottal_pulse(offset as f64, 370.25)
                        + eval_glottal_pulse(offset as f64, 530.25);
                    if let Some(m) = det.push_residual(t, r, &f0) {
                        marks.push(m);
                    }
                }
                marks
            };

            let marks_zero = run_at_origin(0);
            let marks_high = run_at_origin(origin);
            assert_eq!(marks_high.len(), marks_zero.len());
            assert!(marks_high.len() >= 3);
            for (mz, mh) in marks_zero.iter().zip(marks_high.iter()) {
                let rel_high = mh.time - (origin as f64);
                assert!(
                    (rel_high - mz.time).abs() < 1e-5,
                    "sub-sample precision drifted near MAX_GCI_TIMESTAMP: rel={rel_high:.8} vs zero={:.8}",
                    mz.time
                );
            }
            assert!(
                (marks_high[1].time - marks_high[1].time.round()).abs() > 0.1,
                "sub-sample fractional part lost near MAX_GCI_TIMESTAMP: {}",
                marks_high[1].time
            );

            let mut det = GciDetector::new(sr).unwrap();
            let _ = det.push_residual(origin, 1.0, &f0);
            det.reset();
            assert!(det.push_residual(0, 1.0, &f0).is_none());
        }
    }

    #[test]
    fn gci_period_prev_contract_across_unvoiced_gap() {
        let sr = 24_000.0;
        let f0_seg1 = F0Estimate {
            period_low: 160.0,
            f0_hz: 150.0,
            voicing_confidence: 0.95,
            period_rate: 0.0,
            voiced: true,
        };
        let f0_unvoiced = F0Estimate::default();
        let f0_seg2 = F0Estimate {
            period_low: 120.0,
            f0_hz: 200.0,
            voicing_confidence: 0.95,
            period_rate: 0.0,
            voiced: true,
        };

        let mut det = GciDetector::new(sr).unwrap();
        let mut seg1_marks = Vec::new();
        let mut seg2_marks = Vec::new();

        // Segment 1: 150 Hz (T0 = 160) on [0..1000).
        for t in 0..1_000u64 {
            let r = if t % 160 == 40 { 1.0 } else { 0.0 };
            if let Some(m) = det.push_residual(t, r, &f0_seg1) {
                seg1_marks.push(m);
            }
        }
        // Unvoiced silence pause on [1000..3000).
        for t in 1_000..3_000u64 {
            assert!(det.push_residual(t, 0.0, &f0_unvoiced).is_none());
        }
        // Segment 2: 200 Hz (T0 = 120) on [3000..4000).
        for t in 3_000..4_000u64 {
            let r = if (t - 3_000) % 120 == 40 { 1.0 } else { 0.0 };
            if let Some(m) = det.push_residual(t, r, &f0_seg2) {
                seg2_marks.push(m);
            }
        }

        assert!(seg1_marks.len() >= 4);
        assert!(seg2_marks.len() >= 5);
        assert!(seg1_marks[0].segment_start);
        assert!(seg1_marks.iter().skip(1).all(|m| !m.segment_start));

        let last_seg1 = seg1_marks.last().unwrap();
        let first_seg2 = &seg2_marks[0];
        assert!(first_seg2.time > last_seg1.time);
        assert!(
            first_seg2.segment_start,
            "reseeded onset mark after unvoiced gap must set segment_start=true"
        );
        // On segment reseed after an unvoiced pause, `period_prev` equals the new segment's
        // single-cycle `T0` (120.0), NOT the 2000+ sample gap across the pause.
        assert!(
            (first_seg2.period_prev - 120.0).abs() < 1e-9,
            "reseeded onset mark should set period_prev to segment T0 (120.0), got {}",
            first_seg2.period_prev
        );
        // Within the continuous voiced segment, `segment_start` is false and `period_prev`
        // equals exact `time - prev_time`.
        for w in seg2_marks.windows(2) {
            assert!(!w[1].segment_start);
            let dt = w[1].time - w[0].time;
            assert!(
                (w[1].period_prev - dt).abs() < 1e-9,
                "continuous segment period_prev mismatch: {} vs dt={}",
                w[1].period_prev,
                dt
            );
        }
    }

    #[test]
    fn unvoiced_silence_noise_and_breathy_fallback() {
        let sr = 24_000.0;

        // 1) Pure silence -> voiced == false, voicing_confidence == 0.0.
        {
            let mut est = F0Estimator::new(sr).unwrap();
            let mut det = GciDetector::new(sr).unwrap();
            for n in 0..4800 {
                if let Some(f0) = est.push_low_pair(0.0, 0.0) {
                    assert!(!f0.voiced);
                    assert_eq!(f0.voicing_confidence, 0.0);
                }
                assert!(det.push_residual(n as u64, 0.0, &est.latest()).is_none());
            }
        }

        // 2) Pure DC offset -> treated as silence (not periodic!).
        {
            let mut est = F0Estimator::new(sr).unwrap();
            for _ in 0..4800 {
                if let Some(f0) = est.push_low_pair(0.75, -0.5) {
                    assert!(!f0.voiced, "DC offset must not be detected as voiced");
                    assert_eq!(f0.voicing_confidence, 0.0);
                }
            }
        }

        // 3) White noise -> voiced == false and low voicing_confidence.
        {
            let mut est = F0Estimator::new(sr).unwrap();
            let mut rng = XorShift64::new(0xDEAD_BEEF_CAFE_BABE);
            for _ in 0..9600 {
                let a = 0.25 * rng.next_f64();
                let r = 0.25 * rng.next_f64();
                if let Some(f0) = est.push_low_pair(a, r) {
                    assert!(
                        !f0.voiced,
                        "white noise should not be voiced (conf={})",
                        f0.voicing_confidence
                    );
                    assert!(
                        f0.voicing_confidence < 0.35,
                        "white noise voicing_confidence too high: {}",
                        f0.voicing_confidence
                    );
                }
            }
        }

        // 4) Briefly attenuated / breathy cycles -> predicted fallback with decaying confidence,
        // then clean re-lock without NaN or panic.
        {
            let f0_true = 160.0;
            let num_samples = (sr * 0.30) as usize;
            let (mut residual, _) = synth_pulse_train(sr, f0_true, num_samples);
            let audio = apply_two_formant_filter(&residual, sr);
            let mut rng = XorShift64::new(42);

            let drop_start = (sr * 0.14) as usize;
            let drop_end = (sr * 0.155) as usize;
            for r in &mut residual[drop_start..drop_end] {
                *r = *r * 0.03 + 0.01 * rng.next_f64();
            }

            let mut f0_est = F0Estimator::new(sr).unwrap();
            let mut gci_det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for n in 0..num_samples {
                let _ = f0_est.push_low_pair(audio[n], residual[n]);
                let f0 = f0_est.latest();
                if let Some(m) = gci_det.push_residual(n as u64, residual[n], &f0) {
                    assert!(m.time.is_finite());
                    assert!(m.period_prev.is_finite());
                    assert!(m.period_next_pred.is_finite());
                    assert!(m.confidence.is_finite() && (0.0..=1.0).contains(&m.confidence));
                    marks.push(m);
                }
            }

            let predicted_marks: Vec<&GciMark> = marks.iter().filter(|m| m.predicted).collect();
            assert!(
                !predicted_marks.is_empty(),
                "expected at least one predicted fallback mark during attenuated cycles"
            );

            let post_drop_detected = marks
                .iter()
                .filter(|m| m.time > (drop_end as f64) + 200.0 && !m.predicted)
                .count();
            assert!(
                post_drop_detected >= 5,
                "expected clean recovery after breathy dropout, got {post_drop_detected}"
            );

            f0_est.reset();
            gci_det.reset();
            assert!(!f0_est.latest().voiced);
            assert_eq!(f0_est.latest().voicing_confidence, 0.0);
        }
    }

    #[test]
    fn gci_double_detection_guard_and_bounded_fallback() {
        let sr = 24_000.0;
        let f0_true = 150.0;
        let period = sr / f0_true;
        let f0 = F0Estimate {
            period_low: period,
            f0_hz: f0_true,
            voicing_confidence: 0.95,
            period_rate: 0.0,
            voiced: true,
        };

        // 1) Double-spike residual (secondary artifact at +0.35 * T0 after each GCI) must never
        // emit two marks closer than 0.55 * T0.
        {
            let num_samples = (sr * 0.20) as usize;
            let (mut residual, gcis) = synth_pulse_train(sr, f0_true, num_samples);
            for &c in &gcis {
                let artifact = c + 0.35 * period;
                if artifact < (num_samples - 5) as f64 {
                    let lo = ((artifact - 4.0).floor().max(0.0)) as usize;
                    let hi = ((artifact + 4.0).ceil().min((num_samples - 1) as f64)) as usize;
                    for (i, s) in residual[lo..=hi].iter_mut().enumerate() {
                        *s += 0.85 * eval_glottal_pulse((lo + i) as f64, artifact);
                    }
                }
            }

            let mut det = GciDetector::new(sr).unwrap();
            let mut marks = Vec::new();
            for (n, &r) in residual.iter().enumerate() {
                if let Some(m) = det.push_residual(n as u64, r, &f0) {
                    marks.push(m);
                }
            }
            assert!(marks.len() > 15);
            for w in marks.windows(2) {
                assert!(
                    w[1].time - w[0].time >= 0.55 * period - 1e-9,
                    "double detection guard violated: dt={} < {}",
                    w[1].time - w[0].time,
                    0.55 * period
                );
            }
        }

        // 2) Prolonged residual dropout while F0 remains voiced must cap consecutive predicted
        // fallback marks at MAX_CONSECUTIVE_PREDICTED with monotonically decaying confidence.
        {
            let num_samples = (sr * 0.25) as usize;
            let (mut residual, _) = synth_pulse_train(sr, f0_true, num_samples);
            let cut = (sr * 0.08) as usize;
            for r in &mut residual[cut..] {
                *r = 0.0;
            }

            let mut det = GciDetector::new(sr).unwrap();
            let mut predicted_marks = Vec::new();
            for (n, &r) in residual.iter().enumerate() {
                if let Some(m) = det.push_residual(n as u64, r, &f0) {
                    if m.predicted {
                        predicted_marks.push(m);
                    }
                }
            }

            assert_eq!(
                predicted_marks.len(),
                MAX_CONSECUTIVE_PREDICTED,
                "expected exactly {MAX_CONSECUTIVE_PREDICTED} bounded predicted fallback marks"
            );
            for w in predicted_marks.windows(2) {
                assert!(
                    w[1].confidence < w[0].confidence,
                    "fallback confidence must decay: {} -> {}",
                    w[0].confidence,
                    w[1].confidence
                );
            }
        }
    }
}
