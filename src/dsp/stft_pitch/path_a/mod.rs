//! Multi-ROI synthesis driven by known peak observations.
use std::{
    f64::consts::{PI, TAU},
    ops::Range,
};

use crate::dsp::complex::Complex;

use super::{
    api::{Frame, BINS, H, K},
    time::FFT_ORIGIN,
};
#[cfg(test)]
use super::api::{Render, Synthesis};

const NYQUIST: usize = BINS - 1;
const RADIUS: isize = 8;
const EDGE_TAPER: f64 = 8.0;

/// All frequencies and ROI widths are on the K-point bin grid. Input phase
/// is measured at the frame's FFT origin. Activity controls the partition
/// during birth/release and is independent of tracking confidence.
#[derive(Clone, Copy)]
pub(crate) struct Peak {
    pub(crate) id: u64,
    pub(crate) source_bin: f64,
    pub(crate) local_bin: f64,
    pub(crate) input_phase: f64,
    pub(crate) core_width: f64,
    pub(crate) outer_width: f64,
    pub(crate) activity: f64,
}

impl Peak {
    pub(super) fn support(self) -> Range<usize> {
        let first = (self.source_bin - self.outer_width).ceil().max(1.0) as usize;
        let last = (self.source_bin + self.outer_width)
            .floor()
            .min((NYQUIST - 1) as f64) as usize;
        first..last + 1
    }

    pub(super) fn weight(self, bin: usize) -> f64 {
        let distance = (bin as f64 - self.source_bin).abs();
        self.activity
            * raised_cosine((self.outer_width - distance) / (self.outer_width - self.core_width))
    }
}

struct Phase {
    id: u64,
    target_bin: f64,
    output_phase: f64,
    aligned: bool,
}

pub(crate) struct PathA {
    phases: Vec<Phase>,
    next_phases: Vec<Phase>,
    input: Box<[Complex; BINS]>,
    weights: Box<[f64; BINS]>,
    roi: Box<[Complex; BINS]>,
    remodulation: Box<[Complex; BINS]>,
    slope: f64,
    previous_origin: Option<i64>,
}

impl PathA {
    pub(crate) fn new() -> Self {
        Self {
            phases: Vec::with_capacity(NYQUIST - 1),
            next_phases: Vec::with_capacity(NYQUIST - 1),
            input: Box::new([Complex::default(); BINS]),
            weights: Box::new([0.0; BINS]),
            roi: Box::new([Complex::default(); BINS]),
            remodulation: Box::new([Complex::default(); BINS]),
            slope: f64::NAN,
            previous_origin: None,
        }
    }

    /// Oracle/test entry that prepares and shifts in one call.
    /// The optional periodic mask gives the proportion eligible for shifting.
    /// When omitted the geometric ROI coverage alone is used.
    #[cfg(test)]
    pub(crate) fn render(
        &mut self,
        frame: Frame<'_>,
        output: Render<'_>,
        ratio: f64,
        peaks: &[Peak],
        periodic: Option<&[f64; BINS]>,
    ) -> Synthesis {
        self.prepare(frame, ratio, peaks, periodic);
        output.spectral(frame, |bins| {
            if ratio != 1.0 || self.phases.iter().any(|phase| !phase.aligned) {
                self.shift(bins, ratio, peaks, periodic, |_, _| 1.0, |_| 1.0);
            }
        })
    }

    pub(super) fn is_aligned(&self) -> bool {
        self.phases.iter().all(|phase| phase.aligned)
    }

    pub(super) fn prepare(
        &mut self,
        frame: Frame<'_>,
        ratio: f64,
        peaks: &[Peak],
        periodic: Option<&[f64; BINS]>,
    ) {
        assert!(
            ratio.is_finite() && ratio > 0.0,
            "invalid Path A pitch ratio"
        );
        assert!(
            peaks.len() < NYQUIST && peaks.windows(2).all(|pair| pair[0].id < pair[1].id),
            "Path A peak IDs must be unique and ordered"
        );
        assert!(
            periodic.is_none_or(|mask| mask.iter().all(|v| (0.0..=1.0).contains(v))),
            "invalid Path A periodic mask"
        );

        let origin = frame.time.origin();
        // After a route gap, the previous phase belongs to a different run.
        let continuous = self
            .previous_origin
            .and_then(|previous| previous.checked_add(H as i64))
            == Some(origin);
        let mut previous = self.phases.iter().peekable();
        for peak in peaks {
            assert!(
                (0.0..NYQUIST as f64).contains(&peak.source_bin)
                    && peak.source_bin > 0.0
                    && (0.0..NYQUIST as f64).contains(&peak.local_bin)
                    && peak.local_bin > 0.0
                    && peak.input_phase.is_finite()
                    && peak.core_width >= 0.0
                    && peak.outer_width > peak.core_width
                    && peak.outer_width <= NYQUIST as f64
                    && (0.0..=1.0).contains(&peak.activity),
                "invalid Path A peak {}",
                peak.id,
            );
            let target_bin = ratio * peak.local_bin;
            assert!(
                target_bin.is_finite(),
                "invalid Path A target for peak {}",
                peak.id
            );
            let mut output_phase = peak.input_phase;
            let mut aligned = ratio == 1.0;
            while previous.next_if(|phase| phase.id < peak.id).is_some() {}
            if let Some(phase) = previous.next_if(|phase| phase.id == peak.id) {
                if continuous && (ratio != 1.0 || !phase.aligned) {
                    let mean_bin = 0.5 * phase.target_bin + 0.5 * target_bin;
                    let advance = TAU * H as f64 * mean_bin.rem_euclid(K as f64) / K as f64;
                    output_phase = wrap_phase(phase.output_phase + advance);
                    if ratio == 1.0 {
                        (output_phase, aligned) =
                            super::time::resync_phase(output_phase, peak.input_phase);
                    }
                }
            }
            self.next_phases.push(Phase {
                id: peak.id,
                target_bin,
                output_phase,
                aligned,
            });
        }
        std::mem::swap(&mut self.phases, &mut self.next_phases);
        self.next_phases.clear();
        self.previous_origin = Some(origin);

        let slope = TAU * (FFT_ORIGIN as f64 - frame.amplitude_centroid) / K as f64;
        if ratio != 1.0 && slope != self.slope {
            self.slope = slope;
            for (k, value) in self.remodulation.iter_mut().enumerate() {
                *value = Complex::polar(1.0, slope * k as f64);
            }
        }
    }

    fn partition(
        &mut self,
        bins: &mut [Complex; BINS],
        peaks: &[Peak],
        periodic: Option<&[f64; BINS]>,
    ) {
        self.input.copy_from_slice(bins);
        self.weights.fill(0.0);
        for peak in peaks {
            for k in peak.support() {
                self.weights[k] += peak.weight(k);
            }
        }
        for k in 1..NYQUIST {
            let eligible = periodic.map_or(1.0, |mask| mask[k]);
            let total = self.weights[k];
            bins[k] = self.input[k].scale(1.0 - eligible * total.min(1.0));
            self.weights[k] = eligible / total.max(1.0);
        }
    }

    pub(super) fn shift(
        &mut self,
        bins: &mut [Complex; BINS],
        ratio: f64,
        peaks: &[Peak],
        periodic: Option<&[f64; BINS]>,
        roi_gain: impl Fn(f64, f64) -> f64,
        residual_gain: impl Fn(usize) -> f64,
    ) {
        self.partition(bins, peaks, periodic);
        for (k, bin) in bins.iter_mut().enumerate().take(NYQUIST).skip(1) {
            let gain = residual_gain(k);
            if gain != 1.0 {
                accumulate(bin, self.input[k].scale(gain - 1.0));
            }
        }
        for (peak, phase) in peaks.iter().zip(&self.phases) {
            let target = phase.target_bin;
            let gain = if ratio == 1.0 { 1.0 } else { edge_gain(target) };
            let support = peak.support();
            if gain == 0.0 || support.is_empty() || peak.activity == 0.0 {
                continue;
            }
            let shift = target - peak.local_bin;
            let rotation = wrap_phase(phase.output_phase - peak.input_phase);
            if shift.fract() == 0.0 {
                let shift = shift as isize;
                let rotor = Complex::polar(gain, rotation);
                for k in support {
                    let dest = k as isize + shift;
                    if (1..NYQUIST as isize).contains(&dest) {
                        let edge = if ratio == 1.0 {
                            1.0
                        } else {
                            edge_gain(dest as f64)
                        };
                        let weight = self.weights[k]
                            * peak.weight(k)
                            * edge
                            * roi_gain(dest as f64, shift as f64);
                        accumulate(
                            &mut bins[dest as usize],
                            self.input[k].mul(rotor).scale(weight),
                        );
                    }
                }
                continue;
            }

            for k in support.clone() {
                let remod = self.remodulation[k];
                let demod = Complex {
                    re: remod.re,
                    im: -remod.im,
                };
                self.roi[k] = self.input[k]
                    .mul(demod)
                    .scale(self.weights[k] * peak.weight(k));
            }
            let whole = shift.ceil() as isize;
            let weights = sinc_weights(whole as f64 - shift);
            let rotor = Complex::polar(gain, rotation - shift * self.slope);
            let first = (support.start as isize + whole - RADIUS).max(1);
            let end = (support.end as isize + whole + RADIUS - 1).min(NYQUIST as isize);
            for dest in first..end {
                let dest = dest as usize;
                let source = dest as isize - whole;
                let mut value = Complex::default();
                for (offset, weight) in ((1 - RADIUS)..=RADIUS).zip(weights) {
                    let k = (source + offset) as usize;
                    if support.contains(&k) {
                        accumulate(&mut value, self.roi[k].scale(weight));
                    }
                }
                accumulate(
                    &mut bins[dest],
                    value
                        .mul(self.remodulation[dest])
                        .mul(rotor)
                        .scale(edge_gain(dest as f64) * roi_gain(dest as f64, shift)),
                );
            }
        }
    }
}

fn raised_cosine(position: f64) -> f64 {
    0.5 - 0.5 * (PI * position.clamp(0.0, 1.0)).cos()
}

fn edge_gain(bin: f64) -> f64 {
    raised_cosine(bin.min(NYQUIST as f64 - bin) / EDGE_TAPER)
}

fn wrap_phase(phase: f64) -> f64 {
    (phase + PI).rem_euclid(TAU) - PI
}

fn accumulate(sum: &mut Complex, value: Complex) {
    sum.re += value.re;
    sum.im += value.im;
}

// Normalized Blackman-windowed sinc kernel for fractional bin shifts.
fn sinc_weights(fraction: f64) -> [f64; (2 * RADIUS) as usize] {
    let mut weights = [0.0; (2 * RADIUS) as usize];
    for (offset, weight) in ((1 - RADIUS)..=RADIUS).zip(&mut weights) {
        let x = PI * (fraction - offset as f64);
        let sinc = if x == 0.0 { 1.0 } else { x.sin() / x };
        let angle = x / RADIUS as f64;
        *weight = sinc * (0.42 + 0.5 * angle.cos() + 0.08 * (2.0 * angle).cos());
    }
    let total = weights.iter().sum::<f64>();
    for weight in &mut weights {
        *weight /= total;
    }
    weights
}

#[cfg(test)]
mod tests;
