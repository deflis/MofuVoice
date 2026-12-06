//! Fixed-delay streaming integration for asymmetric subband LP-PSOLA.

use std::collections::VecDeque;

use super::f0_gci::{F0Estimate, F0Estimator, GciDetector};
use super::highband::{HighBandProcessor, HighBandSyncMark};
use super::lpc::{
    lpc_to_lsp, lsp_to_lpc, warp_formant_lsp_at_rate, InverseFilter, LpcAnalyzer, LpcCoeffs,
    LpcMethod, LspFreqs, LspSmoother, SynthesisFilter, DEFAULT_MIN_LSP_SPACING, LPC_WINDOW_LEN,
};
use super::psola::{
    adaptive_left_budget, ContinuousPitchClock, ResidualPsolaEngine, SourcePulseMark,
    SynthesisMark, SynthesisMode, WindowMode,
};
use super::separation::{CausalPeriodicSeparator, SeparatedResidual};
use super::subband::{DeEmphasis, PreEmphasis, SubbandRecombiner, SubbandSplitter, FIR_RADIUS};

const FIXED_DELAY_LOW: usize = 197;
const FIXED_DELAY_HIGH: usize = 2 * FIXED_DELAY_LOW;
pub(crate) const LATENCY: usize = FIXED_DELAY_HIGH + 2 * FIR_RADIUS;

const ALIGN_RING: usize = 1024;
const ALIGN_MASK: usize = ALIGN_RING - 1;
const UNITY_EPS: f64 = 1e-12;
// Low tick k is emitted at 2*k + 1 and represents input time 2*k + 1 - 23.
// The same event reaches the complementary high stream at input time + 46.
// For output tick k + FIXED_DELAY_LOW this mapping also includes the interpolation delay of 23.
const HIGH_ALIGNMENT_OFFSET: f64 = 24.0;
const PENDING_CAPACITY: usize = 16;
const LPC_SUBFRAME: u64 = 32;
// A 128-frame callback sees exactly 64 low ticks. Keep the two analysis phases
// 64 ticks apart so they cannot share any such window, regardless of alignment.
const LPC_HOP: u64 = 128;

struct PendingPulse {
    target: f64,
    pitch: f64,
    deadline: u64,
    ready: u64,
}

struct PendingHighPulse {
    mark: HighBandSyncMark,
    deadline: u64,
    ready: u64,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct AwSbLppsolaConfig {
    pub lpc_method: LpcMethod,
    pub window_mode: WindowMode,
    pub synthesis_mode: SynthesisMode,
    pub enable_periodic_separation: bool,
    pub enable_highband_processing: bool,
    pub enable_unity_bypass: bool,
}

impl Default for AwSbLppsolaConfig {
    fn default() -> Self {
        Self {
            lpc_method: LpcMethod::Autocorrelation,
            window_mode: WindowMode::AdaptiveAsymmetric,
            synthesis_mode: SynthesisMode::AdaptiveHybrid,
            enable_periodic_separation: true,
            enable_highband_processing: true,
            enable_unity_bypass: true,
        }
    }
}

#[derive(Clone, Copy)]
struct VocalTract {
    lpc: LpcCoeffs,
    lsp: LspFreqs,
}

impl VocalTract {
    fn update(&mut self, lsp: LspFreqs) {
        // Keep the last stable pair if a candidate cannot be conditioned.
        if lsp != self.lsp {
            if let Ok(lpc) = lsp_to_lpc(&lsp) {
                *self = Self { lpc, lsp };
            }
        }
    }
}

#[derive(Clone, Copy)]
struct AlignedSample {
    tract: VocalTract,
    dry: f64,
    aperiodic: f64,
    period: f64,
    pitch: f64,
    cycle_sample: f64,
    voicing: f64,
    gci_confidence: f64,
    transient: f64,
}

pub(crate) struct AwSbLppsola {
    config: AwSbLppsolaConfig,
    low_rate: f64,
    cycle_low: f64,
    cycle_low_alpha: f64,
    periodic_power: [f64; 2],
    periodic_power_alpha: f64,
    source_tone_phase: f64,
    source_tone: [f64; 2],
    source_tone_alpha: f64,
    high_time: u64,
    splitter: SubbandSplitter,
    recombiner: SubbandRecombiner,
    pre_emphasis: PreEmphasis,
    de_emphasis: DeEmphasis,
    analyzer: LpcAnalyzer,
    analysis_history: [f64; LPC_WINDOW_LEN],
    analysis_scratch: [f64; LPC_WINDOW_LEN],
    analysis_cursor: usize,
    smoother: LspSmoother,
    initial_tract: VocalTract,
    inverse_tract: VocalTract,
    warp_smoother: LspSmoother,
    warp_active: bool,
    warped_tract: VocalTract,
    inverse: InverseFilter,
    synthesis: SynthesisFilter,
    f0: F0Estimator,
    gci: GciDetector,
    latest_gci: Option<(f64, f64)>,
    separator: CausalPeriodicSeparator,
    low_band_mix: f64,
    low_band_mix_step: f64,
    voicing: f64,
    voicing_attack: f64,
    voicing_release: f64,
    clock: ContinuousPitchClock,
    clock_marks: [f64; 8],
    pending_low: VecDeque<PendingPulse>,
    pending_high: VecDeque<PendingHighPulse>,
    psola: ResidualPsolaEngine,
    highband: HighBandProcessor,
    aligned: Box<[AlignedSample]>,
    dry_delay: [f64; LATENCY],
    dry_cursor: usize,
    wet_mix: f64,
    bypass_step: f64,
    last_wet_controls: (f64, f64),
    #[cfg(test)]
    low_covered: bool,
    #[cfg(test)]
    last_synthesis: LpcCoeffs,
    #[cfg(test)]
    last_excitation: f64,
}

impl AwSbLppsola {
    pub(crate) fn new(sample_rate: u32, config: AwSbLppsolaConfig) -> Result<Self, &'static str> {
        crate::validate_sample_rate(sample_rate)?;
        let low_rate = f64::from(sample_rate) / 2.0;
        let smoother = LspSmoother::new(0.003, DEFAULT_MIN_LSP_SPACING)?;
        let lsp = smoother.current();
        let initial_tract = VocalTract {
            lpc: lsp_to_lpc(&lsp)?,
            lsp,
        };
        let splitter = SubbandSplitter::new(sample_rate)?;
        let highband = HighBandProcessor::new(sample_rate, FIXED_DELAY_HIGH)?;
        debug_assert_eq!(highband.sample_rate(), sample_rate);
        debug_assert_eq!(
            splitter.delay_samples() + highband.fixed_delay_high(),
            LATENCY
        );
        debug_assert_eq!(
            (1 + splitter.delay_samples() - splitter.low_half_rate_delay_samples()) as f64,
            HIGH_ALIGNMENT_OFFSET
        );
        Ok(Self {
            config,
            low_rate,
            cycle_low: 0.0,
            cycle_low_alpha: 1.0 - (-std::f64::consts::TAU * 650.0 / low_rate).exp(),
            periodic_power: [0.0; 2],
            periodic_power_alpha: 1.0 - (-1.0 / (0.012 * low_rate)).exp(),
            source_tone_phase: 0.0,
            source_tone: [0.0; 2],
            source_tone_alpha: 1.0 - (-std::f64::consts::TAU * 25.0 / low_rate).exp(),
            high_time: 0,
            splitter,
            recombiner: SubbandRecombiner::new(0),
            pre_emphasis: PreEmphasis::new(0.97)?,
            de_emphasis: DeEmphasis::new(0.97)?,
            analyzer: LpcAnalyzer::new(low_rate, config.lpc_method, 0.993)?,
            analysis_history: [0.0; LPC_WINDOW_LEN],
            analysis_scratch: [0.0; LPC_WINDOW_LEN],
            analysis_cursor: 0,
            smoother,
            initial_tract,
            inverse_tract: initial_tract,
            warp_smoother: LspSmoother::new(0.006, DEFAULT_MIN_LSP_SPACING)?,
            warp_active: false,
            warped_tract: initial_tract,
            inverse: InverseFilter::new(),
            synthesis: SynthesisFilter::new(),
            f0: F0Estimator::new(low_rate)?,
            gci: GciDetector::new(low_rate)?,
            latest_gci: None,
            separator: CausalPeriodicSeparator::new(low_rate)?,
            low_band_mix: 0.0,
            low_band_mix_step: (0.0025 * low_rate).ceil().recip(),
            voicing: 0.0,
            voicing_attack: 1.0 - (-1.0 / (0.005 * low_rate)).exp(),
            voicing_release: 1.0 - (-1.0 / (0.003 * low_rate)).exp(),
            clock: ContinuousPitchClock::new(),
            clock_marks: [0.0; 8],
            pending_low: VecDeque::with_capacity(PENDING_CAPACITY),
            pending_high: VecDeque::with_capacity(PENDING_CAPACITY),
            psola: ResidualPsolaEngine::new(
                low_rate,
                FIXED_DELAY_LOW,
                config.window_mode,
                config.synthesis_mode,
            )?,
            highband,
            aligned: vec![
                AlignedSample {
                    tract: initial_tract,
                    dry: 0.0,
                    aperiodic: 0.0,
                    period: 0.0,
                    pitch: 1.0,
                    cycle_sample: 0.0,
                    voicing: 0.0,
                    gci_confidence: 0.0,
                    transient: 0.0,
                };
                ALIGN_RING
            ]
            .into_boxed_slice(),
            dry_delay: [0.0; LATENCY],
            dry_cursor: 0,
            wet_mix: 0.0,
            bypass_step: 1.0 / (0.002 * f64::from(sample_rate)).ceil(),
            last_wet_controls: (1.0, 1.0),
            #[cfg(test)]
            low_covered: false,
            #[cfg(test)]
            last_synthesis: initial_tract.lpc,
            #[cfg(test)]
            last_excitation: 0.0,
        })
    }

    pub(crate) fn latency(&self) -> usize {
        LATENCY
    }

    pub(crate) fn push(
        &mut self,
        sample: f64,
        pitch_ratio: f64,
        preserve_formants: bool,
        formant_ratio: f64,
    ) -> f64 {
        let clean = if sample.is_finite() { sample } else { 0.0 };
        let pitch = safe_ratio(pitch_ratio);
        let formant = if preserve_formants {
            safe_ratio(formant_ratio)
        } else {
            pitch
        };
        let bypass = self.config.enable_unity_bypass && is_unity(pitch) && is_unity(formant);
        let (pitch, formant) = if bypass && self.wet_mix > 0.0 {
            // Keep the wet trajectory active while the output fades away from it.
            self.last_wet_controls
        } else {
            if !bypass {
                self.last_wet_controls = (pitch, formant);
            }
            (pitch, formant)
        };
        let dry = self.dry_delay[self.dry_cursor];
        self.dry_delay[self.dry_cursor] = clean;
        self.dry_cursor = (self.dry_cursor + 1) % LATENCY;

        let frame = self.splitter.push(clean);
        self.highband
            .push_input(self.high_time, frame.high_full_rate);
        let low = frame
            .low_half_rate
            .map(|sample| self.process_low(sample, pitch, formant));
        self.flush_highband();
        let high_pitch = if self.config.enable_highband_processing {
            pitch
        } else {
            1.0
        };
        let high = self.highband.pop_output(self.high_time, high_pitch);
        let wet = self.recombiner.push_frame(low, high);

        let wet_target = if bypass { 0.0 } else { 1.0 };
        if self.high_time == 0 {
            self.wet_mix = wet_target;
        } else {
            let delta = wet_target - self.wet_mix;
            if delta.abs() <= self.bypass_step {
                self.wet_mix = wet_target;
            } else {
                self.wet_mix += self.bypass_step.copysign(delta);
            }
        }
        self.high_time += 1;
        if self.wet_mix == 0.0 {
            dry
        } else if self.wet_mix == 1.0 {
            wet
        } else {
            (1.0 - self.wet_mix) * dry + self.wet_mix * wet
        }
    }

    fn process_low(&mut self, sample: f64, pitch: f64, formant: f64) -> f64 {
        debug_assert_eq!(self.high_time % 2, 1);
        let time = self.high_time / 2;
        let emphasized = self.pre_emphasis.process(sample);
        self.update_vocal_tract(time, emphasized);
        let dry = self
            .inverse
            .process_sample(emphasized, &self.inverse_tract.lpc);

        let _ = self.f0.push_low_pair(sample, dry);
        let f0 = self.f0.latest();
        if let Some(gci) = self.gci.push_residual(time, dry, &f0) {
            if self.config.enable_periodic_separation {
                self.separator.notify_gci(
                    gci.time,
                    gci.period_next_pred,
                    f0.voicing_confidence,
                    gci.confidence,
                );
            }
            if gci.segment_start {
                // Initialize only at a new voiced segment. Keep phase continuous across pitch
                // and period changes inside the segment.
                self.clock
                    .resync((time as f64 - gci.time) * pitch / gci.period_next_pred);
            }
            self.latest_gci = Some((gci.time, gci.confidence));
            self.psola.push_source_mark(SourcePulseMark {
                time: gci.time,
                period_prev: gci.period_prev,
                period_next: gci.period_next_pred,
                confidence: gci.confidence,
                localization: self.separator.pulse_localization(),
            });
        }

        // Require periodicity in the input at the tracked F0 before routing observed
        // low-band excitation. The F0 confidence may also come from this input channel.
        let acoustic_strength = if f0.voiced && self.config.enable_periodic_separation {
            (f0.voicing_confidence.min(self.f0.acoustic_periodicity()) - 0.25).max(0.0)
        } else {
            0.0
        };
        let low_band_target = if f0.voiced && self.config.enable_periodic_separation {
            ((self.f0.acoustic_periodicity() - 0.15) / 0.15).clamp(0.0, 1.0)
        } else {
            0.0
        };
        // Slew across an F0 analysis interval and reach zero within that interval
        // when input periodicity disappears.
        self.low_band_mix += (low_band_target - self.low_band_mix)
            .clamp(-self.low_band_mix_step, self.low_band_mix_step);
        let separated = if self.config.enable_periodic_separation {
            self.separator
                .process_sample(time, dry, f0.voicing_confidence, self.low_band_mix)
        } else {
            SeparatedResidual {
                periodic: dry,
                aperiodic: 0.0,
                periodicity: 0.0,
                transient: 0.0,
            }
        };
        self.psola.push_periodic_sample(time, separated.periodic);
        // Crossfade across voicing boundaries. The aligned transient gate also shields
        // the output from grains synthesized with excitation from other input times.
        let voicing_target = if f0.voiced {
            f0.voicing_confidence
                .max((acoustic_strength / 0.30).min(1.0))
        } else {
            0.0
        };
        let voicing_alpha = if voicing_target > self.voicing {
            self.voicing_attack
        } else {
            self.voicing_release
        };
        self.voicing += voicing_alpha * (voicing_target - self.voicing);
        let gci_confidence = self
            .latest_gci
            .filter(|(mark, _)| time as f64 - mark <= 3.0 * f0.period_low)
            .map_or(0.0, |(_, confidence)| confidence);
        self.aligned[time as usize & ALIGN_MASK] = AlignedSample {
            tract: self.inverse_tract,
            dry,
            aperiodic: separated.aperiodic,
            period: if f0.voiced { f0.period_low } else { 0.0 },
            pitch,
            cycle_sample: 0.0,
            voicing: self.voicing,
            gci_confidence,
            transient: separated.transient,
        };

        self.schedule(time, pitch, f0, gci_confidence);
        let (periodic, covered) = self.psola.pop_output(time);
        let Some(source_time) = time.checked_sub(FIXED_DELAY_LOW as u64) else {
            return 0.0;
        };
        let aligned = self.aligned[source_time as usize & ALIGN_MASK];
        // At unity the same residual and exact coefficient sequence enter the inverse pair
        // even when the dry output bypass is disabled.
        let mix = aligned.voicing * (1.0 - aligned.transient);
        let use_wet = covered && mix > 0.0 && !is_unity(pitch);
        let source_periodic = aligned.dry - aligned.aperiodic;
        for (power, sample) in self
            .periodic_power
            .iter_mut()
            .zip([source_periodic, periodic])
        {
            let observed = if use_wet { sample * sample * mix } else { 0.0 };
            *power += self.periodic_power_alpha * (observed - *power);
        }
        let residual = if use_wet {
            let original = (1.0 - mix) * aligned.dry + mix * aligned.aperiodic;
            // Fade out residual corrections when pitch changes across the synthesis delay.
            let pitch_stability = (1.0 - (pitch / aligned.pitch - 1.0).abs() / 0.05).max(0.0);
            let lag = aligned.period.floor() as u64;
            let mut leakage = 0.0;
            // Cancel some source-period energy left in the unshifted feed.
            // Use historical samples only while the voiced period is stable.
            let has_history =
                pitch > 1.0 && lag > 0 && time - source_time + lag + 1 < ALIGN_RING as u64;
            if let (true, Some(previous_time)) = (has_history, source_time.checked_sub(lag + 1)) {
                let older = self.aligned[previous_time as usize & ALIGN_MASK];
                let newer = self.aligned[(previous_time + 1) as usize & ALIGN_MASK];
                if (older.period - aligned.period).abs() <= 0.1 * aligned.period
                    && (newer.period - aligned.period).abs() <= 0.1 * aligned.period
                {
                    let fraction = aligned.period.fract();
                    let previous = |sample: AlignedSample| {
                        ((1.0 - mix) * sample.dry + mix * sample.aperiodic)
                            * (1.0 - sample.transient)
                    };
                    leakage = 0.5
                        * (pitch - 1.0).min(1.0)
                        * mix
                        * pitch_stability
                        * ((1.0 - fraction) * previous(newer) + fraction * previous(older));
                }
            }
            // Restore energy lost when a downshift stretches the excitation
            // between synthesis marks. Limit recovery when coverage is weak.
            let level_ratio = ((self.periodic_power[0] + 1e-12) / (self.periodic_power[1] + 1e-12))
                .sqrt()
                .clamp(1.0, 1.6);
            let gain =
                1.0 + (5.0 * (1.0 - pitch)).clamp(0.0, 1.0) * pitch_stability * (level_ratio - 1.0);
            let aperiodic_reduction = 0.8 * (gain - 1.0) * mix * aligned.aperiodic;
            original + mix * periodic * gain - aperiodic_reduction - leakage
        } else {
            aligned.dry
        };
        let lpc = self.synthesis_coeffs(source_time, aligned.tract, formant);
        #[cfg(test)]
        {
            self.low_covered = use_wet;
            self.last_synthesis = lpc;
            self.last_excitation = residual;
        }
        let mut output = self
            .de_emphasis
            .process(self.synthesis.process_sample(residual, &lpc));
        // Near an octave up, the source fundamental sits below the shifted
        // harmonics. Track its complex amplitude and remove part of the leak.
        let octave_mix = (2.0 * (pitch - 1.5)).clamp(0.0, 1.0);
        if octave_mix > 0.0 && aligned.period > 0.0 {
            self.source_tone_phase = (self.source_tone_phase + aligned.period.recip()).fract();
            let (sin, cos) = (std::f64::consts::TAU * self.source_tone_phase).sin_cos();
            let transient_gate = 1.0 - aligned.transient;
            let observed = output * transient_gate;
            self.source_tone[0] += self.source_tone_alpha * (observed * cos - self.source_tone[0]);
            self.source_tone[1] += self.source_tone_alpha * (observed * sin - self.source_tone[1]);
            if use_wet {
                let source_tone = 2.0 * (self.source_tone[0] * cos + self.source_tone[1] * sin);
                output -= 0.6 * octave_mix * transient_gate * source_tone;
            }
        } else {
            self.source_tone_phase = 0.0;
            self.source_tone = [0.0; 2];
        }
        self.cycle_low +=
            self.cycle_low_alpha * (output * (1.0 - aligned.transient) - self.cycle_low);
        // Broaden cycle averaging when a downshift stretches output cycles or
        // a large upshift leaves alternating cycles from the source period.
        let broadband_mix = (4.0 * (1.0 - pitch))
            .max(1.3 * (pitch - 1.5))
            .clamp(0.0, 0.65);
        let cycle_sample = self.cycle_low + broadband_mix * (output - self.cycle_low);
        self.aligned[source_time as usize & ALIGN_MASK].cycle_sample = cycle_sample;

        // Average the selected bands across consecutive output cycles.
        let output_period = aligned.period / pitch;
        let lag = output_period.floor() as u64;
        let has_history = use_wet && lag > 0 && time - source_time + lag + 1 < ALIGN_RING as u64;
        if let (true, Some(previous_time)) = (has_history, source_time.checked_sub(lag + 1)) {
            let older = self.aligned[previous_time as usize & ALIGN_MASK];
            let newer = self.aligned[(previous_time + 1) as usize & ALIGN_MASK];
            if (older.period - aligned.period).abs() <= 0.1 * aligned.period
                && (newer.period - aligned.period).abs() <= 0.1 * aligned.period
            {
                let fraction = output_period.fract();
                let previous =
                    (1.0 - fraction) * newer.cycle_sample + fraction * older.cycle_sample;
                let weight = 0.5
                    * aligned.voicing.sqrt()
                    * (1.0 - aligned.transient.max(older.transient).max(newer.transient));
                return output + weight * (previous - cycle_sample);
            }
        }
        output
    }

    fn update_vocal_tract(&mut self, time: u64, emphasized: f64) {
        let len = self.analyzer.window_len();
        self.analysis_history[self.analysis_cursor] = emphasized;
        self.analysis_cursor = (self.analysis_cursor + 1) % len;

        let count = time + 1;
        if count >= len as u64 && count.is_multiple_of(LPC_HOP) {
            let (head, tail) = self.analysis_history[..len].split_at(self.analysis_cursor);
            self.analysis_scratch[..tail.len()].copy_from_slice(tail);
            self.analysis_scratch[tail.len()..len].copy_from_slice(head);
            let lpc = self.analyzer.analyze(&self.analysis_scratch[..len]);
            // Reject a numerically unusable analysis frame and keep the last stable trajectory.
            if let Ok(lsp) = lpc_to_lsp(&lpc, DEFAULT_MIN_LSP_SPACING) {
                let _ = self.smoother.set_target(lsp, LPC_HOP as usize);
            }
        }
        if time.is_multiple_of(LPC_SUBFRAME) {
            let lsp = self.smoother.advance(LPC_SUBFRAME as usize);
            self.inverse_tract.update(lsp);
        }
    }

    fn synthesis_coeffs(&mut self, time: u64, tract: VocalTract, formant: f64) -> LpcCoeffs {
        if is_unity(formant) {
            self.warp_active = false;
            return tract.lpc;
        }
        if !self.warp_active {
            if self.warp_smoother.reset(tract.lsp).is_err() {
                return self.warped_tract.lpc;
            }
            self.warped_tract = tract;
            self.warp_active = true;
        }
        // The warp uses aligned input coefficients but its work is paced in output time.
        let hop = LPC_HOP;
        let output_time = time + FIXED_DELAY_LOW as u64;
        if output_time % hop == hop / 2 - 1 {
            if let Ok(target) = warp_formant_lsp_at_rate(
                &tract.lsp,
                formant,
                DEFAULT_MIN_LSP_SPACING,
                self.low_rate,
            ) {
                let _ = self.warp_smoother.set_target(target, LPC_HOP as usize);
            }
        }
        if output_time % LPC_SUBFRAME == LPC_SUBFRAME / 2 {
            self.warped_tract
                .update(self.warp_smoother.advance(LPC_SUBFRAME as usize));
        }
        self.warped_tract.lpc
    }

    fn schedule(&mut self, time: u64, pitch: f64, f0: F0Estimate, gci_confidence: f64) {
        let count = self
            .clock
            .advance(time, f0.period_low, pitch, &mut self.clock_marks);
        if f0.voiced && gci_confidence > 0.0 && !is_unity(pitch) {
            if let Some((gci, _)) = self.latest_gci {
                // Reserve extra samples for differences between tracked and measured periods.
                // For long periods, attempt immediately and let the asymmetric grain
                // fit its left flank inside the available output history.
                // Symmetric windows longer than the budget are attempted immediately. The
                // scheduler rejects infeasible windows and uncovered output uses aligned dry.
                let (left, right) = match self.config.window_mode {
                    WindowMode::AdaptiveAsymmetric => (
                        adaptive_left_budget(f0.period_low, FIXED_DELAY_LOW) + 4.0,
                        0.5,
                    ),
                    WindowMode::SymmetricHann => (f0.period_low, 1.0),
                };
                let ready = (gci + right * f0.period_low).ceil() as u64 + 2;
                for target in self.clock_marks[..count].iter().copied() {
                    let deadline =
                        (target + (FIXED_DELAY_LOW as f64 - left).max(0.0)).floor() as u64;
                    if self.pending_low.len() < PENDING_CAPACITY {
                        self.pending_low.push_back(PendingPulse {
                            target,
                            pitch,
                            deadline: deadline.saturating_sub(2),
                            ready,
                        });
                    }
                }
            }
        }
        // A sudden period increase can move a later deadline ahead of an earlier one.
        // Drain through the last due mark while preserving overlap and bridge order.
        let due = self
            .pending_low
            .iter()
            .rposition(|mark| time >= mark.ready.min(mark.deadline));
        for _ in 0..due.map_or(0, |index| index + 1) {
            let Some(mark) = self.pending_low.pop_front() else {
                break;
            };
            if let Some(synth) = self.psola.schedule_at(mark.target, mark.pitch, time) {
                // Only primary grains carry a source/output mark. PSOLA's bounded local
                // bridges remain low-band-only; uncovered high output uses its delayed dry.
                self.queue_highband(synth);
            }
        }
    }

    fn queue_highband(&mut self, mark: SynthesisMark) {
        if !self.config.enable_highband_processing || self.pending_high.len() == PENDING_CAPACITY {
            return;
        }
        let source = HighBandProcessor::low_to_high_time(mark.source_time, HIGH_ALIGNMENT_OFFSET);
        let output = HighBandProcessor::low_to_high_time(mark.output_time, HIGH_ALIGNMENT_OFFSET);
        let source_low = mark.source_time.round() as u64;
        let age = (self.high_time / 2).saturating_sub(source_low);
        if age >= ALIGN_RING as u64 {
            return;
        }
        let sample = self.aligned[source_low as usize & ALIGN_MASK];
        let source_period = 2.0 * mark.source_period;
        let synthesis_period = 2.0 * mark.synthesis_period;
        // Match HighBandProcessor's nominal support and allow two cubic taps beyond
        // the right endpoint. The complementary stream has its own input watermark.
        let left = synthesis_period.max(0.7 * source_period);
        let right = 0.3 * source_period;
        self.pending_high.push_back(PendingHighPulse {
            mark: HighBandSyncMark {
                source_time_high: source,
                output_time_high: output,
                source_period_high: source_period,
                synthesis_period_high: synthesis_period,
                pitch_ratio: mark.pitch_ratio,
                voicing_confidence: sample.voicing * sample.gci_confidence,
            },
            deadline: (output - left).ceil() as u64,
            ready: (source + right).ceil() as u64 + 2,
        });
    }

    fn flush_highband(&mut self) {
        let time = self.high_time;
        let due = self.pending_high.iter().rposition(|pulse| {
            time >= pulse
                .ready
                .min(pulse.deadline)
                .max(pulse.mark.source_time_high.ceil() as u64)
        });
        for _ in 0..due.map_or(0, |index| index + 1) {
            if self
                .pending_high
                .front()
                .is_some_and(|pulse| pulse.mark.source_time_high > time as f64)
            {
                // Preserve source order and let the future source center arrive.
                break;
            }
            let Some(pulse) = self.pending_high.pop_front() else {
                break;
            };
            // If support exceeds the latency budget, use only resident source taps and
            // writable output. HighBandProcessor softens the mix at incomplete coverage.
            if pulse.mark.output_time_high >= time as f64 {
                self.highband.schedule_mark(pulse.mark, time);
            }
        }
        debug_assert!((0.0..=1.0).contains(&self.highband.latest_periodicity()));
    }

    pub(crate) fn process_block(
        &mut self,
        input: &[f64],
        output: &mut [f64],
        pitch_ratio: f64,
        preserve_formants: bool,
        formant_ratio: f64,
    ) {
        assert_eq!(input.len(), output.len());
        for (&sample, out) in input.iter().zip(output) {
            *out = self.push(sample, pitch_ratio, preserve_formants, formant_ratio);
        }
    }

    pub(crate) fn reset(&mut self) {
        self.high_time = 0;
        self.splitter.reset();
        self.recombiner.reset();
        self.pre_emphasis.reset();
        self.de_emphasis.reset();
        self.analysis_history.fill(0.0);
        self.analysis_scratch.fill(0.0);
        self.analysis_cursor = 0;
        self.smoother.reset_to_initial();
        self.inverse_tract = self.initial_tract;
        self.warp_active = false;
        self.warped_tract = self.initial_tract;
        self.inverse.reset();
        self.synthesis.reset();
        self.f0.reset();
        self.gci.reset();
        self.latest_gci = None;
        self.separator.reset();
        self.low_band_mix = 0.0;
        self.cycle_low = 0.0;
        self.periodic_power = [0.0; 2];
        self.source_tone_phase = 0.0;
        self.source_tone = [0.0; 2];
        self.voicing = 0.0;
        self.clock = ContinuousPitchClock::new();
        self.clock_marks.fill(0.0);
        self.pending_low.clear();
        self.pending_high.clear();
        self.psola.reset();
        self.highband.reset();
        self.aligned.fill(AlignedSample {
            tract: self.initial_tract,
            dry: 0.0,
            aperiodic: 0.0,
            period: 0.0,
            pitch: 1.0,
            cycle_sample: 0.0,
            voicing: 0.0,
            gci_confidence: 0.0,
            transient: 0.0,
        });
        self.dry_delay.fill(0.0);
        self.dry_cursor = 0;
        self.wet_mix = 0.0;
        self.last_wet_controls = (1.0, 1.0);
        #[cfg(test)]
        {
            self.low_covered = false;
            self.last_synthesis = self.initial_tract.lpc;
            self.last_excitation = 0.0;
        }
    }
}

fn safe_ratio(ratio: f64) -> f64 {
    if ratio.is_finite() {
        ratio.clamp(0.5, 2.0)
    } else {
        1.0
    }
}

fn is_unity(ratio: f64) -> bool {
    (ratio - 1.0).abs() < UNITY_EPS
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{PI, TAU};

    const F0: f64 = 120.0;
    const FORMANTS: [(f64, f64); 3] = [(730.0, 80.0), (1090.0, 95.0), (2440.0, 130.0)];

    fn vowel(rate: u32, len: usize, f0: f64) -> Vec<f64> {
        let mut phase = 1.0;
        let mut history = [[0.0; 2]; 3];
        let poles = FORMANTS.map(|(frequency, bandwidth)| {
            let radius = (-PI * bandwidth / f64::from(rate)).exp();
            let angle = TAU * frequency / f64::from(rate);
            (2.0 * radius * angle.cos(), radius * radius)
        });
        let mut samples: Vec<_> = (0..len)
            .map(|_| {
                let mut sample = 0.0;
                if phase >= 1.0 {
                    phase -= 1.0;
                    sample = 1.0;
                }
                phase += f0 / f64::from(rate);
                for ((feedback, radius_squared), memory) in poles.into_iter().zip(&mut history) {
                    sample += feedback * memory[0] - radius_squared * memory[1];
                    *memory = [sample, memory[0]];
                }
                sample
            })
            .collect();
        let norm = 0.2 / samples.iter().map(|x| x.abs()).fold(0.0, f64::max);
        for sample in &mut samples {
            *sample *= norm;
        }
        samples
    }

    fn identity_signals(rate: u32) -> [Vec<f64>; 3] {
        let len = rate as usize / 5;
        let mut impulse = vec![0.0; len];
        // Exercise both polyphase branches. Keep the probes beyond LPC initialization.
        impulse[2400] = 0.5;
        impulse[4801] = -0.25;
        let mut seed = 17_u32;
        let noise = (0..len)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                0.2 * (f64::from(seed) / f64::from(u32::MAX) - 0.5)
            })
            .collect();
        [impulse, vowel(rate, len, F0), noise]
    }

    fn render(
        input: &[f64],
        rate: u32,
        config: AwSbLppsolaConfig,
        pitch: f64,
        preserve: bool,
        formant: f64,
    ) -> Vec<f64> {
        let mut dsp = AwSbLppsola::new(rate, config).unwrap();
        let mut output = vec![0.0; input.len()];
        dsp.process_block(input, &mut output, pitch, preserve, formant);
        output
    }

    fn delayed(input: &[f64], time: usize) -> f64 {
        time.checked_sub(LATENCY)
            .map_or(0.0, |source| input[source])
    }

    fn assert_same_bits(a: &[f64], b: &[f64]) {
        assert_eq!(a.len(), b.len());
        for (time, (&x, &y)) in a.iter().zip(b).enumerate() {
            assert_eq!(x.to_bits(), y.to_bits(), "sample {time}");
        }
    }

    #[test]
    fn unity_bypass_preserves_exact_bits_at_fixed_latency() {
        for rate in [44_100, 48_000] {
            let mut dsp = AwSbLppsola::new(rate, AwSbLppsolaConfig::default()).unwrap();
            assert_eq!(dsp.latency(), LATENCY);
            for mut signal in identity_signals(rate) {
                dsp.reset();
                signal[9] = -0.0;
                signal[10] = f64::from_bits(1);
                for (time, &sample) in signal.iter().enumerate() {
                    let output = dsp.push(sample, 1.0, true, 1.0);
                    assert_eq!(output.to_bits(), delayed(&signal, time).to_bits());
                }
            }
        }
    }

    #[test]
    fn wet_unity_reconstructs_vowel_noise_and_impulses() {
        let config = AwSbLppsolaConfig {
            enable_unity_bypass: false,
            ..AwSbLppsolaConfig::default()
        };
        for rate in [44_100, 48_000] {
            for signal in identity_signals(rate) {
                let output = render(&signal, rate, config, 1.0, true, 1.0);
                let (mut error, mut energy) = (0.0, 0.0);
                for (time, &sample) in output.iter().enumerate() {
                    let reference = delayed(&signal, time);
                    let delta = (reference - sample).abs();
                    assert!(delta < 1e-8, "{rate} Hz at {time}: {delta}");
                    error += delta * delta;
                    energy += reference * reference;
                }
                assert!(error / energy < 1e-14, "{rate} Hz: error power {error}");
            }
        }
    }

    fn semitones(value: f64) -> f64 {
        2.0_f64.powf(value / 12.0)
    }

    // Hann-windowed single-frequency measurement. No FFT or external estimator.
    fn power(signal: &[f64], rate: u32, frequency: f64) -> f64 {
        let omega = TAU * frequency / f64::from(rate);
        let mut real = 0.0;
        let mut imag = 0.0;
        for (i, &sample) in signal.iter().enumerate() {
            let t = i as f64;
            let (sin, cos) = (omega * t).sin_cos();
            let windowed = sample * (0.5 - 0.5 * (TAU * t / signal.len() as f64).cos());
            real += windowed * cos;
            imag += windowed * sin;
        }
        (real * real + imag * imag) / (signal.len() as f64).powi(2)
    }

    fn assert_fundamental(signal: &[f64], rate: u32, expected: f64) -> f64 {
        assert_fundamental_from(signal, rate, F0, expected)
    }

    fn assert_fundamental_from(signal: &[f64], rate: u32, dry_f0: f64, expected: f64) -> f64 {
        let min_lag = (f64::from(rate) / 1000.0).floor() as usize;
        let max_lag = (f64::from(rate) / 70.0).ceil() as usize;
        let correlations: Vec<_> = (min_lag - 1..=max_lag + 1)
            .map(|lag| {
                let (mut cross, mut a2, mut b2) = (0.0, 0.0, 0.0);
                for (&a, &b) in signal.iter().zip(&signal[lag..]) {
                    cross += a * b;
                    a2 += a * a;
                    b2 += b * b;
                }
                cross / (a2 * b2).sqrt()
            })
            .collect();
        let peaks: Vec<_> = correlations
            .windows(3)
            .enumerate()
            .filter(|(_, values)| values[1] > values[0] && values[1] >= values[2])
            .map(|(offset, values)| (offset + min_lag, values[1]))
            .collect();
        let best = peaks.iter().map(|&(_, score)| score).fold(0.0, f64::max);
        // Resolve period multiples in favor of the shortest comparably strong period.
        let (lag, score) = peaks
            .iter()
            .copied()
            .find(|&(_, score)| score >= best * 0.89)
            .expect("no periodicity peak in the voiced range");
        let measured = f64::from(rate) / lag as f64;
        assert!(
            (measured / expected - 1.0).abs() < 0.025 && score > 0.5,
            "{rate} Hz: measured {measured}, expected {expected}, correlation {score}"
        );
        if (expected - dry_f0).abs() > 1.0 {
            let dry_lag = (f64::from(rate) / dry_f0).round() as usize;
            // An octave-up dry-period peak is also a multiple of the target period.
            // Detect it by disambiguating the shorter-period peak above.
            if (expected / dry_f0 - 2.0).abs() > 0.01 {
                assert!(
                    score > correlations[dry_lag - min_lag + 1] + 0.03,
                    "{rate} Hz: dry period competes with {expected} Hz"
                );
            } else {
                let dry_only = [3.0, 5.0, 7.0, 9.0]
                    .map(|h| power(signal, rate, h * dry_f0))
                    .into_iter()
                    .sum::<f64>();
                let shared = [4.0, 6.0, 8.0, 10.0]
                    .map(|h| power(signal, rate, h * dry_f0))
                    .into_iter()
                    .sum::<f64>();
                assert!(
                    shared > dry_only,
                    "{rate} Hz: dry-only harmonic energy dominates"
                );
            }
        }
        measured
    }

    #[test]
    fn fundamental_measurement_rejects_dry_and_octave_dominance() {
        for rate in [44_100, 48_000] {
            let target = 170.0;
            for (primary, secondary) in [(F0, target), (2.0 * target, target)] {
                let signal: Vec<_> = (0..8192)
                    .map(|time| {
                        let phase = TAU * time as f64 / f64::from(rate);
                        (phase * primary).sin() + 0.07 * (phase * secondary).sin()
                    })
                    .collect();
                assert!(
                    std::panic::catch_unwind(|| assert_fundamental(&signal, rate, target)).is_err()
                );
            }
        }
    }

    fn tract_power(lpc: &LpcCoeffs, rate: f64, frequency: f64) -> f64 {
        let omega = TAU * frequency / rate;
        let mut real = 1.0;
        let mut imag = 0.0;
        for (k, &a) in lpc.a.iter().enumerate() {
            let (sin, cos) = (omega * (k + 1) as f64).sin_cos();
            real += a * cos;
            imag += a * sin;
        }
        let emphasis = 1.0 + 0.97_f64.powi(2) - 1.94 * omega.cos();
        1.0 / ((real * real + imag * imag) * emphasis)
    }

    fn measure_tract_peaks(mut power_at: impl FnMut(f64) -> f64) -> [f64; 3] {
        let spectrum: Vec<_> = (350..=4250)
            .step_by(5)
            .map(|f| power_at(f as f64))
            .collect();
        let mut peaks: Vec<_> = (20..spectrum.len() - 20)
            .filter_map(|i| {
                let center = spectrum[i];
                let shoulder = (spectrum[i - 20] * spectrum[i + 20]).sqrt();
                let f = (350 + 5 * i) as f64;
                if center > spectrum[i - 1] && center >= spectrum[i + 1] && center > 1.2 * shoulder
                {
                    Some((f, center * (f / 1000.0).powi(4)))
                } else {
                    None
                }
            })
            .collect();
        peaks.sort_unstable_by(|a, b| b.1.total_cmp(&a.1));
        assert!(
            peaks.len() >= 3,
            "only {} prominent tract peaks: {peaks:?}",
            peaks.len()
        );
        let mut result = [peaks[0].0, peaks[1].0, peaks[2].0];
        result.sort_by(f64::total_cmp);
        result
    }

    fn render_with_tract(
        input: &[f64],
        rate: u32,
        pitch: f64,
        preserve: bool,
        formant: f64,
    ) -> (Vec<f64>, Vec<f64>, [f64; 3]) {
        let mut tracts = Vec::new();
        let (output, excitation) =
            render_formant_probe(input, rate, pitch, preserve, formant, |tract| {
                tracts.push(tract);
            });
        let peaks = measure_tract_peaks(|frequency| {
            tracts
                .iter()
                .map(|a| tract_power(a, f64::from(rate) / 2.0, frequency))
                .sum()
        });
        (output, excitation, peaks)
    }

    fn render_formant_probe(
        input: &[f64],
        rate: u32,
        pitch: f64,
        preserve: bool,
        formant: f64,
        mut capture_tract: impl FnMut(LpcCoeffs),
    ) -> (Vec<f64>, Vec<f64>) {
        let config = AwSbLppsolaConfig {
            enable_unity_bypass: false,
            ..AwSbLppsolaConfig::default()
        };
        let mut dsp = AwSbLppsola::new(rate, config).unwrap();
        let mut excitation = Vec::new();
        let output = input
            .iter()
            .enumerate()
            .map(|(time, &sample)| {
                let output = dsp.push(sample, pitch, preserve, formant);
                if time % 2 == 1 {
                    excitation.push(dsp.last_excitation);
                }
                if time >= input.len() / 3 && time % 509 == 1 {
                    capture_tract(dsp.last_synthesis);
                }
                output
            })
            .collect();
        (output, excitation)
    }

    fn append_rendered_harmonics(
        spectrum: &mut Vec<(f64, f64)>,
        signal: &[f64],
        excitation: Option<&[f64]>,
        rate: u32,
        f0: f64,
    ) {
        let start = spectrum.len();
        for h in 1..=(4200.0 / f0) as usize {
            let frequency = h as f64 * f0;
            let output_power = signal
                .as_chunks::<4096>()
                .0
                .iter()
                .map(|frame| power(frame, rate, frequency))
                .sum::<f64>();
            let input_power = excitation.map_or((1000.0 / frequency).powi(4), |residual| {
                residual
                    .as_chunks::<2048>()
                    .0
                    .iter()
                    .map(|frame| power(frame, rate / 2, frequency))
                    .sum::<f64>()
            });
            spectrum.push((frequency, output_power / input_power.max(1e-16)));
        }
        let harmonics = &mut spectrum[start..];
        let maximum = harmonics.iter().map(|&(_, p)| p).fold(0.0, f64::max);
        for (_, power) in harmonics {
            *power /= maximum;
        }
    }

    fn rendered_formant_contrast(spectrum: &[(f64, f64)], peaks: [f64; 3]) -> [f64; 3] {
        let band = |center: f64, radius: f64, upper: bool| {
            let mut powers: Vec<_> = spectrum
                .iter()
                .filter(|(f, _)| (f - center).abs() <= radius)
                .map(|&(_, power)| power)
                .collect();
            assert!(!powers.is_empty(), "no rendered harmonics near {center} Hz");
            powers.sort_unstable_by(f64::total_cmp);
            if upper {
                powers[powers.len() - 1]
            } else {
                powers[powers.len() / 2]
            }
        };
        let valley12 = (peaks[0] + peaks[1]) * 0.5;
        let valley23 = (peaks[1] + peaks[2]) * 0.5;
        [
            band(peaks[0], 80.0, true) / band(valley12, 45.0, false),
            band(peaks[1], 80.0, true) / band(valley12, 45.0, false),
            band(peaks[2], 100.0, true) / band(valley23, 65.0, false),
        ]
    }

    fn assert_rendered_formants(
        signal: &[f64],
        rate: u32,
        measured_f0: f64,
        excitation: &[f64],
        pitch: f64,
        formant: f64,
        peaks: [f64; 3],
    ) {
        let mut spectrum = Vec::new();
        append_rendered_harmonics(&mut spectrum, signal, Some(excitation), rate, measured_f0);
        // Complementary pitch grids put actual rendered harmonics on either side
        // of the formants and valleys, including when the main grid is 240 Hz.
        for f0 in [103.0, 110.0, 116.0, 126.0, 132.0, 137.0] {
            let input = vowel(rate, rate as usize / 3, f0);
            let (output, excitation) =
                render_formant_probe(&input, rate, pitch, true, formant, |_| {});
            let steady = &output[rate as usize / 9..];
            let f0 = assert_fundamental_from(steady, rate, f0, f0 * pitch);
            append_rendered_harmonics(
                &mut spectrum,
                steady,
                Some(&excitation[rate as usize / 18..]),
                rate,
                f0,
            );
        }
        let contrast = rendered_formant_contrast(&spectrum, peaks);
        assert!(
            contrast.into_iter().all(|value| value > 1.2),
            "{rate} Hz, pitch {pitch}, formant {formant}, peaks {peaks:?}, contrasts {contrast:?}"
        );
    }

    #[test]
    fn rendered_formant_contrast_rejects_missing_f2() {
        let rate = 48_000;
        let peaks = [720.0, 1080.0, 2440.0];
        for include_f2 in [true, false] {
            let mut spectrum = Vec::new();
            for f0 in [80.0, 85.0, 90.0, 95.0, 100.0] {
                let output: Vec<_> = (0..8192)
                    .map(|i| {
                        let time = f64::from(i) / f64::from(rate);
                        (1..=(4200.0 / f0) as usize)
                            .map(|h| {
                                let f = h as f64 * f0;
                                let response = peaks
                                    .into_iter()
                                    .enumerate()
                                    .filter(|&(i, _)| include_f2 || i != 1)
                                    .map(|(_, peak)| (-0.5 * ((f - peak) / 65.0).powi(2)).exp())
                                    .sum::<f64>();
                                (0.05 + response) * (1000.0 / f).powi(2) * (TAU * f * time).cos()
                            })
                            .sum::<f64>()
                    })
                    .collect();
                append_rendered_harmonics(&mut spectrum, &output, None, rate, f0);
            }
            let contrast = rendered_formant_contrast(&spectrum, peaks);
            assert!(contrast[0] > 1.2 && contrast[2] > 1.2, "{contrast:?}");
            assert_eq!(contrast[1] > 1.2, include_f2, "{contrast:?}");
        }
    }

    #[test]
    fn dense_formant_measurement_resolves_known_poles() {
        for rate in [22_050.0, 24_000.0] {
            let peaks = measure_tract_peaks(|frequency| {
                let omega = TAU * frequency / rate;
                let (_, cos) = omega.sin_cos();
                let cos2 = (2.0 * omega).cos();
                FORMANTS
                    .into_iter()
                    .map(|(f, bandwidth)| {
                        let radius = (-PI * bandwidth / rate).exp();
                        let feedback = 2.0 * radius * (TAU * f / rate).cos();
                        let r2 = radius * radius;
                        1.0 / (1.0 + feedback * feedback + r2 * r2
                            - 2.0 * feedback * (1.0 + r2) * cos
                            + 2.0 * r2 * cos2)
                    })
                    .product()
            });
            for (peak, (f, _)) in peaks.into_iter().zip(FORMANTS) {
                assert!((peak - f).abs() < 30.0, "{rate} Hz: {peak}/{f}");
            }
        }
    }

    fn assert_formants(reference: [f64; 3], measured: [f64; 3], f0: f64, ratio: f64) {
        for (unity, actual) in reference.into_iter().zip(measured) {
            let expected = unity * ratio;
            let tolerance = 0.65 * f0 + 0.5 * F0 + 0.035 * expected;
            assert!((actual - expected).abs() < tolerance, "{actual}/{expected}");
            let displacement = (expected - unity).abs();
            assert!(
                (actual - expected).abs() <= 0.55 * displacement,
                "unity {unity}, measured {actual}, expected {expected}"
            );
        }
    }

    #[test]
    fn shifts_vowel_pitch_while_preserving_three_formants() {
        for rate in [44_100, 48_000] {
            let input = vowel(rate, rate as usize / 2, F0);
            let start = rate as usize / 8;
            let (unity, unity_excitation, reference) =
                render_with_tract(&input, rate, 1.0, true, 1.0);
            for (peak, (nominal, _)) in reference.into_iter().zip(FORMANTS) {
                assert!((peak - nominal).abs() < 70.0, "{rate} Hz: {peak}/{nominal}");
            }
            let unity_f0 = assert_fundamental(&unity[start..], rate, F0);
            assert_rendered_formants(
                &unity[start..],
                rate,
                unity_f0,
                &unity_excitation[start / 2..],
                1.0,
                1.0,
                reference,
            );
            for shift in [-6.0, -3.0, 3.0, 6.0, 12.0] {
                let pitch = semitones(shift);
                let (output, excitation, peaks) = render_with_tract(&input, rate, pitch, true, 1.0);
                let steady = &output[start..];
                let measured_f0 = assert_fundamental(steady, rate, F0 * pitch);
                assert_eq!(peaks, reference, "{rate} Hz: {shift} st");
                assert_rendered_formants(
                    steady,
                    rate,
                    measured_f0,
                    &excitation[start / 2..],
                    pitch,
                    1.0,
                    peaks,
                );
            }
        }
    }

    #[test]
    fn formants_can_shift_independently_or_follow_pitch() {
        for rate in [44_100, 48_000] {
            let input = vowel(rate, rate as usize / 2, F0);
            let start = rate as usize / 8;
            let (unity, unity_excitation, reference) =
                render_with_tract(&input, rate, 1.0, true, 1.0);
            let unity_f0 = assert_fundamental(&unity[start..], rate, F0);
            assert_rendered_formants(
                &unity[start..],
                rate,
                unity_f0,
                &unity_excitation[start / 2..],
                1.0,
                1.0,
                reference,
            );
            for shift in [-4.0, 4.0] {
                let formant = semitones(shift);
                let (output, excitation, peaks) =
                    render_with_tract(&input, rate, 1.0, true, formant);
                let steady = &output[start..];
                let measured_f0 = assert_fundamental(steady, rate, F0);
                assert_formants(reference, peaks, F0, formant);
                assert_rendered_formants(
                    steady,
                    rate,
                    measured_f0,
                    &excitation[start / 2..],
                    1.0,
                    formant,
                    peaks,
                );
            }
            let pitch = semitones(4.0);
            let (output, excitation, peaks) = render_with_tract(&input, rate, pitch, false, 0.5);
            let steady = &output[start..];
            let measured_f0 = assert_fundamental(steady, rate, F0 * pitch);
            assert_formants(reference, peaks, F0, pitch);
            assert_rendered_formants(
                steady,
                rate,
                measured_f0,
                &excitation[start / 2..],
                pitch,
                pitch,
                peaks,
            );
            let (preserved, _, _) = render_with_tract(&input, rate, pitch, true, pitch);
            assert_same_bits(&output, &preserved);
        }
    }

    #[test]
    fn block_partitions_reset_and_nonfinite_input_have_deterministic_results() {
        let rate = 48_000;
        let config = AwSbLppsolaConfig::default();
        let mut input = vowel(rate, 6001, F0);
        let mut poisoned = input.clone();
        for (time, bad) in [
            (124, f64::NAN),
            (308, f64::INFINITY),
            (4321, f64::NEG_INFINITY),
        ] {
            input[time] = 0.0;
            poisoned[time] = bad;
        }
        let mut dsp = AwSbLppsola::new(rate, config).unwrap();
        for pitch in [1.0, semitones(6.0)] {
            let expected = render(&input, rate, config, pitch, true, 1.0);
            for size in [1, 7, 127, 512] {
                dsp.reset();
                let mut output = vec![0.0; input.len()];
                for (chunk, out) in poisoned.chunks(size).zip(output.chunks_mut(size)) {
                    dsp.process_block(chunk, out, pitch, true, 1.0);
                }
                assert_same_bits(&output, &expected);
                assert!(output.iter().all(|x| x.is_finite()));
            }
        }
        for i in 0..9600 {
            let sample = dsp.push(0.0, 1.5, true, 1.0);
            assert!(sample.is_finite());
            if i > 8000 {
                assert!(sample.abs() < 1e-9);
            }
        }
    }

    #[test]
    fn changing_formants_through_unity_pitch_preserves_voiced_clock_phase() {
        for rate in [44_100, 48_000] {
            let input = vowel(rate, 16_384, F0);
            let mut dsp = AwSbLppsola::new(rate, AwSbLppsolaConfig::default()).unwrap();
            let mut previous = 0.0;
            for (i, &sample) in input.iter().enumerate() {
                let (pitch, formant) = match i {
                    0..8192 => (semitones(3.0), semitones(2.0)),
                    8192..10_240 => (1.0, semitones(-2.0)),
                    _ => (semitones(-3.0), semitones(3.0)),
                };
                let phase_before = dsp.clock.phase();
                let output = dsp.push(sample, pitch, true, formant);
                if i >= 8_000 {
                    let f0 = dsp.f0.latest();
                    assert!(f0.voiced, "{rate} Hz at {i}");
                    let expected_step = if i % 2 == 1 {
                        pitch / f0.period_low
                    } else {
                        0.0
                    };
                    let error = (dsp.clock.phase() - phase_before - expected_step + 0.5)
                        .rem_euclid(1.0)
                        - 0.5;
                    assert!(error.abs() < 1e-12, "{rate} Hz at {i}: {error} cycles");
                    assert!((output - previous).abs() < 0.15, "{rate} Hz at {i}");
                }
                previous = output;
            }
        }
    }

    #[test]
    fn parameters_are_validated_and_active_bypass_transitions_settle() {
        let config = AwSbLppsolaConfig::default();
        for rate in [0, 22_050, 44_099, 96_000] {
            assert!(AwSbLppsola::new(rate, config).is_err());
        }
        let input = vowel(48_000, 6001, F0);
        let mut dsp = AwSbLppsola::new(48_000, config).unwrap();
        for (time, &sample) in input.iter().enumerate() {
            let pitch = if time < 3500 { 200.0 } else { f64::NAN };
            let out = dsp.push(sample, pitch, true, f64::INFINITY);
            assert!(out.is_finite());
            if time >= 3600 {
                assert_eq!(out.to_bits(), delayed(&input, time).to_bits());
            }
        }
        for (pitch, formant, expected_pitch, expected_formant) in [
            (0.0, 100.0, 0.5, 2.0),
            (200.0, -100.0, 2.0, 0.5),
            (f64::NAN, f64::NEG_INFINITY, 1.0, 1.0),
        ] {
            let actual = render(&input, 48_000, config, pitch, true, formant);
            let expected = render(
                &input,
                48_000,
                config,
                expected_pitch,
                true,
                expected_formant,
            );
            assert_same_bits(&actual, &expected);
        }
    }

    #[test]
    #[should_panic(expected = "assertion `left == right` failed")]
    fn block_lengths_must_match() {
        let mut dsp = AwSbLppsola::new(48_000, AwSbLppsolaConfig::default()).unwrap();
        dsp.process_block(&[0.0], &mut [], 1.0, true, 1.0);
    }

    fn steady_low_coverage(rate: u32, f0: f64, shift: f64, window_mode: WindowMode) -> usize {
        let config = AwSbLppsolaConfig {
            window_mode,
            synthesis_mode: SynthesisMode::WindowedPsola,
            enable_highband_processing: false,
            ..AwSbLppsolaConfig::default()
        };
        let mut dsp = AwSbLppsola::new(rate, config).unwrap();
        let input = vowel(rate, rate as usize, f0);
        let mut fallback = 0;
        for (time, &sample) in input.iter().enumerate() {
            let out = dsp.push(sample, semitones(shift), true, 1.0);
            assert!(out.is_finite());
            if time >= input.len() / 2 && time % 2 == 1 {
                fallback += usize::from(!dsp.low_covered);
                if f0 == 70.0 && window_mode == WindowMode::SymmetricHann {
                    assert!((out - delayed(&input, time)).abs() < 1e-8);
                }
            }
        }
        fallback
    }

    #[test]
    fn scheduler_has_no_steady_state_low_fallback_within_budget() {
        for rate in [44_100, 48_000] {
            // A full-period symmetric flank must fit the half-rate delay.
            let symmetric_f0 = if rate == 44_100 { 120.0 } else { 125.0 };
            for (f0, shift, mode) in [
                (70.0, 12.0, WindowMode::AdaptiveAsymmetric),
                (75.0, 12.0, WindowMode::AdaptiveAsymmetric),
                (symmetric_f0, 6.0, WindowMode::SymmetricHann),
            ] {
                assert_eq!(
                    steady_low_coverage(rate, f0, shift, mode),
                    0,
                    "{rate}/{f0}/{mode:?}"
                );
            }
        }
    }

    #[test]
    fn infeasible_symmetric_support_uses_aligned_dry() {
        for rate in [44_100, 48_000] {
            assert_eq!(
                steady_low_coverage(rate, 70.0, 12.0, WindowMode::SymmetricHann),
                rate as usize / 4,
            );
        }
    }

    #[test]
    fn highband_queue_waits_for_readiness_or_deadline_and_masks_future_taps() {
        for event in [600_u64, 601] {
            for pitch in [2.0, semitones(-6.0)] {
                let run = |sentinel: bool| {
                    let mut dsp = AwSbLppsola::new(48_000, AwSbLppsolaConfig::default()).unwrap();
                    let source = (event as f64 + 22.0) / 2.0;
                    // At this period the upshift becomes resident before its deadline,
                    // while the wider downshift flank reaches its deadline first.
                    let period = 135.0;
                    let out = source + FIXED_DELAY_LOW as f64;
                    let slot = source.round() as usize & ALIGN_MASK;
                    dsp.aligned[slot].voicing = 1.0;
                    dsp.aligned[slot].gci_confidence = 1.0;
                    dsp.high_time = event + 46;
                    dsp.queue_highband(SynthesisMark {
                        target_time: source,
                        source_time: source + 0.125,
                        output_time: out,
                        source_period: period,
                        synthesis_period: period / pitch,
                        pitch_ratio: pitch,
                    });
                    let pulse = dsp.pending_high.front().unwrap();
                    let ready = pulse.ready;
                    let deadline = pulse.deadline;
                    let flush = ready.min(deadline);
                    let center = event + LATENCY as u64;
                    assert_eq!(pulse.mark.output_time_high, center as f64);
                    assert_eq!(ready < deadline, pitch > 1.0);
                    for high_time in 0..=flush + 1 {
                        let signal = (TAU * high_time as f64 / (2.0 * period)).cos();
                        dsp.highband.push_input(
                            high_time,
                            if sentinel && high_time > flush {
                                5000.0
                            } else {
                                signal
                            },
                        );
                    }
                    dsp.high_time = flush - 1;
                    dsp.flush_highband();
                    assert_eq!(dsp.pending_high.len(), 1);
                    assert_eq!(dsp.highband.ola_state_at(center), (None, 0.0));
                    // Finalize the previous slot before the real queue dispatch.
                    dsp.highband.pop_output(flush - 1, pitch);
                    dsp.high_time = flush;
                    dsp.flush_highband();
                    assert!(dsp.pending_high.is_empty());
                    let (tag, weight) = dsp.highband.ola_state_at(center);
                    assert_eq!(tag, Some(center));
                    assert!(weight > 0.9);
                    assert_eq!(dsp.highband.ola_state_at(flush - 1), (None, 0.0));
                    assert!(dsp.highband.ola_state_at(center - 1).1 > 0.9);
                    (flush..(center + 201).min(flush + FIXED_DELAY_HIGH as u64 + 1))
                        .map(|time| dsp.highband.pop_output(time, pitch))
                        .collect::<Vec<_>>()
                };
                assert_same_bits(&run(false), &run(true));
            }
        }
    }

    #[test]
    fn low_bridge_extends_coverage_without_a_highband_pulse() {
        let config = AwSbLppsolaConfig {
            synthesis_mode: SynthesisMode::WindowedPsola,
            ..AwSbLppsolaConfig::default()
        };
        let mut dsp = AwSbLppsola::new(48_000, config).unwrap();
        let pitch = semitones(-6.0);
        let period = 100.0;
        // Fix the grain center relative to the output cursor at tick 399.
        let source = 460.0 - FIXED_DELAY_LOW as f64;
        let original = |time: u64| 0.05 * (TAU * time as f64 / (period * 2.0)).sin();
        for time in 0..400_u64 {
            dsp.psola.push_periodic_sample(time, original(2 * time));
            dsp.psola.pop_output(time);
            dsp.aligned[time as usize].voicing = 1.0;
            dsp.aligned[time as usize].gci_confidence = 1.0;
        }
        for high_time in 0..800 {
            dsp.highband.push_input(high_time, original(high_time));
            dsp.highband.pop_output(high_time, pitch);
        }
        dsp.high_time = 799;
        dsp.psola.push_source_mark(SourcePulseMark {
            time: source,
            period_prev: period,
            period_next: period,
            confidence: 1.0,
            localization: 0.5,
        });
        let primary = dsp.psola.schedule_at(source, pitch, 399).unwrap();
        dsp.queue_highband(primary);
        dsp.flush_highband();
        assert!(dsp.pending_high.is_empty());
        let mut bridge_only = false;
        for time in 800..1550 {
            dsp.high_time = time;
            dsp.highband.push_input(time, original(time));
            if time % 2 == 1 {
                dsp.process_low(0.0, pitch, 1.0);
                if dsp.psola.bridge_count() > 0
                    && dsp.low_covered
                    && time as f64
                        > 2.0 * primary.output_time + HIGH_ALIGNMENT_OFFSET + 0.6 * period
                {
                    bridge_only = true;
                    assert!(dsp.pending_high.is_empty());
                    assert_eq!(dsp.highband.ola_state_at(time), (None, 0.0));
                    let high = dsp.highband.pop_output(time, pitch);
                    assert_eq!(
                        high.to_bits(),
                        original(time - FIXED_DELAY_HIGH as u64).to_bits()
                    );
                    break;
                }
            }
            dsp.highband.pop_output(time, pitch);
        }
        assert!(bridge_only);
    }

    #[test]
    fn highband_wet_is_observable_and_respects_both_input_phases() {
        let rate = 48_000;
        let harmonic = 14_280.0;
        let pitch = semitones(6.0);
        let mut input = vowel(rate, 12_000, F0);
        for (time, sample) in input.iter_mut().enumerate() {
            *sample += 0.035 * (TAU * harmonic * time as f64 / f64::from(rate)).sin();
        }
        let config = AwSbLppsolaConfig::default();
        let high_dry = AwSbLppsolaConfig {
            enable_highband_processing: false,
            ..config
        };
        let wet = render(&input, rate, config, pitch, true, 1.0);
        let dry = render(&input, rate, high_dry, pitch, true, 1.0);
        let steady = 6000;
        let difference: Vec<_> = wet[steady..]
            .iter()
            .zip(&dry[steady..])
            .map(|(w, d)| w - d)
            .collect();
        let shifted_f0 = F0 * pitch;
        let index = (harmonic / shifted_f0).round();
        let shifted_energy = [-1.0, 0.0, 1.0]
            .map(|offset| power(&difference, rate, (index + offset) * shifted_f0))
            .into_iter()
            .sum::<f64>();
        assert!(shifted_energy > 1e-9, "no shifted high-band energy");
        for event in [8192, 8193] {
            let mut with_sentinel = input.clone();
            with_sentinel[event] += 0.6;
            let changed = render(&with_sentinel, rate, config, pitch, true, 1.0);
            assert_same_bits(&wet[..event], &changed[..event]);
            assert!(changed[event..]
                .iter()
                .zip(&wet[event..])
                .any(|(a, b)| { (a - b).abs() > 1e-4 }));

            // The corresponding complementary source and recombined output coordinates
            // preserve parity, even when the low event is midway between low-rate ticks.
            let low_source = (event as f64 + 22.0) / 2.0;
            assert_eq!(
                HighBandProcessor::low_to_high_time(low_source, HIGH_ALIGNMENT_OFFSET),
                event as f64 + 46.0
            );
            assert_eq!(
                HighBandProcessor::low_to_high_time(
                    low_source + FIXED_DELAY_LOW as f64,
                    HIGH_ALIGNMENT_OFFSET,
                ),
                event as f64 + LATENCY as f64
            );
        }
    }

    #[test]
    fn changing_pitch_and_formant_are_independent_of_block_partitions() {
        let rate = 44_100;
        let input = vowel(rate, 10_003, F0);
        let config = AwSbLppsolaConfig::default();
        let ratios = [(1.0, 1.0), (1.4, 1.25), (0.75, 0.8), (1.0, 1.0)];
        let process = |block: usize| {
            let mut dsp = AwSbLppsola::new(rate, config).unwrap();
            let mut output = vec![0.0; input.len()];
            for (segment, (source, destination)) in
                input.chunks(2501).zip(output.chunks_mut(2501)).enumerate()
            {
                let (pitch, formant) = ratios[segment];
                for (chunk, out) in source.chunks(block).zip(destination.chunks_mut(block)) {
                    dsp.process_block(chunk, out, pitch, true, formant);
                }
            }
            output
        };
        let expected = process(input.len());
        for block in [1, 7, 64, 512] {
            assert_same_bits(&expected, &process(block));
        }
    }

    #[test]
    fn bypass_crossfade_bounds_native_discontinuity_and_recovers_dry_bits() {
        let rate = 48_000;
        let input = vowel(rate, 10_000, F0);
        let config = AwSbLppsolaConfig::default();
        let fade = (0.002 * f64::from(rate)).ceil() as usize;
        for (pitch, formant) in [(1.25, 1.0), (1.0, 1.26)] {
            let wet = render(&input, rate, config, pitch, true, formant);
            let gap = |time| (wet[time] - delayed(&input, time)).abs();
            let event = (6500..7500)
                .max_by(|&a, &b| gap(a).total_cmp(&gap(b)))
                .unwrap();
            assert!(gap(event) > 0.005, "fixture must expose a click");
            let run = |abrupt: bool| {
                let mut dsp = AwSbLppsola::new(rate, config).unwrap();
                if abrupt {
                    dsp.bypass_step = 1.0;
                }
                let mut previous = 0.0;
                let mut transition_error = 0.0;
                for (time, &sample) in input.iter().enumerate() {
                    let out = if time < event {
                        dsp.push(sample, pitch, true, formant)
                    } else {
                        dsp.push(sample, 1.0, true, 1.0)
                    };
                    if time == event {
                        let native_step = wet[time] - wet[time - 1];
                        transition_error = ((out - previous) - native_step).abs();
                    }
                    if time > event + fade {
                        assert_eq!(out.to_bits(), delayed(&input, time).to_bits());
                    }
                    previous = out;
                }
                transition_error
            };
            let limit = 0.025 * gap(event);
            assert!(run(false) < limit);
            assert!(run(true) > limit);
        }
    }

    #[cfg(not(feature = "cpal-backend"))]
    mod allocation {
        use super::*;
        use crate::dsp::test_alloc::COUNT;

        #[test]
        fn push_and_process_block_do_not_allocate() {
            let rate = 48_000;
            let mut dsp = AwSbLppsola::new(rate, AwSbLppsolaConfig::default()).unwrap();
            let input = vowel(rate, 12_000, F0);
            let mut output = vec![0.0; input.len()];
            COUNT.with(|count| count.set(Some(0)));
            for (i, (chunk, out)) in input.chunks(127).zip(output.chunks_mut(127)).enumerate() {
                let (pitch, formant) =
                    [(1.0, 1.0), (1.4, 1.0), (1.0, 1.26), (0.75, 0.8)][(i / 16) % 4];
                dsp.process_block(chunk, out, pitch, true, formant);
            }
            let allocations = COUNT.with(|count| count.replace(None));
            assert_eq!(allocations, Some(0));
            assert!(output.iter().all(|sample| sample.is_finite()));
        }
    }

    #[test]
    fn synthesis_modes_realize_distinct_pulse_and_window_contributions() {
        let mut blends = [0.0; 3];
        for (i, synthesis_mode) in [
            SynthesisMode::WindowedPsola,
            SynthesisMode::LocalizedPulseRelocation,
            SynthesisMode::AdaptiveHybrid,
        ]
        .into_iter()
        .enumerate()
        {
            let config = AwSbLppsolaConfig {
                synthesis_mode,
                ..Default::default()
            };
            let mut dsp = AwSbLppsola::new(48_000, config).unwrap();
            // A diffuse, fully resident source and ample left budget make both paths viable.
            let period = 100.0;
            for time in 0..=350 {
                let sample = 0.1 * (TAU * time as f64 / period).cos();
                dsp.psola.push_periodic_sample(time, sample);
                dsp.psola.pop_output(time);
            }
            dsp.psola.push_source_mark(SourcePulseMark {
                time: 250.0,
                period_prev: period,
                period_next: period,
                confidence: 0.85,
                localization: 0.5,
            });
            let pitch = semitones(6.0);
            dsp.latest_gci = Some((250.0, 0.85));
            dsp.high_time = 703;
            dsp.schedule(
                351,
                pitch,
                F0Estimate {
                    period_low: period,
                    f0_hz: 240.0,
                    voicing_confidence: 1.0,
                    period_rate: 0.0,
                    voiced: true,
                },
                0.85,
            );
            assert_eq!(dsp.pending_high.len(), 1, "{synthesis_mode:?}");
            blends[i] = dsp.psola.realized_pulse_blend();
        }
        assert_eq!(blends[0], 0.0);
        assert_eq!(blends[1], 1.0);
        assert!((0.01..0.99).contains(&blends[2]), "{blends:?}");
    }

    #[test]
    fn low_band_mix_smooths_voicing_changes_per_sample_and_resets() {
        let rate = 48_000;
        let mut dsp = AwSbLppsola::new(rate, AwSbLppsolaConfig::default()).unwrap();
        let voiced_len = 12_000;
        let mut input = vowel(rate, voiced_len, F0);
        input.resize(2 * voiced_len, 0.0);
        let mut peak_mix = 0.0_f64;
        for (time, sample) in input.into_iter().enumerate() {
            let before = dsp.low_band_mix;
            dsp.push(sample, 1.5, true, 1.0);
            let change = dsp.low_band_mix - before;
            assert!(
                change.abs() <= dsp.low_band_mix_step + 1e-12,
                "routing coefficient stepped by {change} at {time}"
            );
            peak_mix = peak_mix.max(dsp.low_band_mix);
        }
        assert!(peak_mix > 0.99);
        assert_eq!(dsp.low_band_mix, 0.0);
        dsp.reset();
        assert_eq!(dsp.low_band_mix, 0.0);
    }

    #[test]
    fn strong_aligned_transient_uses_dry_excitation_during_voiced_synthesis() {
        let burst_time = 6_000;
        let mut input = vowel(24_000, burst_time + FIXED_DELAY_LOW + 1, F0);
        input[burst_time] = 1.0;
        let config = AwSbLppsolaConfig {
            enable_highband_processing: false,
            synthesis_mode: SynthesisMode::WindowedPsola,
            ..AwSbLppsolaConfig::default()
        };
        let mut dsp = AwSbLppsola::new(48_000, config).unwrap();
        // Drive the low-rate path directly so the burst's input timestamp is exact.
        for (time, sample) in input.into_iter().enumerate() {
            dsp.high_time = 2 * time as u64 + 1;
            dsp.process_low(sample, 1.5, 1.0);
            if time == burst_time - 1 {
                assert!(dsp.low_band_mix > 0.99);
                assert!(dsp.low_covered);
            }
        }
        let aligned = dsp.aligned[burst_time & ALIGN_MASK];
        assert_eq!(aligned.transient, 1.0);
        assert!(aligned.voicing > 0.99);
        assert_eq!(dsp.last_excitation.to_bits(), aligned.dry.to_bits());
        assert!(!dsp.low_covered);
    }

    #[test]
    fn separation_retains_aligned_breathy_noise_in_the_residual() {
        let rate = 48_000;
        let mut seed = 17_u32;
        let mut band = 0.0;
        let mut input = vowel(rate, 18_000, F0);
        for sample in &mut input {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let white = f64::from(seed) / f64::from(u32::MAX) - 0.5;
            band = 0.65 * band + 0.35 * white;
            *sample += 0.02 * (white - band);
        }
        let measure = |enable_periodic_separation| {
            let config = AwSbLppsolaConfig {
                enable_periodic_separation,
                enable_highband_processing: false,
                ..Default::default()
            };
            let mut dsp = AwSbLppsola::new(rate, config).unwrap();
            let mut aligned_noise = 0.0;
            let mut residual_power = 0.0;
            for (time, &sample) in input.iter().enumerate() {
                assert!(dsp.push(sample, 1.5, true, 1.0).is_finite());
                if time >= 9000 && time % 2 == 1 && dsp.low_covered {
                    let sample = dsp.aligned[(time / 2 - FIXED_DELAY_LOW) & ALIGN_MASK];
                    aligned_noise += sample.aperiodic * sample.aperiodic;
                    residual_power += sample.dry * sample.dry;
                }
            }
            assert!(residual_power > 0.0);
            aligned_noise / residual_power
        };
        assert!(measure(true) > 0.1);
        assert_eq!(measure(false), 0.0);
    }

    #[test]
    fn weighted_lpc_changes_high_f0_tract_envelope() {
        let rate = 48_000;
        let input = vowel(rate, 18_000, 420.0);
        let measure = |lpc_method| {
            let config = AwSbLppsolaConfig {
                lpc_method,
                ..Default::default()
            };
            let mut dsp = AwSbLppsola::new(rate, config).unwrap();
            let mut peaks = [0.0; 3];
            let mut count = 0;
            let mut weighted_passes = 0;
            for (time, &sample) in input.iter().enumerate() {
                dsp.push(sample, 1.0, true, 1.0);
                if time >= 9000 && time % 509 == 1 {
                    weighted_passes += usize::from(dsp.analyzer.last_weighted_pass_used());
                    count += 1;
                    for ((lo, hi), sum) in [(550, 920), (940, 1350), (2150, 2750)]
                        .into_iter()
                        .zip(&mut peaks)
                    {
                        let peak = (lo..=hi)
                            .step_by(5)
                            .max_by(|&a, &b| {
                                tract_power(&dsp.last_synthesis, 24_000.0, f64::from(a)).total_cmp(
                                    &tract_power(&dsp.last_synthesis, 24_000.0, f64::from(b)),
                                )
                            })
                            .unwrap();
                        *sum += f64::from(peak);
                    }
                }
            }
            (peaks.map(|peak| peak / f64::from(count)), weighted_passes)
        };
        let (weighted, passes) = measure(LpcMethod::Weighted);
        let (baseline, control) = measure(LpcMethod::Autocorrelation);
        assert!(passes >= 5);
        assert_eq!(control, 0);
        let error = |peaks: [f64; 3]| {
            peaks
                .into_iter()
                .zip(FORMANTS)
                .map(|(actual, (f, _))| (actual - f).abs())
                .sum::<f64>()
        };
        assert!(
            error(weighted) < error(baseline),
            "{weighted:?} vs {baseline:?}"
        );
    }
}
