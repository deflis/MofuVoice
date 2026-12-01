//! Causal observations on the engine's absolute sample grid.

mod pitch;
mod spectrum;
mod tracking;

pub(crate) use self::{
    pitch::F0Candidate,
    spectrum::{Peak, WindowTiming},
    tracking::{CommonPhase, Track},
};

use crate::dsp::{complex::Complex, fft::Fft};

use self::{pitch::Pitch, spectrum::Spectrum, tracking::Tracker};
use super::{
    api::{Frame, BINS, H, K, N, NM, SAMPLE_RATE},
    time::FrameTime,
};

const RATE: f64 = SAMPLE_RATE as f64;
pub(crate) const BAND_EDGES_HZ: [f64; 5] = [0.0, 500.0, 2_000.0, 5_000.0, RATE / 2.0];
pub(super) const TRACK_CAPACITY: usize = tracking::MAX_TRACKS;
pub(super) const PEAK_CAPACITY: usize = spectrum::MAX_PEAKS;
const BANDS: usize = BAND_EDGES_HZ.len() - 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TrackState {
    Birth,
    Active,
    Release,
}

pub(crate) struct Analysis {
    fft: Fft,
    long: Spectrum,
    mid: Spectrum,
    short: Spectrum,
    mid_window: [f64; NM],
    short_256: [f64; 256],
    short_512: [f64; 512],
    pitch: Pitch,
    tracker: Tracker,
    last: Option<(FrameTime, super::api::ShortWindow)>,
    periodicity: f64,
}

pub(crate) struct Observation<'a> {
    pub(crate) time: FrameTime,
    pub(crate) long: WindowTiming,
    pub(crate) mid: WindowTiming,
    pub(crate) short: WindowTiming,
    /// DC through Nyquist, with the same FFT origin and scaling as Render::spectral.
    pub(crate) long_spectrum: &'a [Complex],
    pub(crate) long_peaks: &'a [Peak],
    pub(crate) mid_peaks: &'a [Peak],
    pub(crate) f0: Option<F0Candidate>,
    /// Voiced alternatives in descending score order. Unvoiced is represented by `f0 == None`.
    pub(crate) candidates: &'a [F0Candidate],
    pub(crate) tracks: &'a [Track],
    pub(crate) common_phase: Option<CommonPhase>,
    pub(crate) periodicity: f64,
    pub(crate) periodicity_change: f64,
    pub(crate) short_band_energy: [f64; BANDS],
    pub(crate) short_band_flux: [f64; BANDS],
}

impl Analysis {
    pub(crate) fn new() -> Self {
        Self {
            fft: Fft::new(K),
            long: Spectrum::new(),
            mid: Spectrum::new(),
            short: Spectrum::new(),
            mid_window: hann(),
            short_256: hann(),
            short_512: hann(),
            pitch: Pitch::new(),
            tracker: Tracker::new(),
            last: None,
            periodicity: 0.0,
        }
    }

    /// History-dependent estimates restart after a discontinuity or a short-window change.
    pub(crate) fn analyze(&mut self, frame: Frame<'_>) -> Observation<'_> {
        let adjacent = self.last.is_some_and(|(time, short)| {
            time.end.checked_add(H as i64) == Some(frame.time.end) && short == frame.short_window
        });
        self.last = Some((frame.time, frame.short_window));
        if !adjacent {
            self.pitch.reset();
            self.tracker.reset();
            self.periodicity = 0.0;
        }
        let short_window: &[f64] = match frame.short_window {
            super::api::ShortWindow::Samples256 => &self.short_256,
            super::api::ShortWindow::Samples512 => &self.short_512,
        };
        let long = WindowTiming::new(
            frame.time,
            N,
            frame.amplitude_centroid,
            frame.energy_centroid,
        );
        let mid = WindowTiming::symmetric(frame.time, NM);
        let short = WindowTiming::symmetric(frame.time, short_window.len());
        self.long.analyze(
            &self.fft,
            frame.samples,
            frame.analysis_window,
            long,
            adjacent,
            true,
        );
        self.mid.analyze(
            &self.fft,
            &frame.samples[N - NM..],
            &self.mid_window,
            mid,
            adjacent,
            true,
        );
        self.short.analyze(
            &self.fft,
            &frame.samples[N - short_window.len()..],
            short_window,
            short,
            adjacent,
            false,
        );

        let (short_band_energy, short_band_flux) = self.short.bands(adjacent);
        let f0 = self.pitch.estimate(&self.fft, frame, &self.long.peaks);
        let periodicity = f0.map_or(0.0, |candidate| candidate.confidence);
        let periodicity_change = periodicity - self.periodicity;
        self.periodicity = periodicity;
        let common_phase =
            self.tracker
                .update(&self.long.peaks, &self.mid.peaks, frame.time.origin(), f0);
        Observation {
            time: frame.time,
            long,
            mid,
            short,
            long_spectrum: &self.long.bins[..BINS],
            long_peaks: &self.long.peaks,
            mid_peaks: &self.mid.peaks,
            f0,
            candidates: &self.pitch.candidates,
            tracks: &self.tracker.tracks,
            common_phase,
            periodicity,
            periodicity_change,
            short_band_energy,
            short_band_flux,
        }
    }
}

fn hann<const L: usize>() -> [f64; L] {
    std::array::from_fn(|i| {
        (std::f64::consts::PI * (i as f64 + 0.5) / L as f64)
            .sin()
            .powi(2)
    })
}

fn wrap(phase: f64) -> f64 {
    use std::f64::consts::{PI, TAU};
    (phase + PI).rem_euclid(TAU) - PI
}

#[cfg(test)]
mod tests;
