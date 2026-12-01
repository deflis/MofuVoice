use std::{f64::consts::PI, ops::Range};

use crate::dsp::{complex::Complex, fft::Fft, phase::wrap};

use super::{
    super::{
        api::{Frame, BINS, K, M},
        time::fft_index,
    },
    Error, Harmonic,
};

pub(in crate::dsp::stft_pitch) const MAX_RATIO: f64 = 16.0;

#[derive(Clone, Copy)]
pub(crate) struct RatioHistory<'a> {
    start: i64,
    end: i64,
    ratios: &'a [f64],
    constant: bool,
}

impl<'a> RatioHistory<'a> {
    /// Samples must describe consecutive absolute stream times, including the
    /// zero-padded startup region when rendering a startup frame.
    pub(crate) fn new(start: i64, ratios: &'a [f64]) -> Result<Self, Error> {
        if ratios.is_empty() || !ratios.iter().all(|&v| v > 0.0 && v <= MAX_RATIO) {
            return Err(Error::InvalidInput);
        }
        let end = start
            .checked_add(ratios.len() as i64)
            .ok_or(Error::InvalidTimeline)?;
        Ok(Self {
            start,
            end,
            ratios,
            constant: ratios.iter().all(|&v| v == ratios[0]),
        })
    }

    fn covers(self, start: i64, last: i64) -> bool {
        start >= self.start && last < self.end
    }

    fn at(self, sample: i64) -> f64 {
        self.ratios[(sample - self.start) as usize]
    }

    fn constant_over(self, start: i64, last: i64) -> bool {
        self.constant
            || self.ratios[(start - self.start) as usize..=(last - self.start) as usize]
                .iter()
                .all(|&v| v == self.at(start))
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Strength {
    /// Absolute sample times. A zero-duration ramp switches at that sample.
    pub(crate) start: i64,
    pub(crate) end: i64,
    pub(crate) from: f64,
    pub(crate) to: f64,
}

impl Strength {
    pub(crate) fn at(self, sample: i64) -> f64 {
        if sample >= self.end {
            self.to
        } else if sample <= self.start {
            self.from
        } else {
            let fraction = (sample as i128 - self.start as i128) as f64
                / (self.end as i128 - self.start as i128) as f64;
            self.from + fraction * (self.to - self.from)
        }
    }

    fn valid(self) -> bool {
        self.start <= self.end && [self.from, self.to].iter().all(|v| (0.0..=1.0).contains(v))
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Controls {
    pub(crate) strength: Strength,
    pub(crate) formant_gain: f64,
    /// Zero disables the Nyquist rolloff for forced in-band identity tests.
    /// Otherwise this is the transition width in rad/sample.
    pub(crate) alias_transition: f64,
    pub(crate) amplitude_floor: f64,
}

impl Controls {
    fn valid(self) -> bool {
        self.strength.valid()
            && self.formant_gain.is_finite()
            && self.formant_gain >= 0.0
            && (0.0..=PI).contains(&self.alias_transition)
            && self.amplitude_floor.is_finite()
            && self.amplitude_floor > 0.0
    }

    fn alias_gain(self, omega: f64) -> f64 {
        if self.alias_transition == 0.0 {
            return 1.0;
        }
        let fraction = ((PI - omega.abs()) / self.alias_transition).clamp(0.0, 1.0);
        (0.5 * PI * fraction).sin().powi(2)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Phase {
    center: i64,
    angle: f64,
    harmonic: Harmonic,
}

fn offset(time: i64, origin: i64) -> f64 {
    (time as i128 - origin as i128) as f64
}

impl Phase {
    pub(in crate::dsp::stft_pitch) fn harmonic(self) -> Harmonic {
        self.harmonic
    }

    /// Stationary model continuing the last synthesized envelope during release.
    pub(in crate::dsp::stft_pitch) fn release_harmonic(self) -> Harmonic {
        self.harmonic
            .stationary_at(offset(self.center, self.harmonic.origin))
    }

    pub(in crate::dsp::stft_pitch) fn frequency_hz(self) -> f64 {
        self.harmonic
            .omega(offset(self.center, self.harmonic.origin))
            * f64::from(super::super::api::SAMPLE_RATE)
            / std::f64::consts::TAU
    }

    pub(super) fn at_input_phase(self) -> Self {
        let relative = self
            .harmonic
            .relative_phase(offset(self.center, self.harmonic.origin));
        Self {
            angle: wrap(self.harmonic.center_phase() + relative),
            ..self
        }
    }

    pub(in crate::dsp::stft_pitch) fn resync(self, aligned: bool) -> (Self, bool) {
        let input = self.at_input_phase().angle;
        let (angle, aligned) = if aligned {
            (input, true)
        } else {
            super::super::time::resync_phase(self.angle, input)
        };
        (Self { angle, ..self }, aligned)
    }

    pub(crate) fn seed(harmonic: Harmonic) -> Self {
        Self {
            center: harmonic.origin,
            angle: harmonic.center_phase(),
            harmonic,
        }
    }

    /// Update once per track and frame. During release the previous model can
    /// remain anchored at its last fit while the synthesis center advances.
    pub(crate) fn advance(
        self,
        center: i64,
        harmonic: Harmonic,
        ratios: RatioHistory<'_>,
        amplitude_floor: f64,
    ) -> Result<Self, Error> {
        let start = self.center;
        if center <= start || !ratios.covers(start, center) {
            return Err(Error::InvalidTimeline);
        }
        if !harmonic.valid()
            || !self.harmonic.valid()
            || !amplitude_floor.is_finite()
            || amplitude_floor <= 0.0
        {
            return Err(Error::InvalidInput);
        }
        let q0 = offset(start, harmonic.origin);
        let q1 = offset(center, harmonic.origin);
        let p0 = offset(start, self.harmonic.origin);
        let p1 = offset(center, self.harmonic.origin);
        if !harmonic.valid_interval(q0.min(0.0), q1.max(0.0), amplitude_floor)
            || !self.harmonic.valid_interval(p0, p1, amplitude_floor)
        {
            return Err(Error::IllConditioned);
        }
        let duration = offset(center, start);
        let previous_increment =
            self.harmonic.relative_phase(p1) - self.harmonic.relative_phase(p0);
        let current_increment = harmonic.relative_phase(q1) - harmonic.relative_phase(q0);
        let increment = if ratios.constant_over(start, center) {
            ratios.at(start) * (0.5 * previous_increment + 0.5 * current_increment)
        } else {
            let weighted_omega = |sample| {
                let u = offset(sample, start) / duration;
                let previous = self.harmonic.omega(offset(sample, self.harmonic.origin));
                let current = harmonic.omega(offset(sample, harmonic.origin));
                ratios.at(sample) * ((1.0 - u) * previous + u * current)
            };
            let mut last = weighted_omega(start);
            let mut increment = 0.0;
            for sample in start + 1..=center {
                let next = weighted_omega(sample);
                increment += 0.5 * (last + next);
                last = next;
            }
            increment
        };
        Ok(Self {
            center,
            angle: wrap(self.angle + increment),
            harmonic,
        })
    }

    /// Add x-independent, strength-weighted remove/add models on the M-point support.
    /// Returns false if an ill-conditioned envelope suppressed both contributions.
    pub(crate) fn add_direct(
        self,
        frame: Frame<'_>,
        ratios: RatioHistory<'_>,
        controls: Controls,
        output: &mut [f64; M],
    ) -> Result<bool, Error> {
        if self.center != frame.time.origin() {
            return Err(Error::InvalidTimeline);
        }
        let start = frame.time.synthesis_start();
        self.render(start..frame.time.end, ratios, controls, |n, remove, add| {
            output[n] += add - remove;
        })
    }

    fn render(
        self,
        support: Range<i64>,
        ratios: RatioHistory<'_>,
        controls: Controls,
        mut emit: impl FnMut(usize, f64, f64),
    ) -> Result<bool, Error> {
        if !controls.valid() || !self.harmonic.valid() || !self.angle.is_finite() {
            return Err(Error::InvalidInput);
        }
        if !support.contains(&self.center) || !ratios.covers(support.start, support.end - 1) {
            return Err(Error::InvalidTimeline);
        }
        let model = self.harmonic;
        let q = |sample| offset(sample, model.origin);
        // A singular envelope would invalidate its input/output pairing. Suppress
        // both contributions for this frame; track strength is owned by the online route.
        if !model.valid_interval(
            q(support.start).min(0.0),
            q(support.end - 1).max(0.0),
            controls.amplitude_floor,
        ) {
            return Ok(false);
        }
        let center_phase = model.relative_phase(q(self.center));
        let constant = ratios.constant_over(support.start, support.end - 1);
        let weighted_omega = |sample| ratios.at(sample) * model.omega(q(sample));
        let mut process = |range: &mut dyn Iterator<Item = i64>| {
            let mut increment = 0.0;
            let mut previous = self.center;
            for sample in range {
                if constant {
                    increment =
                        ratios.at(sample) * (model.relative_phase(q(sample)) - center_phase);
                } else {
                    increment += 0.5
                        * offset(sample, previous)
                        * (weighted_omega(previous) + weighted_omega(sample));
                    previous = sample;
                }
                let strength = controls.strength.at(sample);
                let (re, im) = model.envelope(q(sample));
                let gain = controls.formant_gain * controls.alias_gain(weighted_omega(sample));
                let source = model.source(q(sample));
                let destination = re.hypot(im) * (self.angle + increment).cos();
                let remove = strength * source;
                let add = strength * gain * destination;
                if !remove.is_finite() || !add.is_finite() {
                    return Err(Error::InvalidInput);
                }
                emit((sample - support.start) as usize, remove, add);
            }
            Ok(())
        };
        process(&mut (self.center..support.end))?;
        process(&mut (support.start..self.center).rev())?;
        Ok(true)
    }
}

/// Long-window models for R = X - FFT(remove) and B' = FFT(add).
/// Accumulate all B tracks before transforming. The caller owns routing of R.
pub(crate) struct MergeSpectra {
    fft: Fft,
    remove: Vec<Complex>,
    add: Vec<Complex>,
}

impl MergeSpectra {
    pub(crate) fn new() -> Self {
        Self {
            fft: Fft::new(K),
            remove: vec![Complex::default(); K],
            add: vec![Complex::default(); K],
        }
    }

    pub(crate) fn clear(&mut self) {
        self.remove.fill(Complex::default());
        self.add.fill(Complex::default());
    }

    /// Returns false if an ill-conditioned envelope suppressed both contributions.
    pub(crate) fn accumulate(
        &mut self,
        frame: Frame<'_>,
        phase: Phase,
        ratios: RatioHistory<'_>,
        controls: Controls,
    ) -> Result<bool, Error> {
        if phase.center != frame.time.origin() {
            return Err(Error::InvalidTimeline);
        }
        phase.render(
            frame.time.analysis_start()..frame.time.end,
            ratios,
            controls,
            |n, remove, add| {
                let k = fft_index(n);
                let window = frame.analysis_window[n];
                self.remove[k].re += window * remove;
                self.add[k].re += window * add;
            },
        )
    }

    /// Transforms the accumulated models in place. Clear before the next frame.
    pub(crate) fn transform(&mut self) -> (&[Complex], &[Complex]) {
        self.fft.forward(&mut self.remove);
        self.fft.forward(&mut self.add);
        (&self.remove[..BINS], &self.add[..BINS])
    }
}
