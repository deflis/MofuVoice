//! Control-thread boundary for native audio backends. No native handles escape this API.
use crate::{audio::DspSettings, mute::Mute};
use std::{error::Error, sync::Arc};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug)]
pub(crate) struct OpeningCancelled;

impl std::fmt::Display for OpeningCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Audio opening was cancelled")
    }
}
impl Error for OpeningCancelled {}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioTelemetry {
    pub blocks: u64,
    pub nonzero_samples: u64,
    pub max_callback_us: f64,
    pub deadline_misses: u64,
    pub timestamp_blocks: Option<u64>,
    pub sample_position_gaps: Option<u64>,
    pub fault_flags: u32,
    pub output_blocks: Option<u64>,
    pub underruns: Option<u64>,
    pub overruns: Option<u64>,
    pub queue_frames: Option<usize>,
    pub observed_input_frames: Option<usize>,
    pub observed_output_frames: Option<usize>,
    pub queue_peak_frames: Option<usize>,
    pub startup_queue_frames: Option<usize>,
    pub queue_capacity_frames: Option<usize>,
    pub max_input_callback_us: Option<f64>,
    pub max_output_callback_us: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioConfiguration {
    pub device: String,
    pub output_device: String,
    pub sample_rate: f64,
    pub inputs: usize,
    pub outputs: usize,
}

/// Device channel numbers are one-based. Transport configuration stays outside mono DSP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChannelRouting {
    pub input_channel: usize,
    pub output_channels: Vec<usize>,
}
impl From<&crate::cli::Options> for ChannelRouting {
    fn from(options: &crate::cli::Options) -> Self {
        Self {
            input_channel: options.input_channel,
            output_channels: options.output_channels.clone(),
        }
    }
}
impl ChannelRouting {
    pub fn validate(&self, inputs: usize, outputs: usize) -> Result<()> {
        if self.input_channel == 0
            || self.input_channel > inputs
            || self.output_channels.is_empty()
            || self
                .output_channels
                .iter()
                .any(|&channel| channel == 0 || channel > outputs)
            || self
                .output_channels
                .iter()
                .collect::<std::collections::HashSet<_>>()
                .len()
                != self.output_channels.len()
        {
            return Err(format!("Selected input {} or outputs {:?} are invalid for {inputs} inputs / {outputs} outputs; select distinct output channels", self.input_channel, self.output_channels).into());
        }
        Ok(())
    }
}

/// Rates supported by the selected devices among the engine's available choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceSampleRates {
    pub channels: Vec<DeviceChannels>,
    pub input: Vec<u32>,
    pub output: Vec<u32>,
    /// Rates supported by both devices; CPAL may convert their sample formats.
    pub common: Vec<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceChannels {
    /// Each entry is a compatible duplex layout; maxima from different entries cannot be combined.
    pub sample_rate: u32,
    pub input: usize,
    pub output: usize,
}

pub struct AudioInspection {
    pub configuration: AudioConfiguration,
    pub details: String,
}

/// Owned on the control thread; drop must stop callbacks before freeing their storage.
pub trait AudioStream {
    fn start(&mut self) -> Result<()>;
    fn stop(&mut self) -> Result<()>;
    /// Discard runtime storage after stop has detached all processing callbacks.
    fn release_processing(&mut self) {}
    /// Called after processing is detached and the final DSP result is recorded.
    fn release(&mut self) -> Result<()> {
        Ok(())
    }
    fn latency_stale(&self) -> bool {
        false
    }
    fn blocks(&self) -> u64;
    fn has_playback(&self) -> bool {
        self.blocks() > 0
    }
    fn configuration(&self) -> AudioConfiguration;
    fn details(&self) -> String;
    fn telemetry(&self) -> AudioTelemetry;
    fn latency_ms(&self) -> Result<(Option<f64>, Option<f64>)>;
    fn summary(&self) -> String;
    fn latency_summary(&self) -> Result<String>;
    fn check_events(&self) -> Result<()>;
    fn check_test_result(&self) -> Result<()>;
    fn report(&self) {
        println!("{}", self.summary());
    }
    fn print_latencies(&self) -> Result<()> {
        println!("{}", self.latency_summary()?);
        Ok(())
    }
}

/// Implement native device discovery/configuration separately from shared DSP.
/// Inspect validates the requested sample rate and period without starting audio callbacks.
pub trait AudioBackend {
    fn set_preview_device(&mut self, name: &str) -> Result<()> {
        if !name.is_empty() {
            return Err("Preview device is only supported by CPAL".into());
        }
        Ok(())
    }
    fn device_names(&self) -> Result<Vec<String>>;
    fn output_device_names(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }
    fn supported_sample_rates(
        &self,
        _name: &str,
        _run: &crate::live_dsp::RunControl,
    ) -> Result<DeviceSampleRates> {
        Err("This backend cannot query supported sample rates".into())
    }
    fn inspect_configuration(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        run: &crate::live_dsp::RunControl,
    ) -> Result<AudioInspection>;
    fn inspect(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        run: &crate::live_dsp::RunControl,
    ) -> Result<String> {
        Ok(self
            .inspect_configuration(name, frames, routing, run)?
            .details)
    }
    fn open(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        dsp: DspSettings,
        mute: Arc<Mute>,
        run: Arc<crate::live_dsp::RunControl>,
    ) -> Result<Box<dyn AudioStream>>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BackendKind {
    #[default]
    Auto,
    Cpal,
    Asio,
}
impl BackendKind {
    pub fn parse(value: &str) -> Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "cpal" => Ok(Self::Cpal),
            "asio" => Ok(Self::Asio),
            _ => Err("Backend must be auto, cpal or asio".into()),
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Cpal => "cpal",
            Self::Asio => "asio",
        }
    }
    pub fn available(self) -> bool {
        match self {
            Self::Auto => cfg!(feature = "cpal-backend") || cfg!(all(windows, feature = "asio")),
            Self::Cpal => cfg!(feature = "cpal-backend"),
            Self::Asio => cfg!(all(windows, feature = "asio")),
        }
    }
}

/// Prefer registered ASIO drivers when the direct adapter is compiled in. Opening
/// still validates the selected driver; do not silently switch a failing device.
fn prefer(kind: BackendKind, asio_registered: bool) -> BackendKind {
    match kind {
        BackendKind::Auto if asio_registered => BackendKind::Asio,
        BackendKind::Auto => BackendKind::Cpal,
        explicit => explicit,
    }
}
pub fn resolve(kind: BackendKind) -> BackendKind {
    if kind != BackendKind::Auto {
        return kind;
    }
    #[cfg(all(windows, feature = "asio"))]
    let registered = !asio_sys::Asio::new().driver_names().is_empty();
    #[cfg(not(all(windows, feature = "asio")))]
    let registered = false;
    prefer(kind, registered)
}

pub fn select(kind: BackendKind, output_device: &str) -> Result<Box<dyn AudioBackend>> {
    select_with_sample_rate(kind, output_device, crate::RATE)
}
pub fn select_with_sample_rate(
    kind: BackendKind,
    output_device: &str,
    sample_rate: u32,
) -> Result<Box<dyn AudioBackend>> {
    crate::validate_sample_rate(sample_rate)?;
    match resolve(kind) {
        BackendKind::Auto => unreachable!("auto resolves to a concrete backend"),
        BackendKind::Cpal => {
            #[cfg(feature = "cpal-backend")]
            {
                Ok(Box::new(crate::cpal_backend::CpalBackend::new(
                    output_device,
                    sample_rate,
                )))
            }
            #[cfg(not(feature = "cpal-backend"))]
            {
                let _ = output_device;
                Err("CPAL backend is disabled; enable cpal-backend".into())
            }
        }
        BackendKind::Asio => {
            if !output_device.is_empty() {
                return Err(
                    "ASIO uses one duplex device; choose --backend cpal to use --output-device"
                        .into(),
                );
            }
            #[cfg(all(windows, feature = "asio"))]
            {
                Ok(Box::new(AsioBackend { sample_rate }))
            }
            #[cfg(not(all(windows, feature = "asio")))]
            {
                Err("Direct ASIO requires Windows and the asio feature".into())
            }
        }
    }
}

pub fn default_backend() -> Result<Box<dyn AudioBackend>> {
    select(BackendKind::Auto, "")
}

#[cfg(all(windows, feature = "asio"))]
pub struct AsioBackend {
    sample_rate: u32,
}

#[cfg(all(windows, feature = "asio"))]
fn load_driver(name: &str) -> Result<asio_sys::Driver> {
    let host = asio_sys::Asio::new();
    let name = host
        .driver_names()
        .into_iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("ASIO device '{name}' not found; use --list-devices"))?;
    Ok(host.load_driver(&name)?)
}

#[cfg(all(windows, feature = "asio"))]
impl AudioBackend for AsioBackend {
    fn supported_sample_rates(
        &self,
        name: &str,
        run: &crate::live_dsp::RunControl,
    ) -> Result<DeviceSampleRates> {
        let owner = crate::asio::EngineOwner::try_acquire()?;
        let driver = load_driver(name)?;
        let discovered = (|| {
            let rates = crate::asio::supported_sample_rates(&driver)?;
            let channels = driver.channels()?;
            if !(1..=512).contains(&channels.ins) || !(1..=512).contains(&channels.outs) {
                return Err("ASIO requires 1..512 input and output channels".into());
            }
            Ok(DeviceSampleRates {
                channels: rates
                    .iter()
                    .map(|&sample_rate| DeviceChannels {
                        sample_rate,
                        input: channels.ins as usize,
                        output: channels.outs as usize,
                    })
                    .collect(),
                input: rates.clone(),
                output: rates.clone(),
                common: rates,
            })
        })();
        run.stop();
        crate::asio::release_unstarted(driver, owner, run).and(discovered)
    }
    fn device_names(&self) -> Result<Vec<String>> {
        Ok(asio_sys::Asio::new().driver_names())
    }
    fn inspect_configuration(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        run: &crate::live_dsp::RunControl,
    ) -> Result<AudioInspection> {
        let owner = crate::asio::EngineOwner::try_acquire()?;
        let driver = load_driver(name)?;
        let inspected = (|| {
            let config = crate::asio::Configuration::query(&driver)?;
            config.validate_rate(frames, self.sample_rate)?;
            let mut configuration = config.audio_configuration();
            routing.validate(configuration.inputs, configuration.outputs)?;
            configuration.device = name.to_string();
            configuration.output_device = name.to_string();
            Ok(AudioInspection {
                configuration,
                details: format!(
                    "{}; input {} -> outputs {:?}",
                    config.summary(),
                    routing.input_channel,
                    routing.output_channels
                ),
            })
        })();
        run.inspection_finished();
        run.stop();
        let released = crate::asio::release_unstarted(driver, owner, run);
        released.and(inspected)
    }
    fn open(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        dsp: DspSettings,
        mute: Arc<Mute>,
        run: Arc<crate::live_dsp::RunControl>,
    ) -> Result<Box<dyn AudioStream>> {
        let owner = crate::asio::EngineOwner::try_acquire()?;
        let driver = load_driver(name)?;
        let mut engine = crate::asio::Engine::open_with_sample_rate(
            driver,
            owner,
            crate::asio::OpenConfig {
                frames,
                rate: self.sample_rate,
                routing,
                dsp,
                mute,
            },
            run,
        )?;
        engine.set_device_name(name);
        Ok(Box::new(engine))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routing_validates_device_channels_independently_of_dsp() {
        let selected = ChannelRouting {
            input_channel: 2,
            output_channels: vec![3, 1],
        };
        assert!(selected.validate(2, 3).is_ok());
        assert!(selected.validate(1, 3).is_err());
        assert!(selected.validate(2, 2).is_err());
        for (input_channel, output_channels) in
            [(0, vec![1]), (1, vec![]), (1, vec![0]), (1, vec![1, 1])]
        {
            assert!(ChannelRouting {
                input_channel,
                output_channels
            }
            .validate(2, 3)
            .is_err());
        }
    }
    #[test]
    fn auto_prefers_asio_and_explicit_selection_is_respected() {
        assert_eq!(prefer(BackendKind::Auto, true), BackendKind::Asio);
        assert_eq!(prefer(BackendKind::Auto, false), BackendKind::Cpal);
        assert_eq!(prefer(BackendKind::Cpal, true), BackendKind::Cpal);
        assert_eq!(prefer(BackendKind::Asio, false), BackendKind::Asio);
    }
}
