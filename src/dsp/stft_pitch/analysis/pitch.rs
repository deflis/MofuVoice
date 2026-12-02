use crate::dsp::{complex::Complex, fft::Fft};

use super::{spectrum::BIN_HZ, Frame, Peak, K, N, RATE};

pub(super) const MIN_HZ: f64 = 50.0;
const MAX_HZ: f64 = 600.0;
const MIN_LAG: usize = (RATE / MAX_HZ) as usize;
const MAX_LAG: usize = (RATE / MIN_HZ) as usize;
const CANDIDATES: usize = 8;

#[derive(Clone, Copy, Debug)]
pub(crate) struct F0Candidate {
    pub(crate) hz: f64,
    /// Midpoint of the unwindowed correlation support, in absolute samples.
    pub(crate) sample: f64,
    pub(crate) confidence: f64,
    pub(crate) correlation: f64,
    pub(crate) harmonic_fit: f64,
    pub(crate) score: f64,
}

pub(super) struct Pitch {
    scratch: Vec<Complex>,
    energy: Vec<f64>,
    correlation: Vec<f64>,
    pub(super) candidates: Vec<F0Candidate>,
    previous: Option<f64>,
}

impl Pitch {
    pub(super) fn new() -> Self {
        Self {
            scratch: vec![Complex::default(); K],
            energy: vec![0.0; N + 1],
            correlation: vec![0.0; MAX_LAG + 2],
            candidates: Vec::with_capacity(MAX_LAG - MIN_LAG + 3),
            previous: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.previous = None;
    }

    pub(super) fn estimate(
        &mut self,
        fft: &Fft,
        frame: Frame<'_>,
        peaks: &[Peak],
    ) -> Option<F0Candidate> {
        self.candidates.clear();
        // Correlate only real input history. Requiring two periods prevents zero padding
        // from becoming pitch evidence during startup.
        let real = frame.time.end.clamp(0, N as i64) as usize;
        if real < 2 * MIN_LAG || peaks.is_empty() {
            self.reset();
            return None;
        }
        let samples = &frame.samples[N - real..];
        let mean = samples.iter().sum::<f64>() / real as f64;
        self.scratch.fill(Complex::default());
        for (i, (&sample, bin)) in samples.iter().zip(&mut self.scratch).enumerate() {
            bin.re = sample - mean;
            self.energy[i + 1] = self.energy[i] + bin.re * bin.re;
        }
        if self.energy[real] < real as f64 * 1e-12 {
            self.reset();
            return None;
        }
        fft.forward(&mut self.scratch);
        for bin in &mut self.scratch {
            *bin = Complex {
                re: bin.re * bin.re + bin.im * bin.im,
                im: 0.0,
            };
        }
        fft.inverse(&mut self.scratch);
        let last = MAX_LAG.min(real / 2);
        for lag in MIN_LAG - 1..=last + 1 {
            let left = self.energy[real - lag];
            let right = self.energy[real] - self.energy[lag];
            let total = left + right;
            self.correlation[lag] = if total > 0.0 {
                (2.0 * self.scratch[lag].re / total).clamp(-1.0, 1.0)
            } else {
                0.0
            };
        }
        let time = frame.time.end as f64 - (real + 1) as f64 * 0.5;
        let loudest = peaks
            .iter()
            .filter(|p| p.spectral_hz < 4000.0)
            .map(|p| p.amplitude)
            .fold(0.0, f64::max);
        if loudest > 0.0 {
            for lag in MIN_LAG..=last {
                let [left, center, right] = [
                    self.correlation[lag - 1],
                    self.correlation[lag],
                    self.correlation[lag + 1],
                ];
                // Include the two closed range boundaries, even when the fitted maximum lies just outside.
                if center < 0.50
                    || (lag > MIN_LAG && center < left)
                    || (lag < last && center <= right)
                {
                    continue;
                }
                let curvature = left + right - 2.0 * center;
                let fraction = if curvature < 0.0 {
                    (0.5 * (left - right) / curvature).clamp(-0.5, 0.5)
                } else {
                    0.0
                };
                let correlation = (center + 0.25 * (right - left) * fraction).min(1.0);
                let hz = (RATE / (lag as f64 + fraction)).clamp(RATE / last as f64, MAX_HZ);
                let harmonic_fit = harmonic_fit(peaks, hz, loudest);
                let continuity = self.previous.map_or(0.0, |previous| {
                    0.035 * (1.0 - (hz / previous).log2().abs() / 0.16).max(0.0)
                });
                let confidence = 0.62 * correlation + 0.38 * harmonic_fit;
                // Relative mismatch resolves near ties when a loud even harmonic obscures a weak
                // odd one. The residual floor limits sensitivity to interpolation and roundoff.
                let mismatch = (1.0 - correlation).max(0.0);
                let repeatability = 0.04 * (0.035 / (mismatch + 0.00005)).ln().max(0.0);
                let shorter_period = 0.025 * (lag as f64 / MIN_LAG as f64).log2();
                let score = confidence + repeatability + continuity - shorter_period;
                self.candidates.push(F0Candidate {
                    hz,
                    sample: time,
                    confidence,
                    correlation,
                    harmonic_fit,
                    score,
                });
            }
        }
        self.candidates
            .sort_unstable_by(|a, b| b.score.total_cmp(&a.score));
        self.candidates.truncate(CANDIDATES);
        let selected = self
            .candidates
            .first()
            .copied()
            .filter(|candidate| candidate.confidence >= 0.68);
        self.previous = selected.map(|candidate| candidate.hz);
        selected
    }
}

fn harmonic_fit(peaks: &[Peak], hz: f64, loudest: f64) -> f64 {
    let mut total = 0.0;
    let mut matched = 0.0;
    let tolerance = (0.14 * hz).clamp(BIN_HZ * 0.55, BIN_HZ * 1.5);
    for peak in peaks
        .iter()
        .filter(|p| p.spectral_hz < 4000.0 && p.amplitude >= 0.008 * loudest && p.confidence > 0.4)
    {
        let index = (peak.spectral_hz / hz).round().max(1.0);
        let error = (peak.spectral_hz - index * hz).abs();
        // Retain weak odd harmonics as evidence against an octave-up assignment.
        let weight = (peak.amplitude / loudest).sqrt() * peak.confidence / index.powf(0.35);
        matched += weight * (1.0 - (error / tolerance).powi(2)).max(0.0);
        total += weight;
    }
    if total > 0.0 {
        matched / total
    } else {
        0.0
    }
}
