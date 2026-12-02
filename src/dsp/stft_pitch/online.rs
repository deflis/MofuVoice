use std::f64::consts::{PI, TAU};

use crate::dsp::Sample;

use super::{
    analysis::{Analysis, Observation, TrackState, BAND_EDGES_HZ, PEAK_CAPACITY, TRACK_CAPACITY},
    api::{
        Error, Frame, FrameProcessor, Render, ShortWindow, Synthesis, BINS, H, K, M, N, SAMPLE_RATE,
    },
    engine::Engine,
    envelope::{self, Constraints, Envelope, IterationLimit, Transition},
    fifo::DelayLine,
    path_a::{PathA, Peak},
    path_b::{
        regression::{FitOptions, Regression},
        synthesis::{Controls, MergeSpectra, Phase, RatioHistory, Strength, MAX_RATIO},
        Carrier, Harmonic, Order,
    },
};

const BIN_HZ: f64 = SAMPLE_RATE as f64 / K as f64;
const B_LIMIT_HZ: f64 = 4_000.0;
const AMPLITUDE_FLOOR: f64 = 1e-8;
const CONTROL_HISTORY: usize = N + H;
/// Fundamental-equivalent Hz cap when projecting a track to the synthesis origin.
const SYNTHESIS_CORRECTION_HZ: f64 = 25.0;
/// Safety cap matching the tracker peak budget; prefer low-frequency partials first.
const B_FIT_CAPACITY: usize = PEAK_CAPACITY;

/// Routing for Asymmetric STFT. Selected when the processor is created.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Mode {
    #[default]
    AFull,
    BLimited,
    BFull,
    HybridBA,
}

impl Mode {
    fn uses_b(self, birth_hz: f64) -> bool {
        // Keep the input-side assignment for the lifetime of a track.
        match self {
            Self::AFull => false,
            Self::BFull => true,
            Self::BLimited | Self::HybridBA => birth_hz <= B_LIMIT_HZ,
        }
    }

    fn has_a(self) -> bool {
        matches!(self, Self::AFull | Self::HybridBA)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Parameters {
    pub(crate) pitch: f64,
    pub(crate) formant: f64,
    pub(crate) envelope_strength: f64,
    pub(crate) aperiodic_strength: f64,
}

impl Parameters {
    pub(crate) const NEUTRAL: Self = Self {
        pitch: 1.0,
        formant: 1.0,
        envelope_strength: 1.0,
        aperiodic_strength: 0.0,
    };

    fn validate(self) -> Result<(), Error> {
        for (name, ratio) in [("pitch", self.pitch), ("formant", self.formant)] {
            if !(1.0 / MAX_RATIO..=MAX_RATIO).contains(&ratio) {
                return Err(Error::InvalidParameter(name));
            }
        }
        for (name, strength) in [
            ("envelope_strength", self.envelope_strength),
            ("aperiodic_strength", self.aperiodic_strength),
        ] {
            if !(0.0..=1.0).contains(&strength) {
                return Err(Error::InvalidParameter(name));
            }
        }
        Ok(())
    }

    fn smooth(&mut self, target: Self) {
        fn step(value: &mut f64, target: f64) {
            // Roughly 8 ms time constant at 48 kHz.
            let delta = target - *value;
            *value = if delta.abs() < 1e-6 {
                target
            } else {
                *value + delta / 384.0
            };
        }
        step(&mut self.pitch, target.pitch);
        step(&mut self.formant, target.formant);
        step(&mut self.envelope_strength, target.envelope_strength);
        step(&mut self.aperiodic_strength, target.aperiodic_strength);
    }
}

#[derive(Clone, Copy)]
struct Model {
    id: u64,
    phase: Phase,
    aligned: bool,
    strength: Strength,
}

struct PathB {
    regression: Regression,
    merge: MergeSpectra,
    carriers: Vec<Carrier>,
    ids: Vec<u64>,
    candidates: Vec<(f64, u64, Carrier)>,
    previous: Vec<Model>,
    next: Vec<Model>,
}

impl PathB {
    fn new() -> Self {
        Self {
            regression: Regression::new(PEAK_CAPACITY).unwrap(),
            merge: MergeSpectra::new(),
            carriers: Vec::with_capacity(PEAK_CAPACITY),
            ids: Vec::with_capacity(PEAK_CAPACITY),
            candidates: Vec::with_capacity(PEAK_CAPACITY),
            // Room for releasing models of tracks the analysis already dropped.
            previous: Vec::with_capacity(2 * TRACK_CAPACITY),
            next: Vec::with_capacity(2 * TRACK_CAPACITY),
        }
    }

    fn update(
        &mut self,
        mode: Mode,
        frame: Frame<'_>,
        obs: &Observation<'_>,
        ratios: RatioHistory<'_>,
        pitch: f64,
    ) {
        let center = frame.time.origin();
        self.carriers.clear();
        self.ids.clear();
        self.candidates.clear();
        for track in obs.tracks {
            let hz = track.frequency_at(center as f64, SYNTHESIS_CORRECTION_HZ);
            if track.state != TrackState::Release
                && mode.uses_b(track.birth_hz)
                && (0.0..SAMPLE_RATE as f64 / 2.0).contains(&hz)
                && hz > 0.0
                && track.confidence >= 0.5
            {
                self.candidates.push((
                    hz,
                    track.id,
                    Carrier {
                        hz,
                        hz_per_second: track.slope_hz_per_second,
                    },
                ));
            }
        }
        // Keep the lowest partials (including the fundamental) when capping.
        self.candidates
            .sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        self.candidates.truncate(B_FIT_CAPACITY);
        self.candidates.sort_unstable_by_key(|(_, id, _)| *id);
        for &(_, id, carrier) in &self.candidates {
            self.ids.push(id);
            self.carriers.push(carrier);
        }
        let fit = if self.carriers.is_empty() {
            None
        } else {
            self.regression
                .fit(
                    frame,
                    &self.carriers,
                    FitOptions {
                        // Stationary keeps the realtime QR within a hop; AM is for offline/tests.
                        order: Order::Stationary,
                        mu_amplitude: 0.0,
                        mu_slope: 0.0,
                    },
                    None,
                )
                .ok()
        };
        let mut fitted = fit
            .iter()
            .flat_map(|fit| self.ids.iter().zip(fit.harmonics))
            .peekable();
        for track in obs.tracks {
            let previous = self
                .previous
                .iter()
                .find(|model| model.id == track.id)
                .copied();
            let harmonic = match fitted.next_if(|(id, _)| **id == track.id) {
                // Failed stabilize falls through to release rather than hard drop.
                Some((_, harmonic)) => harmonic.stabilize(AMPLITUDE_FLOOR),
                None => None,
            };
            if let Some(model) = step(track.id, previous, harmonic, frame, ratios, pitch) {
                self.next.push(model);
            }
        }
        // Release lasts fewer hops than the M-sample fade, so finish fades
        // for tracks the analysis has already dropped.
        for &previous in &self.previous {
            if self.next.len() < self.next.capacity()
                && obs.tracks.iter().all(|track| track.id != previous.id)
            {
                if let Some(model) = step(previous.id, Some(previous), None, frame, ratios, pitch) {
                    self.next.push(model);
                }
            }
        }
        std::mem::swap(&mut self.previous, &mut self.next);
        self.next.clear();
    }

    fn owns(&self, id: u64) -> bool {
        self.ids.binary_search(&id).is_ok() || self.previous.iter().any(|model| model.id == id)
    }
}

fn step(
    id: u64,
    previous: Option<Model>,
    fitted: Option<Harmonic>,
    frame: Frame<'_>,
    ratios: RatioHistory<'_>,
    pitch: f64,
) -> Option<Model> {
    let center = frame.time.origin();
    let start = frame.time.finalized().start;
    let (harmonic, target) = match fitted {
        Some(harmonic) => (harmonic, 1.0),
        None => {
            let previous = previous?;
            if previous.strength.at(start) == 0.0 {
                return None;
            }
            (previous.phase.release_harmonic(), 0.0)
        }
    };
    let (phase, was_aligned) = if let Some(previous) = previous {
        let phase = previous
            .phase
            .advance(center, harmonic, ratios, AMPLITUDE_FLOOR)
            .ok()?;
        (phase, previous.aligned)
    } else {
        (Phase::seed(harmonic), true)
    };
    let (phase, aligned) = if pitch == 1.0 {
        phase.resync(was_aligned)
    } else {
        (phase, false)
    };
    let strength = match previous {
        Some(previous) if previous.strength.to == target => previous.strength,
        _ => Strength {
            start,
            end: frame.time.end,
            from: previous.map_or(0.0, |model| model.strength.at(start)),
            to: target,
        },
    };
    Some(Model {
        id,
        phase,
        aligned,
        strength,
    })
}

pub(super) struct Online {
    mode: Mode,
    identity_controls: bool,
    target: Parameters,
    current: Parameters,
    history: DelayLine<Parameters, CONTROL_HISTORY>,
    controls: Box<[Parameters; CONTROL_HISTORY]>,
    ratios: Box<[f64; CONTROL_HISTORY]>,
    analysis: Analysis,
    a: Option<PathA>,
    b: Option<PathB>,
    envelope: Envelope,
    a_peaks: Vec<Peak>,
    a_eligible: Box<[f64; BINS]>,
    periodic: Box<[f64; BINS]>,
    confidence: Box<[f64; BINS]>,
    amplitude: Box<[f64; BINS]>,
    noise: Box<[f64; BINS]>,
    band_floor: [f64; 4],
    spacing: f64,
}

pub(crate) struct OnlineEngine<T>(Engine<T, Online>);

impl<T: Sample> OnlineEngine<T> {
    pub(crate) fn new(
        sample_rate: u32,
        short_window: ShortWindow,
        mode: Mode,
        params: Parameters,
        force_bypass: bool,
    ) -> Result<Self, Error> {
        params.validate()?;
        if force_bypass {
            return Engine::delayed_dry(sample_rate).map(Self);
        }
        super::engine::validate_rate(sample_rate)?;
        Engine::with_processor(
            sample_rate,
            short_window,
            Online {
                mode,
                identity_controls: false,
                target: params,
                current: params,
                history: DelayLine::filled(params),
                controls: Box::new([params; CONTROL_HISTORY]),
                ratios: Box::new([params.pitch; CONTROL_HISTORY]),
                analysis: Analysis::new(),
                a: mode.has_a().then(PathA::new),
                b: (mode != Mode::AFull).then(PathB::new),
                envelope: Envelope::new(IterationLimit::Sixteen),
                a_peaks: Vec::with_capacity(TRACK_CAPACITY),
                a_eligible: Box::new([1.0; BINS]),
                periodic: Box::new([0.0; BINS]),
                confidence: Box::new([0.0; BINS]),
                amplitude: Box::new([0.0; BINS]),
                noise: Box::new([0.0; BINS]),
                band_floor: [0.0; 4],
                spacing: f64::INFINITY,
            },
        )
        .map(Self)
    }

    pub(crate) fn new_product(
        sample_rate: u32,
        short_window: ShortWindow,
        mode: Mode,
        params: Parameters,
    ) -> Result<Self, Error> {
        let mut engine = Self::new(sample_rate, short_window, mode, params, false)?;
        engine.0.enable_exact_dry();
        Ok(engine)
    }

    pub(crate) fn parameters(&mut self) -> Parameters {
        self.0.processor_mut().expect("interactive STFT").target
    }

    pub(crate) fn set_parameters(&mut self, params: Parameters) -> Result<(), Error> {
        params.validate()?;
        if let Some(online) = self.0.processor_mut() {
            online.target = params;
        }
        Ok(())
    }

    pub(crate) fn latency_samples(&self) -> usize {
        self.0.latency_samples()
    }

    pub(crate) fn process(&mut self, input: &[T], output: &mut [T]) -> Result<(), Error> {
        self.0.process(input, output)
    }
}

impl FrameProcessor for Online {
    fn push_sample(&mut self) {
        self.current.smooth(self.target);
        self.history.push(self.current);
    }

    fn is_identity(&self) -> bool {
        self.identity_controls
            && self.a.as_ref().is_none_or(PathA::is_aligned)
            && self
                .b
                .as_ref()
                .is_none_or(|b| b.previous.iter().all(|model| model.aligned))
    }

    fn render(&mut self, frame: Frame<'_>, output: Render<'_>) -> Synthesis {
        self.history.copy_history(&mut self.controls);
        for (ratio, params) in self.ratios.iter_mut().zip(self.controls.iter()) {
            *ratio = params.pitch;
        }
        let params = self.controls[H + super::time::FFT_ORIGIN];
        let unity_pitch_history = self.ratios.iter().all(|&ratio| ratio == 1.0);
        self.identity_controls = unity_pitch_history
            && (params.formant == 1.0
                || (params.envelope_strength == 0.0 && params.aperiodic_strength == 0.0));
        let ratios = RatioHistory::new(
            frame.time.analysis_start() - H as i64,
            self.ratios.as_slice(),
        )
        .unwrap();
        let obs = self.analysis.analyze(frame);
        // Fit Path B before ROI routing so unfitted B-band tracks can fall back to A.
        if let Some(b) = &mut self.b {
            b.update(self.mode, frame, &obs, ratios, params.pitch);
        }

        self.periodic.fill(0.0);
        self.a_eligible.fill(1.0);
        self.confidence.fill(0.0);
        self.a_peaks.clear();
        // Without F0 the tracker only releases existing tracks, so keep their
        // last harmonic ROI instead of widening it.
        if let Some(f0) = obs.f0 {
            self.spacing = f0.hz / BIN_HZ;
        }
        let spacing = self.spacing;
        let core_width = (0.43 * spacing).min(7.0);
        let outer_width = (0.8 * spacing).min(14.0);
        for track in obs.tracks {
            let local_bin =
                track.frequency_at(frame.time.origin() as f64, SYNTHESIS_CORRECTION_HZ) / BIN_HZ;
            if local_bin <= 0.0 || local_bin >= (BINS - 1) as f64 {
                continue;
            }
            let activity = match track.state {
                TrackState::Birth => 0.5,
                TrackState::Active => 1.0,
                TrackState::Release => track.confidence,
            };
            let peak = Peak {
                id: track.id,
                source_bin: track.source_bin,
                local_bin,
                input_phase: track.phase,
                core_width,
                outer_width,
                activity,
            };
            let assigned_b = self
                .b
                .as_ref()
                .is_some_and(|b| self.mode.uses_b(track.birth_hz) && b.owns(track.id));
            if track.state != TrackState::Release {
                let center_bin = track.source_bin.round() as usize;
                self.confidence[center_bin] = self.confidence[center_bin].max(track.confidence);
            }
            for k in peak.support() {
                let coverage = peak.weight(k);
                self.periodic[k] = (self.periodic[k] + coverage).min(1.0);
                if assigned_b {
                    self.a_eligible[k] = (self.a_eligible[k] - coverage).max(0.0);
                }
            }
            if self.mode.has_a() && !assigned_b {
                self.a_peaks.push(peak);
            }
        }
        self.a_peaks.sort_unstable_by_key(|peak| peak.id);

        let aperiodic = params.formant != 1.0 && params.aperiodic_strength > 0.0;
        let periodic_correction =
            params.envelope_strength > 0.0 && (params.pitch != 1.0 || params.formant != 1.0);
        let mut speech = [0.0; 4];
        let mut onset = false;
        for (band, floor) in self.band_floor.iter_mut().enumerate() {
            let energy = obs.short_band_energy[band];
            let flux = obs.short_band_flux[band];
            // Keep a tiny floor through digital silence and seed attacks below
            // the hop energy so later speech keeps excess/onset headroom.
            let prior = *floor;
            let excess = if energy <= 0.0 {
                0.0
            } else {
                ((energy - prior) / energy).clamp(0.0, 1.0)
            };
            *floor = if energy <= 0.0 {
                1e-12
            } else if prior <= 1e-12 {
                (0.25 * energy).max(1e-12)
            } else {
                (prior * 1.0004).min(energy)
            };
            let change = flux.clamp(0.0, 1.0);
            speech[band] = excess * (1.0 - change);
            onset |= change > 0.5 && excess > 0.5;
        }
        // Update even while correction is idle so a later parameter change starts
        // with the current vowel and never resurrects an old envelope.
        for (amplitude, bin) in self.amplitude.iter_mut().zip(obs.long_spectrum) {
            *amplitude = bin.re.hypot(bin.im);
        }
        // Search the inter-harmonic valleys near half the spacing; without F0
        // stay within the long window's main lobe.
        let (inner, outer) = obs.f0.map_or((1, 2 * K / N), |f0| {
            let spacing = f0.hz / BIN_HZ;
            (
                ((0.25 * spacing).floor() as usize).max(1),
                ((0.75 * spacing).ceil() as usize).max(2),
            )
        });
        let valley = |range: std::ops::RangeInclusive<usize>| {
            self.amplitude[range]
                .iter()
                .copied()
                .fold(f64::INFINITY, f64::min)
        };
        for (k, floor) in self.noise.iter_mut().enumerate() {
            // The envelope reads the floor only at tracked peaks.
            *floor = if self.confidence[k] == 0.0 {
                0.0
            } else {
                let left = if k > inner {
                    valley(k.saturating_sub(outer).max(1)..=k - inner)
                } else {
                    f64::INFINITY
                };
                let right = valley((k + inner).min(BINS - 1)..=(k + outer).min(BINS - 1));
                let floor = left.min(right);
                if floor.is_finite() {
                    floor
                } else {
                    0.0
                }
            };
        }
        self.envelope.update(envelope::Observation {
            amplitude: &self.amplitude,
            constraints: Constraints::Harmonics {
                confidence: &self.confidence,
                noise_floor: &self.noise,
            },
            f0_hz: obs.f0.map(|f0| f0.hz),
            voiced_confidence: obs.periodicity,
            transition: if onset {
                Transition::Transient
            } else if obs.periodicity_change.abs() > 0.25 {
                Transition::VowelChange
            } else {
                Transition::Steady
            },
        });
        let envelope = &self.envelope;
        let residual_gain = |k: usize| {
            let periodic = self.periodic[k];
            if !aperiodic || periodic == 1.0 {
                return 1.0;
            }
            let hz = k as f64 * BIN_HZ;
            let band = BAND_EDGES_HZ[1..].partition_point(|edge| *edge < hz);
            let taper = ((hz / 300.0).min((7_000.0 - hz) / 1_000.0).clamp(0.0, 1.0) * PI / 2.0)
                .sin()
                .powi(2);
            let gain = envelope.harmonic_gain(
                hz,
                hz,
                params.formant,
                params.aperiodic_strength * speech[band] * taper,
            );
            1.0 + (1.0 - periodic) * (gain - 1.0)
        };
        let alias_transition = if unity_pitch_history {
            0.0
        } else {
            8.0 * TAU / K as f64
        };
        let controls = |model: &Model| {
            let hz = model.phase.frequency_hz();
            Controls {
                strength: model.strength,
                formant_gain: if periodic_correction {
                    envelope.harmonic_gain(
                        hz,
                        params.pitch * hz,
                        params.formant,
                        params.envelope_strength,
                    )
                } else {
                    1.0
                },
                alias_transition,
                amplitude_floor: AMPLITUDE_FLOOR,
            }
        };

        if let Some(b) = &mut self.b {
            if self.a.is_none() && !aperiodic {
                return output.direct(|samples| {
                    samples.copy_from_slice(&frame.samples[N - M..]);
                    for model in &b.previous {
                        model
                            .phase
                            .add_direct(frame, ratios, controls(model), samples)
                            .unwrap();
                    }
                });
            }
            b.merge.clear();
            for model in &b.previous {
                b.merge
                    .accumulate(frame, model.phase, ratios, controls(model))
                    .unwrap();
            }
        }

        output.spectrum(|bins| {
            bins.copy_from_slice(obs.long_spectrum);
            let shifted_b = self.b.as_mut().filter(|b| !b.previous.is_empty()).map(|b| {
                let (removed, shifted) = b.merge.transform();
                for (bin, source) in bins.iter_mut().zip(removed) {
                    bin.re -= source.re;
                    bin.im -= source.im;
                }
                shifted
            });
            if let Some(a) = &mut self.a {
                let eligible = Some(self.a_eligible.as_ref());
                a.prepare(frame, params.pitch, &self.a_peaks, eligible);
                a.shift(
                    bins,
                    params.pitch,
                    &self.a_peaks,
                    eligible,
                    |bin, offset| {
                        envelope.roi_gain(bin, offset, params.formant, params.envelope_strength)
                    },
                    residual_gain,
                );
            } else {
                for (k, bin) in bins.iter_mut().enumerate() {
                    *bin = bin.scale(residual_gain(k));
                }
            }
            if let Some(shifted) = shifted_b {
                for (bin, model) in bins.iter_mut().zip(shifted) {
                    bin.re += model.re;
                    bin.im += model.im;
                }
            }
        })
    }
}

#[cfg(test)]
mod tests;
