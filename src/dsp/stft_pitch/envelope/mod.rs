//! Full-grid True Envelope and correction shared by both synthesis paths.

use crate::dsp::{complex::Complex, fft::Fft};

use super::api::{BINS, K, SAMPLE_RATE};

const BIN_HZ: f64 = SAMPLE_RATE as f64 / K as f64;
const VOICE_END: usize = (8000.0 / BIN_HZ) as usize;
const DB: f64 = 20.0 / std::f64::consts::LN_10;
const FLOOR: f64 = 1e-15;
const MIN_CONFIDENCE: f64 = 0.5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    Converged,
    Stalled,
    MaxIterations,
    InsufficientData,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Estimate {
    pub(crate) stop: Stop,
    pub(crate) iterations: usize,
    pub(crate) residual_db: Option<f64>,
    pub(crate) update_db: Option<f64>,
    pub(crate) constraints: usize,
    pub(crate) coverage: f64,
    pub(crate) lifter: Option<usize>,
}

#[derive(Clone, Copy)]
pub(crate) enum IterationLimit {
    Eight = 8,
    Sixteen = 16,
    ThirtyTwo = 32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Transition {
    Steady,
    VowelChange,
    Transient,
}

pub(crate) enum Constraints<'a> {
    Harmonics {
        /// Tracked peak and main-lobe confidence per bin. Zero means untracked.
        confidence: &'a [f64; BINS],
        /// Local noise in the same amplitude units as the spectrum.
        noise_floor: &'a [f64; BINS],
    },
    /// Classical estimator for comparison. Residual uses its full constraint set.
    AllBins,
}

pub(crate) struct Observation<'a> {
    /// One-sided linear amplitudes, with a consistent window and endpoint convention.
    pub(crate) amplitude: &'a [f64; BINS],
    pub(crate) constraints: Constraints<'a>,
    pub(crate) f0_hz: Option<f64>,
    pub(crate) voiced_confidence: f64,
    /// Classified by the caller using short-window and periodicity observations.
    pub(crate) transition: Transition,
}

pub(crate) struct Envelope {
    fft: Fft,
    work: Box<[Complex; K]>,
    observed: Box<[f64; BINS]>,
    curve: Box<[f64; BINS]>,
    confidence: Box<[f64; BINS]>,
    active: Box<[bool; BINS]>,
    log_envelope: Box<[f64; BINS]>,
    env_confidence: Box<[f64; BINS]>,
    log_floor: f64,
    missed: u8,
    limit: IterationLimit,
}

impl Envelope {
    pub(crate) fn new(limit: IterationLimit) -> Self {
        Self {
            fft: Fft::new(K),
            work: Box::new([Complex::default(); K]),
            observed: Box::new([0.0; BINS]),
            curve: Box::new([0.0; BINS]),
            confidence: Box::new([0.0; BINS]),
            active: Box::new([false; BINS]),
            log_envelope: Box::new([0.0; BINS]),
            env_confidence: Box::new([0.0; BINS]),
            log_floor: FLOOR.ln(),
            missed: 3,
            limit,
        }
    }

    pub(crate) fn update(&mut self, input: Observation<'_>) -> Estimate {
        let lifter = input
            .f0_hz
            .filter(|f0| f0.is_finite() && *f0 > 0.0)
            .map(|f0| (0.3 * SAMPLE_RATE as f64 / f0).round().clamp(16.0, 240.0) as usize);
        let mut result = Estimate {
            stop: Stop::InsufficientData,
            iterations: 0,
            residual_db: None,
            update_db: None,
            constraints: 0,
            coverage: 0.0,
            lifter,
        };
        if let (Some(order), Some(f0)) = (lifter, input.f0_hz) {
            if input.transition != Transition::Transient
                && (MIN_CONFIDENCE..=1.0).contains(&input.voiced_confidence)
            {
                if let Some(peak) = self.seed(&input, f0, &mut result) {
                    self.solve(order, &mut result);
                    let residual_weight = 0.5 / result.residual_db.unwrap().max(0.5);
                    let blend = if self.missed != 0 || input.transition == Transition::VowelChange {
                        1.0
                    } else {
                        0.25
                    };
                    let floor = (peak * 1e-4).max(FLOOR).ln();
                    self.log_floor = (1.0 - blend) * self.log_floor + blend * floor;
                    for k in 0..BINS {
                        self.log_envelope[k] =
                            (1.0 - blend) * self.log_envelope[k] + blend * self.curve[k];
                        self.env_confidence[k] =
                            self.confidence[k] * residual_weight * input.voiced_confidence;
                    }
                    self.missed = 0;
                    return result;
                }
            }
        }

        // Release a steady correction over three hops (8 ms). A transient or
        // vowel boundary may not reuse the earlier vowel's envelope.
        self.missed = self.missed.saturating_add(1).min(3);
        let release = match (input.transition, self.missed) {
            (Transition::Steady, 1) => 2.0 / 3.0,
            (Transition::Steady, 2) => 0.5,
            _ => 0.0,
        };
        for value in self.env_confidence.iter_mut() {
            *value *= release;
        }
        result
    }

    fn seed(&mut self, input: &Observation<'_>, f0: f64, result: &mut Estimate) -> Option<f64> {
        self.active.fill(false);
        self.confidence.fill(0.0);
        let last = match input.constraints {
            Constraints::Harmonics { .. } => VOICE_END,
            Constraints::AllBins => BINS - 1,
        };
        let amplitudes = &input.amplitude[..=last];
        if amplitudes.iter().any(|a| !a.is_finite() || *a < 0.0) {
            return None;
        }
        // Untracked spikes must not set the -50 dB gate or log floor (§10.1).
        let peak = match input.constraints {
            Constraints::Harmonics { confidence, .. } => amplitudes
                .iter()
                .enumerate()
                .filter(|(k, _)| confidence[*k] >= MIN_CONFIDENCE)
                .map(|(_, &amplitude)| amplitude)
                .fold(0.0, f64::max),
            Constraints::AllBins => amplitudes.iter().copied().fold(0.0, f64::max),
        };
        if peak <= FLOOR {
            return None;
        }
        let mut previous: Option<usize> = None;
        let mut span = 0;
        let max_gap = 2.0 * f0 / BIN_HZ;
        let minimum_peak = peak * (-50.0 / DB).exp();
        let minimum_snr = (6.0 / DB).exp();
        for (k, &amplitude) in amplitudes.iter().enumerate() {
            let confidence = match input.constraints {
                Constraints::Harmonics {
                    confidence,
                    noise_floor,
                } => {
                    if !(MIN_CONFIDENCE..=1.0).contains(&confidence[k])
                        || !noise_floor[k].is_finite()
                        || noise_floor[k] < 0.0
                        || amplitude < minimum_peak
                        || amplitude < noise_floor[k].max(FLOOR) * minimum_snr
                    {
                        continue;
                    }
                    confidence[k]
                }
                Constraints::AllBins => 1.0,
            };
            self.active[k] = true;
            self.observed[k] = amplitude.max(FLOOR).ln();
            self.curve[k] = self.observed[k];
            self.confidence[k] = confidence;
            result.constraints += 1;
            if let Some(left) = previous {
                let gap = k - left;
                let neighbor_confidence = self.confidence[left].min(confidence);
                let covered = gap == 1 || gap as f64 <= max_gap;
                for i in left + 1..k {
                    let fraction = (i - left) as f64 / gap as f64;
                    self.curve[i] =
                        self.observed[left] + fraction * (self.observed[k] - self.observed[left]);
                    if covered {
                        self.confidence[i] = neighbor_confidence;
                    }
                }
                if covered {
                    span += gap;
                }
            } else {
                self.curve[..k].fill(self.observed[k]);
            }
            previous = Some(k);
        }
        result.coverage = span as f64 / last as f64;
        let end = previous?;
        self.curve[end + 1..].fill(self.observed[end]);
        (result.constraints >= 3 && span as f64 * BIN_HZ >= f0).then_some(peak)
    }

    fn solve(&mut self, order: usize, result: &mut Estimate) {
        for iteration in 0..=self.limit as usize {
            for k in 0..BINS {
                let value = if iteration != 0 && self.active[k] {
                    self.curve[k].max(self.observed[k])
                } else {
                    self.curve[k]
                };
                self.work[k] = Complex { re: value, im: 0.0 };
            }
            for k in BINS..K {
                self.work[k] = self.work[K - k];
            }
            self.fft.inverse(&mut self.work[..]);
            self.work[order + 1..K - order].fill(Complex::default());
            self.fft.forward(&mut self.work[..]);

            let mut residual: f64 = 0.0;
            let mut update: f64 = 0.0;
            for k in 0..BINS {
                let next = self.work[k].re;
                update = update.max((next - self.curve[k]).abs());
                self.curve[k] = next;
                if self.active[k] {
                    residual = residual.max(self.observed[k] - next);
                }
            }
            result.iterations = iteration;
            result.residual_db = Some(residual * DB);
            result.update_db = (iteration > 0).then_some(update * DB);
            if residual * DB <= 0.5 {
                result.stop = Stop::Converged;
                return;
            }
            if iteration > 0 && update * DB <= 0.1 {
                result.stop = Stop::Stalled;
                return;
            }
        }
        result.stop = Stop::MaxIterations;
    }

    pub(crate) fn env_confidence(&self, hz: f64) -> f64 {
        interpolate(&self.env_confidence, hz).unwrap_or(0.0)
    }

    /// Evaluate before accumulating the moved ROI. Positions are on the K grid.
    pub(crate) fn roi_gain(&self, output_bin: f64, delta_bins: f64, gamma: f64, beta: f64) -> f64 {
        self.harmonic_gain(
            (output_bin - delta_bins) * BIN_HZ,
            output_bin * BIN_HZ,
            gamma,
            beta,
        )
    }

    /// Evaluate once at the synthesis center using the total model frequencies.
    pub(crate) fn harmonic_gain(
        &self,
        source_hz: f64,
        output_hz: f64,
        gamma: f64,
        beta: f64,
    ) -> f64 {
        if gamma <= 0.0 || !gamma.is_finite() || !(0.0..=1.0).contains(&beta) || beta == 0.0 {
            return 1.0;
        }
        let target_hz = output_hz / gamma;
        if target_hz == source_hz {
            return 1.0;
        }
        let confidence = self
            .env_confidence(source_hz)
            .min(self.env_confidence(target_hz));
        if confidence == 0.0 {
            return 1.0;
        }
        let source = interpolate(&self.log_envelope, source_hz)
            .unwrap()
            .max(self.log_floor);
        let target = interpolate(&self.log_envelope, target_hz)
            .unwrap()
            .max(self.log_floor);
        (beta * confidence * (target - source))
            .clamp(-12.0 / DB, 12.0 / DB)
            .exp()
    }
}

fn interpolate(grid: &[f64; BINS], hz: f64) -> Option<f64> {
    if !(0.0..=SAMPLE_RATE as f64 / 2.0).contains(&hz) {
        return None;
    }
    let bin = hz / BIN_HZ;
    let left = bin as usize;
    let right = (left + 1).min(BINS - 1);
    Some(grid[left] + (bin - left as f64) * (grid[right] - grid[left]))
}

#[cfg(test)]
mod tests;
