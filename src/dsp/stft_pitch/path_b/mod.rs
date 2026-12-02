//! Dense reference harmonic regression and differential synthesis (§9).
pub(crate) mod regression;
pub(crate) mod synthesis;

use std::f64::consts::TAU;

use super::{
    api::{N, SAMPLE_RATE},
    time::FFT_ORIGIN,
};

const HZ_TO_OMEGA: f64 = TAU / SAMPLE_RATE as f64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Error {
    InvalidInput,
    InvalidTimeline,
    Capacity,
    IllConditioned,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Order {
    Stationary,
    ComplexAm,
}

impl Order {
    fn columns(self) -> usize {
        match self {
            Self::Stationary => 2,
            Self::ComplexAm => 4,
        }
    }
}

/// Known carrier at the FFT origin. Zero sweep selects a stationary carrier.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Carrier {
    pub(crate) hz: f64,
    pub(crate) hz_per_second: f64,
}

impl Carrier {
    fn omega(self, q: f64) -> f64 {
        HZ_TO_OMEGA * (self.hz + self.hz_per_second * q / SAMPLE_RATE as f64)
    }

    fn phase(self, q: f64) -> f64 {
        self.omega(q * 0.5) * q
    }

    fn valid(self) -> bool {
        (0.0..SAMPLE_RATE as f64 / 2.0).contains(&self.hz)
            && self.hz > 0.0
            && self.hz_per_second.is_finite()
            && self.omega(N as f64).is_finite()
            && self.omega(N as f64).abs() <= 4.0 * TAU
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Harmonic {
    pub(crate) origin: i64,
    pub(crate) carrier: Carrier,
    /// Coefficients [a, b, d, e] in z = a + d*q/N - i*(b + e*q/N).
    pub(crate) coefficients: [f64; 4],
}

impl Harmonic {
    pub(super) fn stabilize(mut self, floor: f64) -> Option<Self> {
        let start = -(FFT_ORIGIN as f64);
        let end = (N - 1 - FFT_ORIGIN) as f64;
        if !self.valid_interval(start, end, floor) {
            self.coefficients[2..].fill(0.0);
        }
        self.valid_interval(start, end, floor).then_some(self)
    }

    /// Freeze the envelope at `q` so release cannot extrapolate AM through zero.
    pub(super) fn stationary_at(self, q: f64) -> Self {
        let (re, im) = self.envelope(q);
        Self {
            coefficients: [re, -im, 0.0, 0.0],
            ..self
        }
    }

    fn envelope(self, q: f64) -> (f64, f64) {
        let [a, b, d, e] = self.coefficients;
        let u = q / N as f64;
        (a + d * u, -(b + e * u))
    }

    pub(crate) fn source(self, q: f64) -> f64 {
        let (re, im) = self.envelope(q);
        let (sin, cos) = self.carrier.phase(q).sin_cos();
        re * cos - im * sin
    }

    pub(crate) fn center_phase(self) -> f64 {
        let (re, im) = self.envelope(0.0);
        im.atan2(re)
    }

    /// Integrated total phase relative to the center on a line segment that
    /// avoids an envelope zero. The shortest angle is exact on such a segment.
    fn relative_phase(self, q: f64) -> f64 {
        let (a, b) = self.envelope(0.0);
        let (re, im) = self.envelope(q);
        self.carrier.phase(q) + (a * im - b * re).atan2(a * re + b * im)
    }

    pub(crate) fn omega(self, q: f64) -> f64 {
        let (re, im) = self.envelope(q);
        let [_, _, d, e] = self.coefficients;
        self.carrier.omega(q) + (-re * e - im * d) / (N as f64 * (re * re + im * im))
    }

    fn valid_interval(self, start: f64, end: f64, floor: f64) -> bool {
        let (re, im) = self.envelope(0.0);
        let [_, _, d, e] = self.coefficients;
        let slope = d * d + e * e;
        let nearest = if slope > 0.0 {
            (-(N as f64) * (re * d - im * e) / slope).clamp(start, end)
        } else {
            start
        };
        let (re, im) = self.envelope(nearest);
        let amplitude = re.hypot(im);
        // The residual-phase numerator is constant for a linear envelope.
        let rate = (-re * e - im * d).abs() / (N as f64 * amplitude * amplitude);
        amplitude >= floor && rate <= HZ_TO_OMEGA * 500.0
    }

    fn valid(self) -> bool {
        self.carrier.valid() && self.coefficients.iter().all(|v| v.is_finite())
    }
}

#[cfg(test)]
mod tests;
