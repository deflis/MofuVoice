//! Audio-API-independent mono DSP. Backends own buffer layout and callback lifetime.
use crate::{
    dsp::Sample,
    gate::{GateSettings, NoiseGate},
    level::{AutoLevel, LevelSettings},
    mute::{Mute, MuteFader},
    pitch::{PitchSettings, PitchShifter},
};
use std::{error::Error, sync::Arc};

/// Hard ceiling for a single DSP callback block. Backends must reject larger periods
/// before starting streams so process paths never assert on the working buffer.
pub const MAX_DSP_FRAMES: usize = 8192;

#[derive(Clone, Debug, PartialEq)]
pub struct DspSettings {
    pub input_eq: crate::eq::EqSettings,
    pub pre_conversion_eq: crate::eq::EqSettings,
    pub voice_enabled: bool,
    pub compressor: crate::compressor::CompressorSettings,
    pub limiter: crate::limiter::LimiterSettings,
    pub dereverb: crate::dereverb::DereverbSettings,
    pub reverb: crate::reverb::ReverbSettings,
    pub eq: crate::eq::EqSettings,
    pub rumble_filter: bool,
    pub deesser: bool,
    pub deesser_parameters: crate::deesser::DeEsserParameters,
    pub pitch: PitchSettings,
    pub gate: GateSettings,
    pub level: LevelSettings,
}

impl From<&crate::cli::Options> for DspSettings {
    fn from(options: &crate::cli::Options) -> Self {
        Self {
            input_eq: options.input_eq.clone(),
            pre_conversion_eq: options.pre_conversion_eq.clone(),
            voice_enabled: options.voice_enabled,
            compressor: options.compressor,
            limiter: options.limiter,
            dereverb: options.dereverb,
            reverb: options.reverb,
            eq: options.eq.clone(),
            rumble_filter: options.rumble_filter,
            deesser: options.deesser,
            deesser_parameters: options.deesser_parameters,
            pitch: options.pitch,
            gate: GateSettings {
                enabled: options.gate,
                threshold: options.gate_threshold,
                attack_ms: options.gate_attack_ms,
                release_ms: options.gate_release_ms,
            },
            level: options.level,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterStage {
    InputEq,
    Limiter,
    NoiseGate,
    Dereverb,
    Deesser,
    Compressor,
    PreConversionEq,
    Voice,
    PostConversionEq,
    Level,
    Reverb,
}
impl FilterStage {
    pub fn id(self) -> &'static str {
        match self {
            Self::Compressor => "compressor",
            Self::InputEq => "inputEq",
            Self::Limiter => "limiter",
            Self::NoiseGate => "noiseGate",
            Self::Dereverb => "dereverb",
            Self::PreConversionEq => "preConversionEq",
            Self::Deesser => "deesser",
            Self::Voice => "voice",
            Self::PostConversionEq => "postConversionEq",
            Self::Level => "level",
            Self::Reverb => "reverb",
        }
    }
}
/// The execution loop and GUI both consume this read-only definition. Level includes
/// automatic gain, compression and the legacy shared peak guard in that order.
pub const FILTER_STAGES: [FilterStage; 11] = [
    FilterStage::InputEq,
    FilterStage::Limiter,
    FilterStage::NoiseGate,
    FilterStage::Dereverb,
    FilterStage::Deesser,
    FilterStage::Compressor,
    FilterStage::PreConversionEq,
    FilterStage::Voice,
    FilterStage::PostConversionEq,
    FilterStage::Level,
    FilterStage::Reverb,
];

pub struct DspChain {
    working: Vec<f64>,
    input_eq: crate::eq::Equalizer,
    pre_conversion_eq: crate::eq::Equalizer,
    voice_enabled: bool,
    compressor: crate::compressor::Compressor,
    limiter: crate::limiter::Limiter,
    dereverb: crate::dereverb::Dereverb,
    reverb: crate::reverb::Reverb,
    eq: crate::eq::Equalizer,
    pub(crate) rumble: crate::rumble::RumbleFilter,
    pub(crate) pitch: PitchShifter,
    pub(crate) gate: NoiseGate,
    pub(crate) level: AutoLevel,
    pub(crate) deesser: crate::deesser::DeEsser,
}

impl DspChain {
    pub fn new(settings: DspSettings) -> Result<Self, Box<dyn Error>> {
        Self::with_sample_rate(settings, crate::RATE)
    }
    pub fn with_sample_rate(settings: DspSettings, rate: u32) -> Result<Self, Box<dyn Error>> {
        crate::validate_sample_rate(rate)?;
        Ok(Self {
            working: vec![0.0; MAX_DSP_FRAMES],
            input_eq: settings.input_eq.build_with_sample_rate(rate)?,
            pre_conversion_eq: settings.pre_conversion_eq.build_with_sample_rate(rate)?,
            voice_enabled: settings.voice_enabled,
            compressor: settings.compressor.build_with_sample_rate(rate)?,
            limiter: settings.limiter.build_with_sample_rate(rate)?,
            dereverb: settings.dereverb.build_with_sample_rate(rate)?,
            reverb: settings.reverb.build_with_sample_rate(rate)?,
            eq: settings.eq.build_with_sample_rate(rate)?,
            rumble: crate::rumble::RumbleFilter::with_sample_rate(settings.rumble_filter, rate),
            pitch: settings.pitch.build_with_sample_rate(rate)?,
            gate: settings.gate.build_with_sample_rate(rate)?,
            level: settings.level.build_with_sample_rate(rate)?,
            deesser: crate::deesser::DeEsser::with_sample_rate(
                settings.deesser,
                settings.deesser_parameters,
                rate,
            )?,
        })
    }

    /// Reject periods the shared working buffer cannot hold, before any backend starts callbacks.
    pub fn validate_block_frames(frames: usize) -> Result<(), Box<dyn Error>> {
        if (1..=MAX_DSP_FRAMES).contains(&frames) {
            Ok(())
        } else {
            Err(format!("DSP requires a maximum block size of 1..{MAX_DSP_FRAMES} frames").into())
        }
    }

    pub(crate) fn process_normalized<T: Sample>(&mut self, input: &[T], scratch: &mut [f64]) {
        let working = self.process(input, scratch);
        scratch[..input.len()].copy_from_slice(working);
    }

    fn process<T: Sample>(&mut self, input: &[T], scratch: &mut [f64]) -> &mut [f64] {
        let scratch = &mut scratch[..input.len()];
        for (source, dest) in input.iter().zip(scratch.iter_mut()) {
            *dest = source.normalized();
        }
        let working = &mut self.working[..input.len()];
        let mut converted = false;
        for stage in FILTER_STAGES {
            if stage == FilterStage::Voice {
                if self.voice_enabled {
                    self.pitch.process_block(scratch, working);
                } else {
                    working.copy_from_slice(scratch);
                }
                converted = true;
                continue;
            }
            let samples = if converted {
                &mut *working
            } else {
                &mut *scratch
            };
            match stage {
                FilterStage::Compressor => self.compressor.process_in_place(samples),
                FilterStage::InputEq => {
                    self.rumble.process_in_place(samples);
                    self.input_eq.process_in_place(samples);
                }
                FilterStage::Limiter => self.limiter.process_in_place(samples),
                FilterStage::NoiseGate => self.gate.process_in_place(samples),
                FilterStage::Dereverb => self.dereverb.process_in_place(samples),
                FilterStage::PreConversionEq => self.pre_conversion_eq.process_in_place(samples),
                FilterStage::Deesser => self.deesser.process_in_place(samples),
                FilterStage::PostConversionEq => self.eq.process_in_place(samples),
                FilterStage::Level => self.level.process_in_place(samples),
                FilterStage::Reverb => self.reverb.process_in_place(samples),
                FilterStage::Voice => unreachable!(),
            }
        }
        working
    }
}

enum Processor {
    Offline {
        chain: Box<DspChain>,
        mute: MuteFader,
    },
    #[cfg(feature = "cpal-backend")]
    Live(crate::live_dsp::LiveDsp),
}

pub(crate) fn preserve_sample<T: Sample>(source: T, value: f64) -> T {
    if source.normalized().to_bits() == value.to_bits() {
        source
    } else {
        T::from_normalized(value)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessError {
    InvalidBlock,
    Disabled,
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::InvalidBlock => "Invalid audio block lengths",
            Self::Disabled => "Audio processing was disabled by a fault",
        })
    }
}

impl Error for ProcessError {}

/// Typed, preallocated callback storage for CPAL and other native adapters.
pub struct AudioProcessor<T: Sample> {
    processor: Processor,
    scratch: Vec<f64>,
    sample_type: std::marker::PhantomData<T>,
}
impl<T: Sample> AudioProcessor<T> {
    /// Configure DSP for the actual device rate; no implicit resampling.
    pub fn new(
        rate: u32,
        max_frames: usize,
        settings: DspSettings,
        mute: Arc<Mute>,
    ) -> Result<Self, Box<dyn Error>> {
        crate::validate_sample_rate(rate)?;
        DspChain::validate_block_frames(max_frames)?;
        Ok(Self {
            processor: Processor::Offline {
                chain: Box::new(DspChain::with_sample_rate(settings, rate)?),
                mute: MuteFader::new(mute, rate),
            },
            scratch: vec![0.0; max_frames],
            sample_type: std::marker::PhantomData,
        })
    }
    #[cfg(feature = "cpal-backend")]
    pub(crate) fn live(max_frames: usize, runtime: crate::live_dsp::LiveDsp) -> Self {
        Self {
            processor: Processor::Live(runtime),
            scratch: vec![0.0; max_frames],
            sample_type: std::marker::PhantomData,
        }
    }

    #[cfg(feature = "cpal-backend")]
    pub(crate) fn begin_callback(&mut self) -> bool {
        match &mut self.processor {
            Processor::Offline { .. } => true,
            Processor::Live(runtime) => runtime.begin_callback(),
        }
    }

    /// Convert independent input/output formats only at the chain boundaries.
    pub fn process_into<O: Sample>(
        &mut self,
        input: &[T],
        output: &mut [O],
    ) -> Result<u64, ProcessError> {
        self.process(input, output, |_, value| O::from_normalized(value))
    }

    /// Variable-size blocks up to max_frames; state continues across block boundaries.
    pub fn process_block(&mut self, input: &[T], output: &mut [T]) -> Result<u64, ProcessError> {
        self.process(input, output, preserve_sample)
    }

    fn process<O: Sample>(
        &mut self,
        input: &[T],
        output: &mut [O],
        convert: impl Fn(T, f64) -> O,
    ) -> Result<u64, ProcessError> {
        if input.len() != output.len() || input.len() > self.scratch.len() {
            output.fill(O::default());
            return Err(ProcessError::InvalidBlock);
        }
        let scratch = &mut self.scratch;
        match &mut self.processor {
            #[cfg(feature = "cpal-backend")]
            Processor::Live(runtime) => runtime.process(input, output, scratch, convert),
            Processor::Offline { chain, mute } => {
                Ok(process_steady(chain, mute, input, output, scratch, convert))
            }
        }
    }
}

pub(crate) fn process_steady<I: Sample, O: Sample>(
    chain: &mut DspChain,
    mute: &mut MuteFader,
    input: &[I],
    output: &mut [O],
    scratch: &mut [f64],
    convert: impl Fn(I, f64) -> O,
) -> u64 {
    let normalized = chain.process(input, scratch);
    mute.apply(normalized);
    for ((source, value), dest) in input.iter().zip(normalized).zip(output) {
        *dest = convert(*source, *value);
    }
    input.iter().filter(|s| **s != I::default()).count() as u64
}
