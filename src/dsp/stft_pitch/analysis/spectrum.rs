use std::f64::consts::TAU;

use crate::dsp::{complex::Complex, fft::Fft};

use super::{wrap, FrameTime, BANDS, BAND_EDGES_HZ, BINS, H, K, RATE};

pub(super) const MAX_PEAKS: usize = 96;
pub(super) const BIN_HZ: f64 = RATE / K as f64;

#[derive(Clone, Copy, Debug)]
pub(crate) struct WindowTiming {
    pub(crate) start: i64,
    pub(crate) end: i64,
    pub(crate) amplitude_centroid: f64,
    pub(crate) energy_centroid: f64,
}

impl WindowTiming {
    pub(super) fn new(time: FrameTime, len: usize, amplitude: f64, energy: f64) -> Self {
        Self {
            start: time.end - len as i64,
            end: time.end,
            amplitude_centroid: amplitude,
            energy_centroid: energy,
        }
    }

    pub(super) fn symmetric(time: FrameTime, len: usize) -> Self {
        let center = (len - 1) as f64 * 0.5;
        Self::new(time, len, center, center)
    }

    pub(crate) fn amplitude_time(self) -> f64 {
        self.start as f64 + self.amplitude_centroid
    }

    pub(crate) fn energy_time(self) -> f64 {
        self.start as f64 + self.energy_centroid
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Peak {
    pub(crate) source_bin: f64,
    pub(crate) spectral_hz: f64,
    pub(crate) spectral_sample: f64,
    /// Same-bin phase advance, timestamped at the midpoint of the two analysis centroids.
    pub(crate) instantaneous_hz: Option<f64>,
    pub(crate) instantaneous_sample: f64,
    pub(crate) amplitude: f64,
    /// Phase at the common FFT origin, in radians (cosine convention).
    pub(crate) phase: f64,
    pub(crate) phase_sample: i64,
    pub(crate) confidence: f64,
}

pub(super) struct Spectrum {
    pub(super) bins: Vec<Complex>,
    previous: Vec<Complex>,
    magnitude: Vec<f64>,
    power: Vec<f64>,
    pub(super) peaks: Vec<Peak>,
    candidates: Vec<(usize, f64)>,
    energy_scale: f64,
}

impl Spectrum {
    pub(super) fn new() -> Self {
        Self {
            bins: vec![Complex::default(); K],
            previous: vec![Complex::default(); K],
            magnitude: vec![0.0; BINS],
            power: vec![0.0; BINS],
            peaks: Vec::with_capacity(MAX_PEAKS),
            candidates: Vec::with_capacity(BINS),
            energy_scale: 0.0,
        }
    }

    pub(super) fn analyze(
        &mut self,
        fft: &Fft,
        samples: &[f64],
        window: &[f64],
        timing: WindowTiming,
        adjacent: bool,
        detect_peaks: bool,
    ) {
        let origin = FrameTime { end: timing.end }.origin();
        let offset = timing.start - origin;
        std::mem::swap(&mut self.bins, &mut self.previous);
        self.bins.fill(Complex::default());
        for (i, (&sample, &weight)) in samples.iter().zip(window).enumerate() {
            self.bins[(i as i64 + offset).rem_euclid(K as i64) as usize].re = sample * weight;
        }
        fft.forward(&mut self.bins);
        self.energy_scale = 1.0 / (K as f64 * window.iter().map(|w| w * w).sum::<f64>());
        self.peaks.clear();
        if !detect_peaks {
            return;
        }

        Complex::magnitudes(&self.bins[..BINS], &mut self.magnitude);
        let maximum = self.magnitude[1..].iter().copied().fold(0.0, f64::max);
        let minimum = (maximum * 0.001).max(1e-10);
        self.candidates.clear();
        for (i, triple) in self.magnitude.windows(3).enumerate() {
            if triple[1] >= minimum && triple[1] > triple[0] && triple[1] > triple[2] {
                self.candidates.push((i + 1, triple[1]));
            }
        }
        if self.candidates.len() > MAX_PEAKS {
            self.candidates
                .select_nth_unstable_by(MAX_PEAKS, |a, b| b.1.total_cmp(&a.1));
            self.candidates.truncate(MAX_PEAKS);
            self.candidates.sort_unstable_by_key(|p| p.0);
        }

        let gain: f64 = window.iter().sum();
        for &(k, magnitude) in &self.candidates {
            let [left, center, right] =
                [k - 1, k, k + 1].map(|i| self.magnitude[i].max(1e-30).ln());
            let curvature = left + right - 2.0 * center;
            let fraction = 0.5 * (left - right) / curvature;
            let fraction = if curvature < 0.0 && fraction.is_finite() {
                fraction.clamp(-0.5, 0.5)
            } else {
                0.0
            };
            let source_bin = k as f64 + fraction;
            let spectral_hz = source_bin * BIN_HZ;
            let (amplitude, phase) = sinusoid(samples, window, gain, timing, spectral_hz);

            // Use the deepest valley within one main-lobe width so a close
            // low-F0 neighbor cannot stand in for the floor.
            let wing = 2 * K / samples.len();
            let valley = |side: &[f64]| side.iter().copied().fold(f64::INFINITY, f64::min);
            let left = k.saturating_sub(wing).max(1);
            let floor = valley(&self.magnitude[left..k])
                .min(valley(&self.magnitude[k + 1..=(k + wing).min(BINS - 1)]));
            let mut confidence = (1.0 - floor / magnitude).clamp(0.0, 1.0);
            let previous = self.previous[k];
            let current = self.bins[k];
            let expected = TAU * k as f64 * H as f64 / K as f64;
            let advance =
                wrap(current.im.atan2(current.re) - previous.im.atan2(previous.re) - expected);
            let hz = k as f64 * BIN_HZ + advance * RATE / (TAU * H as f64);
            let mismatch = (hz - spectral_hz).abs();
            let has_phase_history = adjacent && previous.re.hypot(previous.im) > magnitude * 0.15;
            if has_phase_history {
                confidence *= 0.45 + 0.55 * (1.0 - mismatch / (4.0 * BIN_HZ)).clamp(0.0, 1.0);
            }
            self.peaks.push(Peak {
                source_bin,
                spectral_hz,
                spectral_sample: timing.amplitude_time(),
                instantaneous_hz: (has_phase_history && mismatch < 3.0 * BIN_HZ && hz > 0.0)
                    .then_some(hz),
                instantaneous_sample: timing.amplitude_time() - H as f64 * 0.5,
                amplitude,
                phase,
                phase_sample: origin,
                confidence,
            });
        }
    }

    pub(super) fn bands(&mut self, adjacent: bool) -> ([f64; BANDS], [f64; BANDS]) {
        let mut energy = [0.0; BANDS];
        let mut previous_energy = [0.0; BANDS];
        let mut increased = [0.0; BANDS];
        let mut band = 0;
        for (k, (&bin, previous)) in self.bins[..BINS].iter().zip(&mut self.power).enumerate() {
            if band + 1 < BANDS && k as f64 * BIN_HZ >= BAND_EDGES_HZ[band + 1] {
                band += 1;
            }
            let multiplicity = if k == 0 || k == BINS - 1 { 1.0 } else { 2.0 };
            let power = multiplicity * self.energy_scale * (bin.re * bin.re + bin.im * bin.im);
            energy[band] += power;
            previous_energy[band] += *previous;
            increased[band] += (power.sqrt() - previous.sqrt()).max(0.0).powi(2);
            *previous = power;
        }
        let floor = 1e-12 + 0.001 * energy.iter().sum::<f64>();
        let flux = std::array::from_fn(|b| {
            if adjacent {
                increased[b] / (energy[b].max(previous_energy[b]) + floor)
            } else {
                0.0
            }
        });
        (energy, flux)
    }
}

/// Weighted continuous DTFT with a two-column real sinusoid fit to remove the negative-frequency image.
fn sinusoid(
    samples: &[f64],
    window: &[f64],
    gain: f64,
    timing: WindowTiming,
    hz: f64,
) -> (f64, f64) {
    let omega = TAU * hz / RATE;
    let first = timing.amplitude_centroid;
    let step = Complex::polar(1.0, omega);
    let mut oscillator = Complex::polar(1.0, -omega * first);
    let (mut yc, mut ys, mut cc, mut cs) = (0.0, 0.0, 0.0, 0.0);
    for (&sample, &weight) in samples.iter().zip(window) {
        let weighted_cos = weight * oscillator.re;
        let weighted_sin = weight * oscillator.im;
        yc += sample * weighted_cos;
        ys += sample * weighted_sin;
        cc += weighted_cos * oscillator.re;
        cs += weighted_cos * oscillator.im;
        oscillator = oscillator.mul(step);
    }
    let ss = gain - cc;
    let det = cc * ss - cs * cs;
    if det <= gain * gain * 1e-9 {
        return (0.0, 0.0);
    }
    let a = (ss * yc - cs * ys) / det;
    let b = (cc * ys - cs * yc) / det;
    let origin_offset = (FrameTime { end: timing.end }.origin() - timing.start) as f64;
    (
        a.hypot(b),
        wrap((-b).atan2(a) + omega * (origin_offset - first)),
    )
}
