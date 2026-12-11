//! CPAL owns platform device access. DSP, channel mapping and bounded transport are ours.
//!
//! On Windows with the `asio` feature, device discovery also includes CPAL's ASIO host so
//! ASIO drivers can be selected under the standard backend (separate input/output streams).
//! Dedicated duplex ASIO remains available via [`crate::backend::BackendKind::Asio`].
use crate::live_dsp::{NativePath, Route, RunControl, RunSignals};
#[cfg(test)]
use crate::RATE;
use crate::{
    audio::{AudioProcessor, DspSettings, ProcessError, MAX_DSP_FRAMES},
    audio_queue::{self, Consumer, Producer},
    backend::{AudioBackend, AudioStream, ChannelRouting, Result},
    dsp::Sample,
};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    SampleFormat, StreamConfig, SupportedBufferSize, SupportedStreamConfigRange,
};
use std::sync::{
    atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

const UNDERRUN: u32 = 1;
const OVERRUN: u32 = 2;
const INVALID_BUFFER: u32 = 4;
const DEVICE_ERROR: u32 = 8;
const CALLBACK_TIMEOUT: u32 = 16;

pub(crate) struct CpalBackend {
    output_device: String,
    preview_device: String,
    sample_rate: u32,
}
impl CpalBackend {
    pub(crate) fn new(output_device: &str, sample_rate: u32) -> Self {
        Self {
            output_device: output_device.into(),
            preview_device: String::new(),
            sample_rate,
        }
    }
}

/// Default host first; Windows ASIO host is appended when the `asio` feature is enabled.
fn audio_hosts() -> Vec<cpal::Host> {
    #[cfg(all(windows, feature = "asio"))]
    {
        let mut hosts = vec![cpal::default_host()];
        if let Ok(host) = cpal::host_from_id(cpal::HostId::Asio) {
            if host.id() != hosts[0].id() {
                hosts.push(host);
            }
        }
        return hosts;
    }
    #[cfg(not(all(windows, feature = "asio")))]
    {
        vec![cpal::default_host()]
    }
}

fn devices(input: bool) -> Result<Vec<cpal::Device>> {
    let mut devices = Vec::new();
    for host in audio_hosts() {
        let listed = if input {
            host.input_devices()
        } else {
            host.output_devices()
        };
        match listed {
            Ok(iter) => devices.extend(iter),
            // Skip hosts that cannot list devices (e.g. ASIO with no registered drivers).
            Err(_) => continue,
        }
    }
    Ok(devices)
}
fn device_label(device: &cpal::Device) -> Result<String> {
    Ok(format!(
        "{} [{}]",
        device.description()?.name(),
        device.id()?
    ))
}
fn device_labels(input: bool) -> Result<Vec<String>> {
    devices(input)?.iter().map(device_label).collect()
}
fn select_device(input: bool, name: &str) -> Result<cpal::Device> {
    if name.is_empty() {
        let host = cpal::default_host();
        return (if input {
            host.default_input_device()
        } else {
            host.default_output_device()
        })
        .ok_or_else(|| {
            format!(
                "No default {} device",
                if input { "input" } else { "output" }
            )
            .into()
        });
    }
    let mut matches = Vec::new();
    for device in devices(input)? {
        if name == device.description()?.name()
            || name == device_label(&device)?
            || name == device.id()?.to_string()
        {
            matches.push(device);
        }
    }
    match matches.len() {
        1 => Ok(matches.remove(0)),
        0 => Err(format!("Audio device '{name}' not found; use --list-devices").into()),
        _ => {
            Err(format!("Ambiguous device '{name}'; use the full label from --list-devices").into())
        }
    }
}

/// ASIO allows only one loaded driver process-wide; reject mixed ASIO driver selections early.
fn ensure_asio_driver_compatible(devices: &[(&cpal::Device, &str)]) -> Result<()> {
    #[cfg(all(windows, feature = "asio"))]
    {
        let mut asio = Vec::new();
        for &(device, role) in devices {
            let id = device.id()?;
            if id.host() == cpal::HostId::Asio {
                asio.push((id, role, device.description()?.name().to_string()));
            }
        }
        if let Some((first_id, first_role, first_name)) = asio.first() {
            for (id, role, name) in &asio[1..] {
                if id != first_id {
                    return Err(format!(
                        "CPAL ASIO allows only one driver at a time; {first_role} '{first_name}' and {role} '{name}' differ. Use the same ASIO device for every ASIO role, mix with WASAPI, or choose the dedicated ASIO backend"
                    )
                    .into());
                }
            }
        }
    }
    let _ = devices;
    Ok(())
}

fn usable(
    config: &SupportedStreamConfigRange,
    frames: u32,
    format: SampleFormat,
    rate: u32,
) -> bool {
    config.channels() > 0
        && config.sample_format() == format
        && config.min_sample_rate() <= rate
        && config.max_sample_rate() >= rate
        && match config.buffer_size() {
            SupportedBufferSize::Range { min, max } => (*min..=*max).contains(&frames),
            SupportedBufferSize::Unknown => true,
        }
}
fn negotiate_at_rate(
    input: &[SupportedStreamConfigRange],
    output: &[SupportedStreamConfigRange],
    frames: u32,
    rate: u32,
) -> Result<(SampleFormat, SampleFormat, StreamConfig, StreamConfig)> {
    crate::validate_sample_rate(rate)?;
    if !(1..=8192).contains(&frames) {
        return Err("Frames must be 1..8192".into());
    }
    let select = |ranges: &[SupportedStreamConfigRange], direction: &str| {
        let mut choices = Vec::new();
        for range in ranges {
            let low = range.min_sample_rate().max(8000);
            let high = range.max_sample_rate().min(192000);
            if low > high {
                continue;
            }
            let native_rate = rate.clamp(low, high);
            let format = range.sample_format();
            let preference = match format {
                SampleFormat::F32 => 0,
                SampleFormat::I32 => 1,
                SampleFormat::I16 => 2,
                _ => continue,
            };
            if usable(range, frames, format, native_rate) {
                choices.push((
                    (native_rate.abs_diff(rate), preference, range.channels()),
                    range,
                    native_rate,
                ));
            }
        }
        if let Some((_, range, native_rate)) = choices.into_iter().min_by_key(|c| c.0) {
            let mut config = (*range).with_sample_rate(native_rate).config();
            config.buffer_size = match range.buffer_size() {
                SupportedBufferSize::Range { .. } => cpal::BufferSize::Fixed(frames),
                SupportedBufferSize::Unknown => cpal::BufferSize::Default,
            };
            return Ok((range.sample_format(), config));
        }
        Err(format!(
            "{direction} needs f32/i32/i16 at 8000..192000 Hz and a supported period"
        ))
    };
    let (input_format, input_config) = select(input, "Input")?;
    let (output_format, output_config) = select(output, "Output")?;
    Ok((input_format, output_format, input_config, output_config))
}

#[cfg(test)]
fn negotiate(
    input: &[SupportedStreamConfigRange],
    output: &[SupportedStreamConfigRange],
    frames: u32,
) -> Result<(SampleFormat, SampleFormat, StreamConfig, StreamConfig)> {
    negotiate_at_rate(input, output, frames, RATE)
}
fn negotiate_routing_at_rate(
    input: &[SupportedStreamConfigRange],
    output: &[SupportedStreamConfigRange],
    frames: u32,
    routing: &ChannelRouting,
    rate: u32,
) -> Result<(SampleFormat, SampleFormat, StreamConfig, StreamConfig)> {
    routing.validate(
        input
            .iter()
            .map(|c| c.channels() as usize)
            .max()
            .unwrap_or(0),
        output
            .iter()
            .map(|c| c.channels() as usize)
            .max()
            .unwrap_or(0),
    )?;
    let input: Vec<_> = input
        .iter()
        .filter(|c| c.channels() as usize >= routing.input_channel)
        .cloned()
        .collect();
    let required_outputs = *routing
        .output_channels
        .iter()
        .max()
        .expect("validated routing");
    let output: Vec<_> = output
        .iter()
        .filter(|c| c.channels() as usize >= required_outputs)
        .cloned()
        .collect();
    negotiate_at_rate(&input, &output, frames, rate)
}

/// Pick a fixed monitor period independently of the primary duplex size.
/// Prefer the primary request when the device supports it; otherwise clamp into the
/// device's supported range so primary 64 can still open a monitor that only allows >=128.
fn select_monitor_frames(buffer: &SupportedBufferSize, preferred: u32) -> Option<u32> {
    match buffer {
        SupportedBufferSize::Range { min, max } => {
            let lo = (*min).max(1);
            let hi = (*max).min(MAX_DSP_FRAMES as u32);
            if lo > hi {
                None
            } else {
                Some(preferred.clamp(lo, hi))
            }
        }
        SupportedBufferSize::Unknown => (1..=MAX_DSP_FRAMES as u32)
            .contains(&preferred)
            .then_some(preferred),
    }
}

fn negotiate_monitor_output(
    output: &[SupportedStreamConfigRange],
    preferred_frames: u32,
    rate: u32,
) -> Result<(SampleFormat, StreamConfig, u32)> {
    crate::validate_sample_rate(rate)?;
    if !(1..=MAX_DSP_FRAMES as u32).contains(&preferred_frames) {
        return Err("Frames must be 1..8192".into());
    }
    let mut choices = Vec::new();
    for range in output {
        let low = range.min_sample_rate().max(8000);
        let high = range.max_sample_rate().min(192000);
        if low > high || range.channels() == 0 {
            continue;
        }
        let native_rate = rate.clamp(low, high);
        let format = range.sample_format();
        let preference = match format {
            SampleFormat::F32 => 0,
            SampleFormat::I32 => 1,
            SampleFormat::I16 => 2,
            _ => continue,
        };
        let Some(frames) = select_monitor_frames(range.buffer_size(), preferred_frames) else {
            continue;
        };
        choices.push((
            (
                native_rate.abs_diff(rate),
                preference,
                range.channels(),
                frames,
            ),
            range,
            native_rate,
            frames,
        ));
    }
    if let Some((_, range, native_rate, frames)) = choices.into_iter().min_by_key(|c| c.0) {
        let mut config = (*range).with_sample_rate(native_rate).config();
        config.buffer_size = match range.buffer_size() {
            SupportedBufferSize::Range { .. } => cpal::BufferSize::Fixed(frames),
            SupportedBufferSize::Unknown => cpal::BufferSize::Default,
        };
        return Ok((range.sample_format(), config, frames));
    }
    Err("Preview output needs f32/i32/i16 at 8000..192000 Hz and a supported period".into())
}

#[cfg(test)]
fn negotiate_routing(
    input: &[SupportedStreamConfigRange],
    output: &[SupportedStreamConfigRange],
    frames: u32,
    routing: &ChannelRouting,
) -> Result<(SampleFormat, SampleFormat, StreamConfig, StreamConfig)> {
    negotiate_routing_at_rate(input, output, frames, routing, RATE)
}
struct Prepared {
    configuration: crate::backend::AudioConfiguration,
    input: cpal::Device,
    output: cpal::Device,
    input_format: SampleFormat,
    output_format: SampleFormat,
    input_config: StreamConfig,
    output_config: StreamConfig,
    details: String,
    /// Monitor device, format, stream config, and the independently selected period used for queue sizing.
    preview: Option<(cpal::Device, SampleFormat, StreamConfig, u32)>,
}
impl CpalBackend {
    fn prepare(
        &self,
        input_name: &str,
        frames: u32,
        routing: &ChannelRouting,
        inspect: bool,
    ) -> Result<Prepared> {
        let input = select_device(true, input_name)?;
        let output = select_device(false, &self.output_device)?;
        ensure_asio_driver_compatible(&[(&input, "input"), (&output, "output")])?;
        let input_ranges: Vec<_> = input.supported_input_configs()?.collect();
        let output_ranges: Vec<_> = output.supported_output_configs()?.collect();
        let (input_format, output_format, input_config, output_config) = negotiate_routing_at_rate(
            &input_ranges,
            &output_ranges,
            frames,
            routing,
            self.sample_rate,
        )?;
        let input_channel = routing.input_channel;
        let output_channels = &routing.output_channels;
        let rate = self.sample_rate;
        let input_host = input.id()?.host();
        let output_host = output.id()?.host();
        let details = format!("CPAL: input {:?} '{}' / {} channels / {:?}; output {:?} '{}' / {} channels / {:?}; {rate} Hz; input format {input_format:?}, output format {output_format:?}. Selected input {input_channel} -> outputs {output_channels:?}, other outputs silent. Default periods are chosen by the host and observed during playback.",
            input_host, input.description()?.name(), input_config.channels, input_config.buffer_size,
            output_host, output.description()?.name(), output_config.channels, output_config.buffer_size);
        let details = format!("{details} Native input={} Hz, DSP={rate} Hz, native output={} Hz; resampling FIR delay={:.3} ms.", input_config.sample_rate, output_config.sample_rate,
            crate::dsp::resample::RateConverter::delay_ms(input_config.sample_rate, rate) + crate::dsp::resample::RateConverter::delay_ms(rate, output_config.sample_rate));
        #[cfg(all(windows, feature = "asio"))]
        let details = if input_host == cpal::HostId::Asio || output_host == cpal::HostId::Asio {
            format!("{details} ASIO via CPAL uses separate input/output callbacks; prefer the dedicated ASIO backend for lowest duplex latency.")
        } else {
            details
        };
        let configuration = crate::backend::AudioConfiguration {
            device: input.description()?.name().to_string(),
            output_device: output.description()?.name().to_string(),
            sample_rate: self.sample_rate as f64,
            inputs: input_config.channels as usize,
            outputs: output_config.channels as usize,
        };
        let prepare_preview = || -> Result<_> {
            if self.preview_device.is_empty() {
                return Ok(None);
            }
            let device = select_device(false, &self.preview_device)?;
            if device.id()? == output.id()? {
                return Err("Preview device must differ from the main output device".into());
            }
            ensure_asio_driver_compatible(&[
                (&input, "input"),
                (&output, "output"),
                (&device, "preview"),
            ])?;
            let ranges: Vec<_> = device.supported_output_configs()?.collect();
            let (format, config, monitor_frames) =
                negotiate_monitor_output(&ranges, frames, self.sample_rate)?;
            let name = device.description()?.name().to_string();
            Ok(Some((device, format, config, monitor_frames, name)))
        };
        let (preview, details) = match prepare_preview() {
            Ok(Some((device, format, config, monitor_frames, name))) => {
                let delay = crate::dsp::resample::RateConverter::delay_ms(
                    output_config.sample_rate,
                    config.sample_rate,
                );
                let details = format!("{details} Preview {:?} '{name}' / {} Hz / {format:?} / {:?}, mono to all {} channels; additional converter delay={delay:.3} ms. Preview queue and hardware delay are separate.",
                    device.id()?.host(), config.sample_rate, config.buffer_size, config.channels);
                (Some((device, format, config, monitor_frames)), details)
            }
            Ok(None) => (None, details),
            Err(error) if inspect => return Err(error),
            Err(error) => (
                None,
                format!("{details}\nCPAL preview unavailable: {error}"),
            ),
        };
        Ok(Prepared {
            preview,
            configuration,
            input,
            output,
            input_format,
            output_format,
            input_config,
            output_config,
            details,
        })
    }
}
fn supported_rates(
    input: &[SupportedStreamConfigRange],
    output: &[SupportedStreamConfigRange],
) -> crate::backend::DeviceSampleRates {
    let formats_at = |ranges: &[SupportedStreamConfigRange], rate: u32| -> Vec<SampleFormat> {
        ranges
            .iter()
            .filter(|c| {
                c.channels() > 0 && c.min_sample_rate() <= rate && c.max_sample_rate() >= rate
            })
            .map(|c| c.sample_format())
            .filter(|f| matches!(f, SampleFormat::F32 | SampleFormat::I32 | SampleFormat::I16))
            .collect()
    };
    let mut rates = crate::backend::DeviceSampleRates {
        channels: Vec::new(),
        input: Vec::new(),
        output: Vec::new(),
        common: Vec::new(),
    };
    for rate in crate::SAMPLE_RATES {
        let count = |ranges: &[SupportedStreamConfigRange]| {
            ranges
                .iter()
                .filter(|c| {
                    c.min_sample_rate() <= 192000
                        && c.max_sample_rate() >= 8000
                        && matches!(
                            c.sample_format(),
                            SampleFormat::F32 | SampleFormat::I32 | SampleFormat::I16
                        )
                })
                .map(|c| c.channels() as usize)
                .max()
                .unwrap_or(0)
        };
        let input_channels = count(input);
        let output_channels = count(output);
        if input_channels > 0 && output_channels > 0 {
            rates.channels.push(crate::backend::DeviceChannels {
                sample_rate: rate,
                input: input_channels,
                output: output_channels,
            });
        }
        let input = formats_at(input, rate);
        let output = formats_at(output, rate);
        if !input.is_empty() {
            rates.input.push(rate);
        }
        if !output.is_empty() {
            rates.output.push(rate);
        }
        if !input.is_empty() && !output.is_empty() {
            rates.common.push(rate);
        }
    }
    rates
}

impl AudioBackend for CpalBackend {
    fn set_preview_device(&mut self, name: &str) -> Result<()> {
        self.preview_device = name.into();
        Ok(())
    }
    fn supported_sample_rates(
        &self,
        name: &str,
        _run: &RunControl,
    ) -> Result<crate::backend::DeviceSampleRates> {
        let input = select_device(true, name)?;
        let output = select_device(false, &self.output_device)?;
        ensure_asio_driver_compatible(&[(&input, "input"), (&output, "output")])?;
        let input_ranges: Vec<_> = input.supported_input_configs()?.collect();
        let output_ranges: Vec<_> = output.supported_output_configs()?.collect();
        Ok(supported_rates(&input_ranges, &output_ranges))
    }
    fn device_names(&self) -> Result<Vec<String>> {
        device_labels(true)
    }
    fn output_device_names(&self) -> Result<Vec<String>> {
        device_labels(false)
    }
    fn inspect_configuration(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        _run: &RunControl,
    ) -> Result<crate::backend::AudioInspection> {
        let prepared = self.prepare(name, frames, routing, true)?;
        Ok(crate::backend::AudioInspection {
            configuration: prepared.configuration,
            details: prepared.details,
        })
    }
    fn open(
        &self,
        name: &str,
        frames: u32,
        routing: &ChannelRouting,
        dsp: DspSettings,
        mute: Arc<crate::mute::Mute>,
        run: Arc<RunControl>,
    ) -> Result<Box<dyn AudioStream>> {
        let prepared = self.prepare(name, frames, routing, false)?;
        if !run.allow_opening_call() {
            return Err(crate::backend::OpeningCancelled.into());
        }
        match (prepared.input_format, prepared.output_format) {
            (SampleFormat::F32, SampleFormat::F32) => build::<f32, f32>(
                prepared,
                frames,
                routing,
                dsp,
                mute,
                run,
                AudioProcessor::process_block,
            ),
            (SampleFormat::I32, SampleFormat::I32) => build::<i32, i32>(
                prepared,
                frames,
                routing,
                dsp,
                mute,
                run,
                AudioProcessor::process_block,
            ),
            (SampleFormat::I16, SampleFormat::I16) => build::<i16, i16>(
                prepared,
                frames,
                routing,
                dsp,
                mute,
                run,
                AudioProcessor::process_block,
            ),
            (SampleFormat::F32, _) => {
                build_converted::<f32>(prepared, frames, routing, dsp, mute, run)
            }
            (SampleFormat::I32, _) => {
                build_converted::<i32>(prepared, frames, routing, dsp, mute, run)
            }
            (SampleFormat::I16, _) => {
                build_converted::<i16>(prepared, frames, routing, dsp, mute, run)
            }
            _ => Err("Unsupported negotiated input sample format".into()),
        }
    }
}

struct Metrics {
    signals: Option<Arc<RunSignals>>,
    preview: bool,
    input_period: Option<(u32, u32)>,
    output_period: Option<(u32, u32)>,
    sample_rate: u32,
    active: AtomicBool,
    faults: AtomicU32,
    input_blocks: AtomicU64,
    output_blocks: AtomicU64,
    played_frames: AtomicU64,
    nonzero: AtomicU64,
    underruns: AtomicU64,
    overruns: AtomicU64,
    max_input_ns: AtomicU64,
    max_output_ns: AtomicU64,
    deadline_misses: AtomicU64,
    max_input_frames: AtomicUsize,
    max_output_frames: AtomicUsize,
    queue_depth: AtomicUsize,
    queue_peak: AtomicUsize,
    prime_frames: AtomicUsize,
    first_input_ns: AtomicU64,
    last_input_ns: AtomicU64,
    last_output_ns: AtomicU64,
    origin: Instant,
}
impl Metrics {
    #[cfg(test)]
    fn new(prime_frames: usize) -> Self {
        Self::with_sample_rate(prime_frames, RATE)
    }
    fn with_sample_rate(prime_frames: usize, sample_rate: u32) -> Self {
        Self {
            signals: None,
            preview: false,
            input_period: None,
            output_period: None,
            sample_rate,
            active: AtomicBool::new(false),
            faults: AtomicU32::new(0),
            input_blocks: AtomicU64::new(0),
            output_blocks: AtomicU64::new(0),
            played_frames: AtomicU64::new(0),
            nonzero: AtomicU64::new(0),
            underruns: AtomicU64::new(0),
            overruns: AtomicU64::new(0),
            max_input_ns: AtomicU64::new(0),
            max_output_ns: AtomicU64::new(0),
            deadline_misses: AtomicU64::new(0),
            max_input_frames: AtomicUsize::new(0),
            max_output_frames: AtomicUsize::new(0),
            queue_depth: AtomicUsize::new(0),
            queue_peak: AtomicUsize::new(0),
            prime_frames: AtomicUsize::new(prime_frames),
            first_input_ns: AtomicU64::new(0),
            last_input_ns: AtomicU64::new(0),
            last_output_ns: AtomicU64::new(0),
            origin: Instant::now(),
        }
    }
    fn now_ns(&self) -> u64 {
        self.timestamp_ns(Instant::now())
    }
    fn timestamp_ns(&self, instant: Instant) -> u64 {
        instant
            .duration_since(self.origin)
            .as_nanos()
            .min(u64::MAX as u128) as u64
    }
    fn processing(&self) -> bool {
        self.active.load(Ordering::Acquire)
            && self.signals.as_ref().map_or_else(
                || self.faults.load(Ordering::Relaxed) == 0,
                |signals| signals.processing() && (!self.preview || signals.preview_enabled()),
            )
    }
    fn fault(&self, reason: u32) {
        self.faults.fetch_or(reason, Ordering::Relaxed);
        if let Some(signals) = &self.signals {
            if self.preview {
                signals.disable_preview();
            } else {
                signals.fault();
            }
        }
    }
    fn observe_period(&self, frames: usize, range: Option<(u32, u32)>) {
        if let (Some(signals), Some((min, max))) = (&self.signals, range) {
            if !(min as usize..=max as usize).contains(&frames) {
                signals.revoke();
            }
        }
    }
}

struct CallbackTimer<'a> {
    metrics: &'a Metrics,
    frames: usize,
    started: Instant,
}

impl Drop for CallbackTimer<'_> {
    fn drop(&mut self) {
        let ns = self.started.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.metrics.max_output_ns.fetch_max(ns, Ordering::Relaxed);
        if ns > self.frames as u64 * 1_000_000_000 / u64::from(self.metrics.sample_rate) {
            self.metrics.deadline_misses.fetch_add(1, Ordering::Relaxed);
        }
    }
}

type BlockProcessor<I, O> =
    fn(&mut AudioProcessor<I>, &[I], &mut [O]) -> std::result::Result<u64, ProcessError>;
type InputCallback<I> = Box<dyn FnMut(&[I]) + Send>;

// Queue samples are native output frames, including while capture is resampling.
fn input_reserve(frames: usize, input_rate: u32, output_rate: u32) -> usize {
    frames
        .saturating_mul(output_rate as usize)
        .div_ceil(input_rate as usize)
        .saturating_mul(2)
}

// Even a short input callback can publish a whole native output sample,
// which in turn can emit several monitor samples in one converter push.
fn preview_input_reserve(
    frames: usize,
    input_rate: u32,
    output_rate: u32,
    monitor_rate: u32,
) -> usize {
    input_reserve(frames, input_rate, monitor_rate)
        .max(2 * (monitor_rate as usize).div_ceil(output_rate as usize))
}

fn queue_layout(frames: usize, input_rate: u32, output_rate: u32) -> (usize, usize) {
    let reserve = input_reserve(frames, input_rate, output_rate).max(frames * 2);
    (reserve, (reserve * 4).max(32768).next_power_of_two())
}

struct Capture<I: Sample, O> {
    input_channel: usize,
    processor: AudioProcessor<I>,
    process_block: BlockProcessor<I, O>,
    mono: Vec<I>,
    processed: Vec<O>,
    channels: usize,
    queue: Producer<O>,
    preview: Option<PreviewTap>,
    metrics: Arc<Metrics>,
}
impl<I: Sample, O: Sample> Capture<I, O> {
    fn process(&mut self, data: &[I]) {
        self.process_before_publish(data, Instant::now(), || {});
    }

    fn process_before_publish(
        &mut self,
        data: &[I],
        started: Instant,
        mut before_publish: impl FnMut(),
    ) {
        if data.is_empty()
            || !self.metrics.active.load(Ordering::Acquire)
            || self.metrics.faults.load(Ordering::Relaxed) != 0
        {
            return;
        }
        let start = Instant::now();
        if !data.len().is_multiple_of(self.channels) {
            self.metrics.fault(INVALID_BUFFER);
            return;
        }
        let frames = data.len() / self.channels;
        self.metrics
            .observe_period(frames, self.metrics.input_period);
        if let Some(preview) = &self.preview {
            preview.metrics.prime_frames.fetch_max(
                input_reserve(
                    frames,
                    self.metrics.sample_rate,
                    preview.metrics.sample_rate,
                ),
                Ordering::Relaxed,
            );
        }
        self.metrics
            .max_input_frames
            .fetch_max(frames, Ordering::Relaxed);
        if self.metrics.input_blocks.load(Ordering::Relaxed) == 0 {
            // Reserve zero for playback callbacks that precede the first capture.
            self.metrics.first_input_ns.store(
                self.metrics.timestamp_ns(started).saturating_add(1),
                Ordering::Release,
            );
        }
        // Never drop or overwrite queued speech. An xrun terminates this session.
        if frames > self.queue.free() {
            self.metrics.overruns.fetch_add(1, Ordering::Relaxed);
            self.metrics.fault(OVERRUN);
            return;
        }
        if !self.processor.begin_callback() {
            return;
        }
        for chunk in data.chunks(self.mono.len() * self.channels) {
            let count = chunk.len() / self.channels;
            for (sample, frame) in self.mono[..count]
                .iter_mut()
                .zip(chunk.chunks_exact(self.channels))
            {
                *sample = frame[self.input_channel - 1];
            }
            let nonzero = (self.process_block)(
                &mut self.processor,
                &self.mono[..count],
                &mut self.processed[..count],
            );
            let nonzero = match nonzero {
                Ok(nonzero) => nonzero,
                Err(ProcessError::Disabled) => return,
                Err(ProcessError::InvalidBlock) => {
                    self.metrics.fault(INVALID_BUFFER);
                    return;
                }
            };
            before_publish();
            if !self.queue.push_block(&self.processed[..count]) {
                self.metrics.fault(OVERRUN);
                return;
            }
            self.metrics.nonzero.fetch_add(nonzero, Ordering::Relaxed);
            if let Some(preview) = &mut self.preview {
                for sample in &self.processed[..count] {
                    preview.push(sample.normalized());
                }
            }
        }
        self.metrics.input_blocks.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .last_input_ns
            .store(self.metrics.now_ns(), Ordering::Relaxed);
        let elapsed = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.metrics
            .max_input_ns
            .fetch_max(elapsed, Ordering::Relaxed);
        if elapsed > frames as u64 * 1_000_000_000 / self.metrics.sample_rate as u64 {
            self.metrics.deadline_misses.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct ResampledCapture<O> {
    input_channel: usize,
    channels: usize,
    input_rate: u32,
    input_converter: crate::dsp::resample::RateConverter,
    output_converter: crate::dsp::resample::RateConverter,
    processor: AudioProcessor<f64>,
    queue: Producer<O>,
    preview: Option<PreviewTap>,
    metrics: Arc<Metrics>,
}

impl<O: Sample> ResampledCapture<O> {
    fn process<I: Sample>(&mut self, data: &[I]) {
        if data.is_empty()
            || !self.metrics.active.load(Ordering::Acquire)
            || self.metrics.faults.load(Ordering::Relaxed) != 0
        {
            return;
        }
        let start = Instant::now();
        if !data.len().is_multiple_of(self.channels) {
            self.metrics.fault(INVALID_BUFFER);
            return;
        }
        let frames = data.len() / self.channels;
        self.metrics
            .observe_period(frames, self.metrics.input_period);
        self.metrics
            .max_input_frames
            .fetch_max(frames, Ordering::Relaxed);
        let Self {
            input_converter,
            output_converter,
            preview,
            processor,
            queue,
            metrics,
            ..
        } = self;
        if let Some(preview) = preview.as_ref() {
            preview.metrics.prime_frames.fetch_max(
                preview_input_reserve(
                    frames,
                    self.input_rate,
                    metrics.sample_rate,
                    preview.metrics.sample_rate,
                ),
                Ordering::Relaxed,
            );
        }
        // Publish the observed input-period requirement before publishing its samples.
        let reserve = input_reserve(frames, self.input_rate, metrics.sample_rate);
        metrics.prime_frames.fetch_max(reserve, Ordering::Relaxed);
        let mut first = true;
        let mut processing = true;
        for frame in data.chunks_exact(self.channels) {
            let sample = frame[self.input_channel - 1];
            metrics
                .nonzero
                .fetch_add(u64::from(sample != I::default()), Ordering::Relaxed);
            input_converter.push(sample.normalized(), |sample| {
                if metrics.faults.load(Ordering::Relaxed) != 0 {
                    return;
                }
                if first {
                    if output_converter.next_input_output_count() > queue.free() {
                        metrics.overruns.fetch_add(1, Ordering::Relaxed);
                        metrics.fault(OVERRUN);
                        return;
                    }
                    first = false;
                    processing = processor.begin_callback();
                }
                if !processing {
                    return;
                }
                let mut output = [0.0];
                match processor.process_block(&[sample], &mut output) {
                    Ok(_) => {}
                    Err(ProcessError::Disabled) => {
                        processing = false;
                        return;
                    }
                    Err(ProcessError::InvalidBlock) => {
                        metrics.fault(INVALID_BUFFER);
                        return;
                    }
                }
                output_converter.push(output[0], |s| {
                    if metrics.faults.load(Ordering::Relaxed) != 0 {
                        return;
                    }
                    let sample = O::from_normalized(s);
                    if !queue.push_block(&[sample]) {
                        metrics.overruns.fetch_add(1, Ordering::Relaxed);
                        metrics.fault(OVERRUN);
                    } else if let Some(preview) = preview.as_mut() {
                        preview.push(sample.normalized());
                    }
                });
            });
            if !processing || metrics.faults.load(Ordering::Relaxed) != 0 {
                return;
            }
        }
        metrics.input_blocks.fetch_add(1, Ordering::Relaxed);
        metrics
            .last_input_ns
            .store(metrics.now_ns(), Ordering::Relaxed);
        let elapsed = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        metrics.max_input_ns.fetch_max(elapsed, Ordering::Relaxed);
        if elapsed > frames as u64 * 1_000_000_000 / self.input_rate as u64 {
            metrics.deadline_misses.fetch_add(1, Ordering::Relaxed);
        }
    }
}

struct Playback<T> {
    output_channels: Vec<usize>,
    channels: usize,
    queue: Consumer<T>,
    metrics: Arc<Metrics>,
    primed: bool,
    prime_output_periods: u8,
    first_capture_pending: bool,
    observe_input_period: bool,
    late_frames: Option<usize>,
}

const MONITORING_PERIOD_FRAMES: u32 = 20;

fn preserve_monitoring_timeline(input: &StreamConfig, output: &StreamConfig) -> bool {
    input.sample_rate == 48_000
        && output.sample_rate == 48_000
        && matches!(
            input.buffer_size,
            cpal::BufferSize::Fixed(MONITORING_PERIOD_FRAMES)
        )
        && matches!(
            output.buffer_size,
            cpal::BufferSize::Fixed(MONITORING_PERIOD_FRAMES)
        )
}

impl<T: Sample> Playback<T> {
    fn process(&mut self, data: &mut [T]) {
        self.process_at(data, Instant::now());
    }

    fn process_at(&mut self, data: &mut [T], started: Instant) {
        self.process_with_meter_at(data, started, crate::spectrum::push_output_samples);
    }

    #[cfg(test)]
    fn process_with_meter(&mut self, data: &mut [T], mut meter: impl FnMut(&[T])) {
        self.process_with_meter_at(data, Instant::now(), &mut meter);
    }

    fn process_with_meter_at(
        &mut self,
        data: &mut [T],
        started: Instant,
        mut meter: impl FnMut(&[T]),
    ) {
        let start = Instant::now();
        data.fill(T::default());
        if !self.metrics.processing() || data.is_empty() {
            return;
        }
        if !data.len().is_multiple_of(self.channels) {
            self.metrics.fault(INVALID_BUFFER);
            return;
        }
        let frames = data.len() / self.channels;
        self.metrics
            .observe_period(frames, self.metrics.output_period);
        self.metrics
            .max_output_frames
            .fetch_max(frames, Ordering::Relaxed);
        self.metrics.output_blocks.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .last_output_ns
            .store(self.metrics.now_ns(), Ordering::Relaxed);
        let mut queued = self.queue.len();
        self.metrics.queue_peak.fetch_max(queued, Ordering::Relaxed);
        if !self.primed {
            // Keep a period of queued speech after the first read so the next
            // output can run before its matching capture publishes.
            let input_frames = self.metrics.max_input_frames.load(Ordering::Relaxed);
            let observed = if self.observe_input_period {
                frames.max(input_frames)
            } else {
                frames
            }
            .saturating_mul(2);
            let target = self
                .metrics
                .prime_frames
                .fetch_max(observed, Ordering::Relaxed)
                .max(observed);
            self.metrics.queue_depth.store(queued, Ordering::Relaxed);
            if target > self.queue.capacity() {
                self.metrics.fault(INVALID_BUFFER);
                return;
            }
            let mut wait_periods = 2;
            if let Some(late) = self
                .late_frames
                .as_mut()
                .filter(|_| frames == MONITORING_PERIOD_FRAMES as usize && target == 2 * frames)
            {
                // Output before capture starts does not advance the input timeline.
                let Some(input_start_ns) = self
                    .metrics
                    .first_input_ns
                    .load(Ordering::Acquire)
                    .checked_sub(1)
                else {
                    return;
                };
                let Some(elapsed_ns) = self
                    .metrics
                    .timestamp_ns(started)
                    .checked_sub(input_start_ns)
                else {
                    return;
                };
                let elapsed_ns = u128::from(elapsed_ns);
                let rate = self.metrics.sample_rate as u128;
                let period = frames as u128 * 1_000_000_000;
                // The 440-frame DSP delay leaves two 20-frame periods for startup.
                let prime_deadline_ns = (2 * period).div_ceil(rate);
                let expired_periods =
                    (elapsed_ns.saturating_sub(prime_deadline_ns) * rate).div_ceil(period);
                let expired_frames =
                    usize::try_from(expired_periods * frames as u128).unwrap_or(usize::MAX);
                if self.prime_output_periods == 0 {
                    self.first_capture_pending = queued == 0;
                }
                self.prime_output_periods += 1;
                // A first capture already in flight shares this output period.
                // Leave one period of headroom for the offset between their starts.
                if self.first_capture_pending {
                    wait_periods = 1;
                }
                if elapsed_ns >= prime_deadline_ns {
                    wait_periods = 0;
                }
                let startup_limit = target.max(usize::from(self.prime_output_periods) * frames);
                // Account for expired positions even when capture has yet to publish them.
                *late = queued.saturating_sub(startup_limit).max(expired_frames);
            }
            if queued < target && self.prime_output_periods <= wait_periods {
                return;
            }
            self.primed = true;
        }
        if let Some(late) = &mut self.late_frames {
            // Every output period advances the monitoring timeline. Discard
            // samples that arrive after their scheduled playback position.
            let expired = queued.min(*late);
            for _ in 0..expired {
                self.queue.pop();
            }
            *late -= expired;
            queued -= expired;
        }
        let available = queued.min(frames);
        if available < frames {
            self.metrics.underruns.fetch_add(1, Ordering::Relaxed);
            if let Some(late) = &mut self.late_frames {
                *late = late.saturating_add(frames - available);
            } else {
                self.metrics.fault(UNDERRUN);
                return;
            }
        }
        let mut mono = [T::default(); 128];
        for chunk in data.chunks_mut(mono.len() * self.channels) {
            let count = chunk.len() / self.channels;
            mono[..count].fill(T::default());
            for (index, (frame, mono_sample)) in chunk
                .chunks_exact_mut(self.channels)
                .zip(&mut mono)
                .enumerate()
            {
                if index >= available {
                    break;
                }
                // The unique consumer checked availability and the producer only adds samples.
                let sample = self.queue.pop().unwrap_or_default();
                *mono_sample = sample;
                for &channel in &self.output_channels {
                    frame[channel - 1] = sample;
                }
            }
            meter(&mono[..count]);
        }
        let elapsed = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
        self.metrics
            .max_output_ns
            .fetch_max(elapsed, Ordering::Relaxed);
        if elapsed > frames as u64 * 1_000_000_000 / self.metrics.sample_rate as u64 {
            self.metrics.deadline_misses.fetch_add(1, Ordering::Relaxed);
        }
        self.metrics
            .played_frames
            .fetch_add(frames as u64, Ordering::Relaxed);
        self.metrics
            .queue_depth
            .store(self.queue.len(), Ordering::Relaxed);
    }
}

// Capture publishes the already processed mono signal to both outputs. Each output owns
// its consumer and converter; no device handles or DSP state cross callbacks.
struct PreviewTap {
    converter: crate::dsp::resample::RateConverter,
    queue: Producer<f32>,
    metrics: Arc<Metrics>,
}
impl PreviewTap {
    fn push(&mut self, sample: f64) {
        if !self.metrics.processing() {
            return;
        }
        let Self {
            converter,
            queue,
            metrics,
        } = self;
        converter.push(sample, |sample| {
            if !queue.push_block(&[sample as f32]) {
                metrics.overruns.fetch_add(1, Ordering::Relaxed);
                metrics.fault(OVERRUN);
            }
        });
    }
}
// Pull the nominally converted signal at the monitor clock. A filtered queue
// error steers the fractional read position without dropping or repeating frames.
struct PreviewPlayback {
    channels: usize,
    queue: Consumer<f32>,
    metrics: Arc<Metrics>,
    target: Option<usize>,
    filtered_error: f64,
    integral: f64,
    phase: f64,
    window: [f64; 4],
}

impl PreviewPlayback {
    fn new(channels: usize, queue: Consumer<f32>, metrics: Arc<Metrics>) -> Self {
        Self {
            channels,
            queue,
            metrics,
            target: None,
            filtered_error: 0.0,
            integral: 0.0,
            phase: 0.0,
            window: [0.0; 4],
        }
    }

    fn process<T: Sample>(&mut self, data: &mut [T]) {
        let started = Instant::now();
        data.fill(T::default());
        if !self.metrics.processing() || data.is_empty() {
            return;
        }
        if !data.len().is_multiple_of(self.channels) {
            self.metrics.fault(INVALID_BUFFER);
            return;
        }
        let frames = data.len() / self.channels;
        let _timer = CallbackTimer {
            metrics: &self.metrics,
            frames,
            started,
        };
        self.metrics
            .max_output_frames
            .fetch_max(frames, Ordering::Relaxed);
        self.metrics
            .observe_period(frames, self.metrics.output_period);
        // Acquire capture's queue publication before reading its reserve update.
        let queued = self.queue.len();
        let requested = frames.saturating_mul(2);
        let target = self
            .metrics
            .prime_frames
            .fetch_max(requested, Ordering::Relaxed)
            .max(requested);
        self.metrics.output_blocks.fetch_add(1, Ordering::Relaxed);
        self.metrics
            .last_output_ns
            .store(self.metrics.now_ns(), Ordering::Relaxed);
        self.metrics.queue_peak.fetch_max(queued, Ordering::Relaxed);
        self.metrics.queue_depth.store(queued, Ordering::Relaxed);
        // Leave room for capture to publish a burst while consumption waits
        // for priming, plus two samples for interpolation lookahead.
        if target.saturating_mul(2).saturating_add(2) > self.queue.capacity() {
            self.metrics.fault(INVALID_BUFFER);
            return;
        }
        let mut available = queued as f64 + 1.0 - self.phase;
        if self.target.is_none() {
            if queued < target + 2 {
                return;
            }
            let first = self.queue.pop().unwrap_or_default() as f64;
            self.window = [
                first,
                first,
                self.queue.pop().unwrap_or_default() as f64,
                self.queue.pop().unwrap_or_default() as f64,
            ];
            self.target = Some(target);
            available -= 3.0;
        }
        if self.target.is_some_and(|previous| target > previous) {
            // Refill without consuming any samples. Keep the interpolation window
            // and phase so the queued signal resumes at the same sample position.
            if available < target as f64 {
                return;
            }
            self.target = Some(target);
            self.filtered_error = 0.0;
        }
        let rate = self.metrics.sample_rate as f64;
        let period = frames as f64 / rate;
        let error = (available - target as f64) / rate;
        // Smooth the callback-period sawtooth over 100 ms. The integral supplies
        // the persistent clock offset, bounded to ±3000 ppm with the proportional term.
        self.filtered_error += (error - self.filtered_error) * period / (0.1 + period);
        const LIMIT: f64 = 0.003;
        self.integral = (self.integral + self.filtered_error * 2.0 * period).clamp(-LIMIT, LIMIT);
        let step = 1.0 + (4.0 * self.filtered_error + self.integral).clamp(-LIMIT, LIMIT);
        for frame in data.chunks_exact_mut(self.channels) {
            while self.phase >= 1.0 {
                let Some(sample) = self.queue.pop() else {
                    self.metrics.underruns.fetch_add(1, Ordering::Relaxed);
                    self.metrics.fault(UNDERRUN);
                    data.fill(T::default());
                    return;
                };
                let [_, a, b, c] = self.window;
                self.window = [a, b, c, sample as f64];
                self.phase -= 1.0;
            }
            let [previous, current, next, following] = self.window;
            let t = self.phase;
            let sample = if t == 0.0 {
                current
            } else {
                // Catmull–Rom interpolates the endpoints and their centered slopes.
                let a = 0.5 * (next - previous);
                let b = previous - 2.5 * current + 2.0 * next - 0.5 * following;
                let c = 0.5 * (following - previous) + 1.5 * (current - next);
                current + t * (a + t * (b + t * c))
            };
            frame.fill(T::from_normalized(sample));
            self.phase += step;
        }
        self.metrics
            .played_frames
            .fetch_add(frames as u64, Ordering::Relaxed);
        self.metrics
            .queue_depth
            .store(self.queue.len(), Ordering::Relaxed);
    }
}

fn preview_queue_layout(
    input_frames: usize,
    input: &StreamConfig,
    output_rate: u32,
    monitor_frames: usize,
    monitor: &StreamConfig,
) -> (usize, usize) {
    let reserve_for = |input_frames, monitor_frames: usize| {
        preview_input_reserve(
            input_frames,
            input.sample_rate,
            output_rate,
            monitor.sample_rate,
        )
        .max(monitor_frames * 2)
    };
    let reserve = reserve_for(input_frames, monitor_frames);
    // Size for an unannounced host-default period without making that the startup delay.
    let capacity_period = |frames, config: &StreamConfig| match config.buffer_size {
        cpal::BufferSize::Default => MAX_DSP_FRAMES.max(frames),
        cpal::BufferSize::Fixed(_) => frames,
    };
    let max_reserve = reserve_for(
        capacity_period(input_frames, input),
        capacity_period(monitor_frames, monitor),
    );
    let capacity = (reserve * 4 + 2)
        .max(max_reserve * 2 + 2)
        .max(32768)
        .next_power_of_two();
    (reserve, capacity)
}

fn native_path(format: SampleFormat, config: &StreamConfig) -> NativePath {
    NativePath {
        format: match format {
            SampleFormat::F32 => "f32",
            SampleFormat::I32 => "i32",
            SampleFormat::I16 => "i16",
            _ => "unsupported",
        },
        rate: config.sample_rate,
        frames: match config.buffer_size {
            cpal::BufferSize::Fixed(frames) => Some((frames, frames)),
            cpal::BufferSize::Default => None,
        },
    }
}

// CPAL invokes FnMut exclusively. Retain its DSP storage on the owner thread
// even if the host releases the callback from another thread.
struct CaptureOwner<I>(std::cell::UnsafeCell<InputCallback<I>>);
// SAFETY: the only accessor is the single, non-cloned CPAL input closure.
unsafe impl<I> Sync for CaptureOwner<I> {}
impl<I> CaptureOwner<I> {
    fn process(&self, data: &[I]) {
        // SAFETY: called only through the exclusive FnMut above.
        unsafe { (&mut *self.0.get())(data) };
    }
}

fn build_preview(
    device: &cpal::Device,
    format: SampleFormat,
    config: StreamConfig,
    source_rate: u32,
    layout: (usize, usize),
    signals: Arc<RunSignals>,
) -> Result<(cpal::Stream, PreviewTap, Arc<Metrics>)> {
    let (reserve, capacity) = layout;
    let (producer, consumer) = audio_queue::channel(capacity);
    let metrics = Arc::new(Metrics {
        signals: Some(signals),
        preview: true,
        output_period: native_path(format, &config).frames,
        ..Metrics::with_sample_rate(reserve, config.sample_rate)
    });
    let tap = PreviewTap {
        converter: crate::dsp::resample::RateConverter::new(source_rate, config.sample_rate)?,
        queue: producer,
        metrics: metrics.clone(),
    };
    let playback = PreviewPlayback::new(config.channels as usize, consumer, metrics.clone());
    let stream = match format {
        SampleFormat::F32 => preview_output::<f32>(device, config, playback)?,
        SampleFormat::I32 => preview_output::<i32>(device, config, playback)?,
        SampleFormat::I16 => preview_output::<i16>(device, config, playback)?,
        _ => return Err("Unsupported preview sample format".into()),
    };
    Ok((stream, tap, metrics))
}
fn preview_output<T: Sample + cpal::SizedSample>(
    device: &cpal::Device,
    config: StreamConfig,
    mut playback: PreviewPlayback,
) -> Result<cpal::Stream> {
    let errors = playback.metrics.clone();
    Ok(device.build_output_stream(
        config,
        move |data: &mut [T], _| playback.process(data),
        move |_| {
            errors.fault(DEVICE_ERROR);
        },
        Some(Duration::from_secs(5)),
    )?)
}

fn build_converted<I: Sample + cpal::SizedSample + Send + 'static>(
    prepared: Prepared,
    frames: u32,
    routing: &ChannelRouting,
    dsp: DspSettings,
    mute: Arc<crate::mute::Mute>,
    run: Arc<RunControl>,
) -> Result<Box<dyn AudioStream>> {
    match prepared.output_format {
        SampleFormat::F32 => build::<I, f32>(
            prepared,
            frames,
            routing,
            dsp,
            mute,
            run,
            AudioProcessor::process_into,
        ),
        SampleFormat::I32 => build::<I, i32>(
            prepared,
            frames,
            routing,
            dsp,
            mute,
            run,
            AudioProcessor::process_into,
        ),
        SampleFormat::I16 => build::<I, i16>(
            prepared,
            frames,
            routing,
            dsp,
            mute,
            run,
            AudioProcessor::process_into,
        ),
        _ => Err("Unsupported negotiated output sample format".into()),
    }
}

fn build<
    I: Sample + cpal::SizedSample + Send + 'static,
    O: Sample + cpal::SizedSample + Send + 'static,
>(
    prepared: Prepared,
    frames: u32,
    routing: &ChannelRouting,
    dsp: DspSettings,
    mute: Arc<crate::mute::Mute>,
    run: Arc<RunControl>,
    process_block: BlockProcessor<I, O>,
) -> Result<Box<dyn AudioStream>> {
    let (reserve, capacity) = queue_layout(
        frames as usize,
        prepared.input_config.sample_rate,
        prepared.output_config.sample_rate,
    );
    let (producer, consumer) = audio_queue::channel::<O>(capacity);
    let rate = prepared.configuration.sample_rate as u32;
    let mut route = Route {
        backend: crate::backend::BackendKind::Cpal,
        input: native_path(prepared.input_format, &prepared.input_config),
        main: native_path(prepared.output_format, &prepared.output_config),
        preview: None,
    };
    let metrics = Arc::new(Metrics {
        signals: Some(run.signals.clone()),
        input_period: route.input.frames,
        output_period: route.main.frames,
        ..Metrics::with_sample_rate(reserve, prepared.output_config.sample_rate)
    });
    let mut details = prepared.details;
    let (preview, preview_tap, preview_metrics) =
        if let Some((device, format, config, monitor_frames)) = prepared.preview {
            let layout = preview_queue_layout(
                frames as usize,
                &prepared.input_config,
                prepared.output_config.sample_rate,
                monitor_frames as usize,
                &config,
            );
            let path = native_path(format, &config);
            match build_preview(
                &device,
                format,
                config,
                prepared.output_config.sample_rate,
                layout,
                run.signals.clone(),
            ) {
                Ok((stream, tap, metrics)) => {
                    route.preview = Some(path);
                    (Some(stream), Some(tap), Some(metrics))
                }
                Err(error) => {
                    details.push_str(&format!("\nCPAL preview unavailable: {error}"));
                    (None, None, None)
                }
            }
        } else {
            (None, None, None)
        };
    if !run.allow_opening_call() {
        return Err(crate::backend::OpeningCancelled.into());
    }
    let output_channels = routing.output_channels.clone();
    let dsp = run.configure(dsp, rate, route, mute)?;
    let capture: InputCallback<I> = if prepared.input_config.sample_rate != rate
        || prepared.output_config.sample_rate != rate
    {
        let mut capture = ResampledCapture::<O> {
            input_channel: routing.input_channel,
            channels: prepared.input_config.channels as usize,
            input_rate: prepared.input_config.sample_rate,
            input_converter: crate::dsp::resample::RateConverter::new(
                prepared.input_config.sample_rate,
                rate,
            )?,
            output_converter: crate::dsp::resample::RateConverter::new(
                rate,
                prepared.output_config.sample_rate,
            )?,
            processor: AudioProcessor::<f64>::live(1, dsp),
            queue: producer,
            preview: preview_tap,
            metrics: metrics.clone(),
        };
        Box::new(move |data: &[I]| capture.process(data))
    } else {
        let mut capture = Capture {
            input_channel: routing.input_channel,
            process_block,
            processor: AudioProcessor::live(frames as usize, dsp),
            mono: vec![I::default(); frames as usize],
            processed: vec![O::default(); frames as usize],
            channels: prepared.input_config.channels as usize,
            queue: producer,
            preview: preview_tap,
            metrics: metrics.clone(),
        };
        Box::new(move |data: &[I]| capture.process(data))
    };
    let mut playback = Playback {
        output_channels,
        channels: prepared.output_config.channels as usize,
        queue: consumer,
        metrics: metrics.clone(),
        primed: false,
        prime_output_periods: 0,
        first_capture_pending: false,
        late_frames: (rate == 48_000
            && preserve_monitoring_timeline(&prepared.input_config, &prepared.output_config))
        .then_some(0),
        // A host can supply a larger period than requested even for fixed buffers.
        observe_input_period: prepared.input_config.sample_rate == rate
            && prepared.output_config.sample_rate == rate
            && matches!(
                (&prepared.input_config.buffer_size, &prepared.output_config.buffer_size),
                (cpal::BufferSize::Fixed(input), cpal::BufferSize::Fixed(output))
                    if input == output && *input <= 128
            ),
    };
    let errors = metrics.clone();
    if !run.allow_opening_call() {
        return Err(crate::backend::OpeningCancelled.into());
    }
    let output = match prepared.output.build_output_stream(
        prepared.output_config,
        move |data: &mut [O], _| playback.process(data),
        move |_| {
            errors.fault(DEVICE_ERROR);
        },
        Some(Duration::from_secs(5)),
    ) {
        Ok(stream) => stream,
        Err(error) => {
            run.stop();
            return Err(error.into());
        }
    };
    let capture = Arc::new(CaptureOwner(std::cell::UnsafeCell::new(capture)));
    let callback_capture = capture.clone();
    let errors = metrics.clone();
    if !run.allow_opening_call() {
        return Err(crate::backend::OpeningCancelled.into());
    }
    let input = match prepared.input.build_input_stream(
        prepared.input_config,
        move |data: &[I], _| callback_capture.process(data),
        move |_| {
            errors.fault(DEVICE_ERROR);
        },
        Some(Duration::from_secs(5)),
    ) {
        Ok(stream) => stream,
        Err(error) => {
            run.stop();
            while Arc::strong_count(&capture) != 1 {
                std::thread::sleep(Duration::from_millis(1));
            }
            return Err(error.into());
        }
    };
    Ok(Box::new(CpalStream {
        run,
        capture: Some(capture),
        preview,
        preview_metrics,
        output: Some(output),
        input: Some(input),
        metrics,
        details,
        configuration: prepared.configuration,
        capacity,
        started: false,
        running: false,
        started_at: None,
    }))
}

struct CpalStream {
    run: Arc<RunControl>,
    capture: Option<Arc<dyn Send + Sync>>,
    configuration: crate::backend::AudioConfiguration,
    output: Option<cpal::Stream>,
    preview: Option<cpal::Stream>,
    preview_metrics: Option<Arc<Metrics>>,
    input: Option<cpal::Stream>,
    metrics: Arc<Metrics>,
    details: String,
    capacity: usize,
    started: bool,
    running: bool,
    started_at: Option<Instant>,
}
// Take a separate permit immediately before each potentially blocking driver call.
fn play_sequence(
    run: &RunControl,
    preview: Option<impl FnOnce()>,
    main: impl FnOnce() -> Result<()>,
    input: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    if let Some(preview) = preview {
        if !run.allow_opening_call() {
            return Ok(false);
        }
        preview();
    }
    if !run.allow_opening_call() {
        return Ok(false);
    }
    main()?;
    if !run.allow_opening_call() {
        return Ok(false);
    }
    input()?;
    Ok(true)
}

fn close_playback<S>(preview: &mut Option<S>, input: &mut Option<S>, output: &mut Option<S>) {
    preview.take();
    input.take();
    output.take();
}

impl AudioStream for CpalStream {
    fn configuration(&self) -> crate::backend::AudioConfiguration {
        self.configuration.clone()
    }
    fn details(&self) -> String {
        let mut details = self.details.clone();
        if let Some(metrics) = &self.preview_metrics {
            let faults = metrics.faults.load(Ordering::Relaxed);
            if faults != 0 {
                details.push_str(&format!("\nCPAL preview stopped (flags 0x{faults:x}: underrun=1, overrun=2, invalid buffer=4, device error=8, callback timeout=16)."));
            }
        }
        details
    }
    fn start(&mut self) -> Result<()> {
        if self.started {
            return Err("Open a new CPAL stream after stopping".into());
        }
        let (Some(output), Some(input)) = (&self.output, &self.input) else {
            return Err("CPAL stream has been released; open a new stream".into());
        };
        self.started = true;
        self.metrics.active.store(true, Ordering::Release);
        let preview = self.preview.is_some().then_some(|| {
            if let Some(metrics) = &self.preview_metrics {
                if let Some(signals) = &metrics.signals {
                    signals.enable_preview();
                }
                metrics.active.store(true, Ordering::Release);
            }
            if let Err(error) = self.preview.as_ref().unwrap().play() {
                if let Some(metrics) = &self.preview_metrics {
                    metrics.active.store(false, Ordering::Release);
                    if let Some(signals) = &metrics.signals {
                        signals.disable_preview();
                    }
                }
                self.preview.take();
                self.details
                    .push_str(&format!("\nCPAL preview could not start: {error}"));
            }
        });
        let started = play_sequence(
            &self.run,
            preview,
            || {
                crate::spectrum::set_sample_rate(self.metrics.sample_rate);
                Ok(output.play()?)
            },
            || Ok(input.play()?),
        )?;
        if !started {
            return Ok(());
        }
        self.running = true;
        self.started_at = Some(Instant::now());
        Ok(())
    }
    fn stop(&mut self) -> Result<()> {
        self.run.stop();
        self.metrics.active.store(false, Ordering::Release);
        // Some ALSA devices cannot pause. Dropping both streams works on every
        // CPAL host and joins/releases callbacks before their storage is freed.
        self.running = false;
        if let Some(metrics) = &self.preview_metrics {
            metrics.active.store(false, Ordering::Release);
        }
        close_playback(&mut self.preview, &mut self.input, &mut self.output);
        if let Some(owner) = &self.capture {
            while Arc::strong_count(owner) != 1 {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        Ok(())
    }
    fn release_processing(&mut self) {
        self.capture.take();
    }
    fn blocks(&self) -> u64 {
        self.metrics.input_blocks.load(Ordering::Relaxed)
    }
    fn has_playback(&self) -> bool {
        self.metrics.played_frames.load(Ordering::Relaxed) > 0
    }
    fn telemetry(&self) -> crate::backend::AudioTelemetry {
        let metrics = &self.metrics;
        crate::backend::AudioTelemetry {
            blocks: self.blocks(),
            nonzero_samples: metrics.nonzero.load(Ordering::Relaxed),
            max_callback_us: metrics
                .max_input_ns
                .load(Ordering::Relaxed)
                .max(metrics.max_output_ns.load(Ordering::Relaxed))
                as f64
                / 1000.0,
            deadline_misses: metrics.deadline_misses.load(Ordering::Relaxed),
            fault_flags: metrics.faults.load(Ordering::Relaxed),
            output_blocks: Some(metrics.output_blocks.load(Ordering::Relaxed)),
            underruns: Some(metrics.underruns.load(Ordering::Relaxed)),
            overruns: Some(metrics.overruns.load(Ordering::Relaxed)),
            queue_frames: Some(metrics.queue_depth.load(Ordering::Relaxed)),
            observed_input_frames: Some(metrics.max_input_frames.load(Ordering::Relaxed)),
            observed_output_frames: Some(metrics.max_output_frames.load(Ordering::Relaxed)),
            queue_peak_frames: Some(metrics.queue_peak.load(Ordering::Relaxed)),
            startup_queue_frames: Some(metrics.prime_frames.load(Ordering::Relaxed)),
            queue_capacity_frames: Some(self.capacity),
            max_input_callback_us: Some(
                metrics.max_input_ns.load(Ordering::Relaxed) as f64 / 1000.0,
            ),
            max_output_callback_us: Some(
                metrics.max_output_ns.load(Ordering::Relaxed) as f64 / 1000.0,
            ),
            ..crate::backend::AudioTelemetry::default()
        }
    }
    fn latency_ms(&self) -> Result<(Option<f64>, Option<f64>)> {
        Ok((None, None))
    }
    fn summary(&self) -> String {
        let m = &self.metrics;
        let preview = self.preview_metrics.as_ref().map(|p| format!(
            "\nPreview callbacks={}; queue now/peak={}/{} frames ({:.3} ms queued); underruns={}; overruns={}; fault flags=0x{:x}",
            p.output_blocks.load(Ordering::Relaxed), p.queue_depth.load(Ordering::Relaxed),
            p.queue_peak.load(Ordering::Relaxed),
            p.queue_depth.load(Ordering::Relaxed) as f64 * 1000.0 / p.sample_rate as f64,
            p.underruns.load(Ordering::Relaxed), p.overruns.load(Ordering::Relaxed),
            p.faults.load(Ordering::Relaxed))).unwrap_or_default();
        format!("CPAL input/output callbacks={}/{}; nonzero input samples={}; max input/output callback={:.3}/{:.3} us; deadline misses={}; observed max input/output period={}/{} frames; queue now/peak={}/{} frames; underruns={}; overruns={}; fault flags=0x{:x}\n{}",
            self.blocks(), m.output_blocks.load(Ordering::Relaxed), m.nonzero.load(Ordering::Relaxed),
            m.max_input_ns.load(Ordering::Relaxed) as f64 / 1000.0, m.max_output_ns.load(Ordering::Relaxed) as f64 / 1000.0, m.deadline_misses.load(Ordering::Relaxed),
            m.max_input_frames.load(Ordering::Relaxed), m.max_output_frames.load(Ordering::Relaxed),
            m.queue_depth.load(Ordering::Relaxed), m.queue_peak.load(Ordering::Relaxed),
            m.underruns.load(Ordering::Relaxed), m.overruns.load(Ordering::Relaxed), m.faults.load(Ordering::Relaxed), self.details() + &preview)
    }
    fn latency_summary(&self) -> Result<String> {
        let target = self.metrics.prime_frames.load(Ordering::Relaxed);
        let queued = self.metrics.queue_depth.load(Ordering::Relaxed);
        let metadata = self.run.metadata();
        let (latency, neutral) = metadata.as_ref().map_or((0, 0), |(_, _, meta)| {
            (meta.active_samples, meta.neutral_samples)
        });
        Ok(format!("CPAL driver latency unavailable through this adapter; queue startup target={target} frames ({:.3} ms), queued snapshot={queued} frames ({:.3} ms), capacity={} frames; active DSP={latency} samples ({:.3} ms), neutral DSP={neutral} samples; rate-converter delay is listed in configuration details. Hardware round-trip latency is unmeasured. Preview clock drift is corrected; the primary input/output clocks are unadjusted.",
            target as f64 * 1000.0 / self.metrics.sample_rate as f64, queued as f64 * 1000.0 / self.metrics.sample_rate as f64, self.capacity,
            latency as f64 * 1000.0 / self.configuration.sample_rate))
    }
    fn check_events(&self) -> Result<()> {
        if let Some(metrics) = &self.preview_metrics {
            if self.running
                && metrics.processing()
                && self
                    .started_at
                    .is_some_and(|time| time.elapsed() > Duration::from_secs(2))
                && metrics
                    .now_ns()
                    .saturating_sub(metrics.last_output_ns.load(Ordering::Relaxed))
                    > 2_000_000_000
            {
                metrics.fault(CALLBACK_TIMEOUT);
            }
        }
        let faults = self.metrics.faults.load(Ordering::Relaxed);
        if faults != 0 {
            return Err(format!("CPAL audio stopped (flags 0x{faults:x}: underrun=1,overrun=2,invalid buffer=4,device error=8). Check device connection, period and input/output clock drift; restart after adjusting settings.").into());
        }
        if self.running
            && self
                .started_at
                .is_some_and(|time| time.elapsed() > Duration::from_secs(2))
        {
            let now = self.metrics.now_ns();
            if now.saturating_sub(self.metrics.last_input_ns.load(Ordering::Relaxed))
                > 2_000_000_000
                || now.saturating_sub(self.metrics.last_output_ns.load(Ordering::Relaxed))
                    > 2_000_000_000
            {
                self.metrics.fault(CALLBACK_TIMEOUT);
                return Err("No CPAL input or output callbacks for 2 seconds".into());
            }
        }
        Ok(())
    }
    fn check_test_result(&self) -> Result<()> {
        self.check_events()?;
        if self.blocks() == 0 || self.metrics.output_blocks.load(Ordering::Relaxed) == 0 {
            return Err("No CPAL input/output callbacks observed".into());
        }
        if !self.has_playback() {
            return Err("No processed samples reached CPAL output; queue was still priming".into());
        }
        if self.metrics.deadline_misses.load(Ordering::Relaxed) != 0 {
            return Err("CPAL test had callback deadline misses".into());
        }
        Ok(())
    }
}
impl Drop for CpalStream {
    fn drop(&mut self) {
        // Both closures own their buffers and queue endpoints until CPAL drops the streams.
        let _ = self.stop();
    }
}

#[cfg(all(test, not(debug_assertions)))]
pub(crate) fn render_profile(
    route: Route,
    settings: DspSettings,
    source: &[f64],
    transition: Option<(usize, DspSettings)>,
) -> Vec<Vec<f64>> {
    const FRAMES: usize = 512;
    const RATE: u32 = 48_000;
    assert!(source.len().is_multiple_of(FRAMES));
    let options = crate::cli::Options::default();
    let run = RunControl::new(&options).unwrap();
    let dsp = run
        .configure(settings, RATE, route, crate::mute::Mute::shared())
        .unwrap();
    let (initial, capacity) = queue_layout(FRAMES, RATE, RATE);
    let metrics = Arc::new(Metrics {
        signals: Some(run.signals.clone()),
        input_period: route.input.frames,
        output_period: route.main.frames,
        ..Metrics::with_sample_rate(initial, RATE)
    });
    metrics.active.store(true, Ordering::Release);
    let (queue, consumer) = audio_queue::channel(capacity);
    let monitor = route.preview.map(|path| {
        let config = StreamConfig {
            channels: 2,
            sample_rate: RATE,
            buffer_size: cpal::BufferSize::Fixed(FRAMES as u32),
        };
        let (initial, capacity) = preview_queue_layout(FRAMES, &config, RATE, FRAMES, &config);
        let (send, receive) = audio_queue::channel(capacity);
        let metrics = Arc::new(Metrics {
            signals: Some(run.signals.clone()),
            preview: true,
            output_period: path.frames,
            ..Metrics::with_sample_rate(initial, RATE)
        });
        metrics.active.store(true, Ordering::Release);
        run.signals.enable_preview();
        let tap = PreviewTap {
            converter: crate::dsp::resample::RateConverter::new(RATE, RATE).unwrap(),
            queue: send,
            metrics: metrics.clone(),
        };
        (tap, PreviewPlayback::new(2, receive, metrics))
    });
    let (tap, mut monitor) =
        monitor.map_or((None, None), |(tap, playback)| (Some(tap), Some(playback)));
    let mut capture = Capture {
        input_channel: 1,
        processor: AudioProcessor::live(FRAMES, dsp),
        process_block: AudioProcessor::process_block,
        mono: vec![0.0f32; FRAMES],
        processed: vec![0.0; FRAMES],
        channels: 1,
        queue,
        preview: tap,
        metrics: metrics.clone(),
    };
    let mut playback = Playback {
        output_channels: vec![1, 3],
        channels: 3,
        queue: consumer,
        metrics: metrics.clone(),
        primed: false,
        prime_output_periods: 0,
        first_capture_pending: false,
        late_frames: None,
        observe_input_period: false,
    };
    assert!(run.publish_running(|| {}));
    let mut input = [0.0; FRAMES];
    let mut main_frame = [0.0; FRAMES * 3];
    let mut preview_frame = [0.0; FRAMES * 2];
    let mut main = Vec::with_capacity(source.len());
    let mut preview = Vec::with_capacity(source.len());
    let mut transition = transition;
    let mut change = None;
    // Drain the initial queue reserve using silence on the same callback schedule.
    for (index, block) in source
        .chunks_exact(FRAMES)
        .chain([&[0.0; FRAMES][..]; 3])
        .enumerate()
    {
        if transition
            .as_ref()
            .is_some_and(|(offset, _)| *offset == index * FRAMES)
        {
            change = Some(run.test_publish(transition.take().unwrap().1));
        }
        for (out, sample) in input.iter_mut().zip(block) {
            *out = *sample as f32;
        }
        capture.process(&input);
        playback.process_with_meter(&mut main_frame, |_| {});
        if playback.primed && main.len() < source.len() {
            for frame in main_frame.chunks_exact(3) {
                assert_eq!(frame[0], frame[2]);
                assert_eq!(frame[1], 0.0);
                main.push(f64::from(frame[0]));
            }
        }
        if let Some(monitor) = &mut monitor {
            monitor.process(&mut preview_frame);
            if monitor.target.is_some() && preview.len() < source.len() {
                for frame in preview_frame.chunks_exact(2) {
                    assert_eq!(frame[0], frame[1]);
                    preview.push(f64::from(frame[0]));
                }
            }
        }
    }
    assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    assert_eq!(main.len(), source.len());
    if let Some(change) = change {
        run.maintain(false, None);
        assert!(run
            .apply_result(change.revision)
            .is_some_and(|(ack, done)| ack.applied && done));
    }
    if let Some(monitor) = monitor {
        assert_eq!(monitor.metrics.faults.load(Ordering::Relaxed), 0);
        assert_eq!(preview.len(), source.len());
        vec![main, preview]
    } else {
        vec![main]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Options;

    #[test]
    fn audio_hosts_always_include_the_default_host() {
        let hosts = audio_hosts();
        assert!(!hosts.is_empty());
        assert_eq!(hosts[0].id(), cpal::default_host().id());
        #[cfg(all(windows, feature = "asio"))]
        {
            assert!(
                hosts.iter().any(|host| host.id() == cpal::HostId::Asio),
                "Windows ASIO feature should expose CPAL's ASIO host"
            );
        }
        #[cfg(not(all(windows, feature = "asio")))]
        {
            assert_eq!(hosts.len(), 1);
        }
    }

    #[test]
    fn asio_driver_compatibility_accepts_empty_selection() {
        assert!(ensure_asio_driver_compatible(&[]).is_ok());
    }

    fn sample_tick(metrics: &Metrics, tick: usize) -> Instant {
        metrics.origin
            + std::time::Duration::from_nanos(
                (tick as u64 * 1_000_000_000).div_ceil(metrics.sample_rate as u64),
            )
    }

    fn live_capture_fixture(
        input_rate: u32,
        main_rate: u32,
        preview: bool,
    ) -> (Arc<RunControl>, crate::live_dsp::LiveDsp, DspSettings) {
        let options = Options {
            voice_enabled: false,
            ..Options::default()
        };
        let path = |rate, format| NativePath {
            format,
            rate,
            frames: Some((1, 256)),
        };
        let route = Route {
            backend: crate::backend::BackendKind::Cpal,
            input: path(input_rate, "f32"),
            main: path(
                main_rate,
                if input_rate == main_rate {
                    "i16"
                } else {
                    "f32"
                },
            ),
            preview: preview.then(|| path(main_rate, "f32")),
        };
        let run = RunControl::test_with_profiles(&options, RATE, &[route]);
        let dsp = run
            .configure((&options).into(), RATE, route, crate::mute::Mute::shared())
            .unwrap();
        assert!(run.publish_running(|| {}));
        let mut candidate = DspSettings::from(&options);
        candidate.pitch.semitones = 1.0;
        (run, dsp, candidate)
    }

    #[test]
    fn cpal_session_distinguishes_main_stall_from_live_timeout_with_no_dsp_samples() {
        use crate::{
            backend::{AudioConfiguration, BackendKind},
            session::{AudioInfo, AudioLog},
        };
        use std::{
            cell::RefCell,
            sync::{mpsc, Mutex},
        };

        enum Step {
            Advance,
            StallMain,
            NoDspSample,
        }
        struct Probe {
            stream: CpalStream,
            capture: RefCell<ResampledCapture<f32>>,
            playback: RefCell<Playback<f32>>,
            rendezvous: mpsc::SyncSender<()>,
            commands: mpsc::Receiver<Step>,
            callbacks: std::cell::Cell<usize>,
        }
        impl AudioStream for Probe {
            fn configuration(&self) -> AudioConfiguration {
                self.stream.configuration()
            }
            fn start(&mut self) -> Result<()> {
                self.stream.metrics.active.store(true, Ordering::Release);
                self.stream.running = true;
                self.stream.started_at = Some(self.stream.metrics.origin);
                // Prime the input converter. The next single-frame callback
                // at 96 kHz will consume input without producing a DSP sample.
                self.capture.get_mut().process(&[0.25]);
                Ok(())
            }
            fn stop(&mut self) -> Result<()> {
                self.stream.stop()
            }
            fn details(&self) -> String {
                self.stream.details()
            }
            fn blocks(&self) -> u64 {
                self.stream.blocks()
            }
            fn telemetry(&self) -> crate::backend::AudioTelemetry {
                self.stream.telemetry()
            }
            fn latency_ms(&self) -> Result<(Option<f64>, Option<f64>)> {
                self.stream.latency_ms()
            }
            fn summary(&self) -> String {
                self.stream.summary()
            }
            fn latency_summary(&self) -> Result<String> {
                self.stream.latency_summary()
            }
            fn check_test_result(&self) -> Result<()> {
                Ok(())
            }
            fn check_events(&self) -> Result<()> {
                let calls = self.callbacks.get();
                self.callbacks.set(calls + 1);
                if calls == 0 {
                    self.playback
                        .borrow_mut()
                        .process_with_meter(&mut [0.0f32], |_| {});
                    return self.stream.check_events();
                }
                self.rendezvous.send(()).unwrap();
                let command = self.commands.recv_timeout(Duration::from_secs(2)).unwrap();
                let emitted = self.playback.borrow().queue.len();
                let input_blocks = self.stream.blocks();
                if matches!(command, Step::Advance) {
                    self.capture.borrow_mut().process(&[0.25; 2]);
                    assert_eq!(self.playback.borrow().queue.len(), emitted + 1);
                } else {
                    self.capture.borrow_mut().process(&[0.25]);
                    assert_eq!(self.playback.borrow().queue.len(), emitted);
                }
                assert_eq!(self.stream.blocks(), input_blocks + 1);
                match command {
                    Step::StallMain => self
                        .stream
                        .metrics
                        .last_output_ns
                        .store(0, Ordering::Relaxed),
                    Step::Advance | Step::NoDspSample => self
                        .playback
                        .borrow_mut()
                        .process_with_meter(&mut [0.0f32], |_| {}),
                }
                self.stream.check_events()
            }
        }

        for main_stalled in [true, false] {
            let options = Options {
                voice_enabled: false,
                ..Options::default()
            };
            let path = |rate| NativePath {
                format: "f32",
                rate,
                frames: Some((1, 256)),
            };
            let route = Route {
                backend: BackendKind::Cpal,
                input: path(96_000),
                main: path(RATE),
                preview: None,
            };
            let run = RunControl::test_with_profiles(&options, RATE, &[route]);
            let controller = run.clone();
            let (rendezvous, tick) = mpsc::sync_channel(0);
            let (advance, commands) = mpsc::sync_channel(0);
            let metrics = Arc::new(Metrics {
                signals: Some(run.signals.clone()),
                input_period: route.input.frames,
                output_period: route.main.frames,
                origin: Instant::now() - Duration::from_secs(3),
                ..Metrics::new(4)
            });
            let observed = metrics.clone();
            let worker = std::thread::spawn(move || {
                let (queue, consumer) = audio_queue::channel(512);
                let dsp = controller
                    .configure((&options).into(), RATE, route, crate::mute::Mute::shared())
                    .unwrap();
                let stream = CpalStream {
                    run: controller.clone(),
                    capture: None,
                    input: None,
                    output: None,
                    preview: None,
                    preview_metrics: None,
                    configuration: AudioConfiguration {
                        device: "fake".into(),
                        output_device: "fake".into(),
                        sample_rate: RATE as f64,
                        inputs: 1,
                        outputs: 1,
                    },
                    metrics: metrics.clone(),
                    details: String::new(),
                    capacity: 512,
                    started: true,
                    running: false,
                    started_at: None,
                };
                let mut probe = Probe {
                    stream,
                    capture: RefCell::new(ResampledCapture {
                        input_channel: 1,
                        channels: 1,
                        input_rate: 96_000,
                        input_converter: crate::dsp::resample::RateConverter::new(96_000, RATE)
                            .unwrap(),
                        output_converter: crate::dsp::resample::RateConverter::new(RATE, RATE)
                            .unwrap(),
                        processor: AudioProcessor::live(1, dsp),
                        queue,
                        preview: None,
                        metrics: metrics.clone(),
                    }),
                    playback: RefCell::new(Playback {
                        output_channels: vec![1],
                        channels: 1,
                        queue: consumer,
                        metrics,
                        primed: false,
                        prime_output_periods: 0,
                        first_capture_pending: false,
                        late_frames: None,
                        observe_input_period: false,
                    }),
                    rendezvous,
                    commands,
                    callbacks: std::cell::Cell::new(0),
                };
                let info = Mutex::new(AudioInfo::default());
                let result = crate::session::run_stream(
                    &mut probe,
                    &options,
                    &controller,
                    crate::session::StreamState {
                        status: &Mutex::new(String::new()),
                        info: &info,
                        log: &Mutex::new(AudioLog::default()),
                        logging: &AtomicBool::new(false),
                    },
                    BackendKind::Cpal,
                );
                result.unwrap_err().to_string()
            });
            tick.recv_timeout(Duration::from_secs(1)).unwrap();
            advance.send(Step::Advance).unwrap();
            tick.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(observed.input_blocks.load(Ordering::Relaxed), 2);
            assert_eq!(observed.output_blocks.load(Ordering::Relaxed), 2);
            let mut settings = DspSettings::from(&Options {
                voice_enabled: false,
                ..Options::default()
            });
            settings.pitch.semitones = 3.0;
            let published_at = Instant::now();
            let update = run.test_publish(settings);
            if !main_stalled {
                run.test_age_publication(Duration::from_secs(3));
            }
            advance
                .send(if main_stalled {
                    Step::StallMain
                } else {
                    Step::NoDspSample
                })
                .unwrap();
            let reason = worker.join().unwrap();
            if main_stalled {
                assert!(published_at.elapsed() < Duration::from_secs(2));
            }
            assert!(run.closed());
            assert_eq!(observed.input_blocks.load(Ordering::Relaxed), 3);
            assert_eq!(
                observed.faults.load(Ordering::Relaxed),
                if main_stalled { CALLBACK_TIMEOUT } else { 0 }
            );
            assert_eq!(
                reason,
                if main_stalled {
                    "No CPAL input or output callbacks for 2 seconds"
                } else {
                    "Live DSP transition timed out"
                }
            );
            assert!(!run.apply_result(update.revision).unwrap().0.applied);
        }
    }

    #[test]
    fn cpal_session_stop_during_first_play_drops_all_streams_without_later_calls() {
        use crate::backend::AudioConfiguration;
        use std::sync::mpsc;

        struct Stream(mpsc::Sender<&'static str>, &'static str);
        impl Drop for Stream {
            fn drop(&mut self) {
                self.0.send(self.1).unwrap();
            }
        }

        struct Probe {
            run: Arc<RunControl>,
            started: mpsc::SyncSender<&'static str>,
            resume: mpsc::Receiver<()>,
            preview: Option<Stream>,
            input: Option<Stream>,
            main: Option<Stream>,
        }
        impl AudioStream for Probe {
            fn configuration(&self) -> AudioConfiguration {
                AudioConfiguration {
                    device: "fake".into(),
                    output_device: "fake".into(),
                    sample_rate: 48_000.0,
                    inputs: 1,
                    outputs: 1,
                }
            }
            fn start(&mut self) -> Result<()> {
                let first = |name| {
                    self.started.send(name).unwrap();
                    self.resume.recv().unwrap();
                };
                assert!(!play_sequence(
                    &self.run,
                    self.preview.as_ref().map(|_| || first("preview")),
                    || {
                        assert!(self.preview.is_none(), "main play after preview Stop");
                        first("main");
                        Ok(())
                    },
                    || panic!("input play after Stop"),
                )?);
                Ok(())
            }
            fn stop(&mut self) -> Result<()> {
                close_playback(&mut self.preview, &mut self.input, &mut self.main);
                Ok(())
            }
            fn details(&self) -> String {
                String::new()
            }
            fn blocks(&self) -> u64 {
                0
            }
            fn telemetry(&self) -> crate::backend::AudioTelemetry {
                Default::default()
            }
            fn latency_ms(&self) -> Result<(Option<f64>, Option<f64>)> {
                panic!("initial latency after Stop")
            }
            fn summary(&self) -> String {
                String::new()
            }
            fn latency_summary(&self) -> Result<String> {
                Ok(String::new())
            }
            fn check_events(&self) -> Result<()> {
                Ok(())
            }
            fn check_test_result(&self) -> Result<()> {
                unreachable!()
            }
        }

        for has_preview in [false, true] {
            let options = Options::default();
            let run = RunControl::new(&options).unwrap();
            let controller = run.clone();
            let (started, first) = mpsc::sync_channel(0);
            let (resume, wait) = mpsc::sync_channel(0);
            let (stream_drop, closed) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let mut probe = Probe {
                    run: controller.clone(),
                    started,
                    resume: wait,
                    preview: has_preview.then(|| Stream(stream_drop.clone(), "preview")),
                    input: Some(Stream(stream_drop.clone(), "input")),
                    main: Some(Stream(stream_drop, "main")),
                };
                let info = std::sync::Mutex::new(crate::session::AudioInfo::default());
                crate::session::run_stream(
                    &mut probe,
                    &options,
                    &controller,
                    crate::session::StreamState {
                        status: &std::sync::Mutex::new(String::new()),
                        info: &info,
                        log: &std::sync::Mutex::new(crate::session::AudioLog::default()),
                        logging: &AtomicBool::new(false),
                    },
                    crate::backend::BackendKind::Cpal,
                )
                .unwrap();
                assert_eq!(info.lock().unwrap().phase, "stopped");
            });
            let expected_first = if has_preview { "preview" } else { "main" };
            assert_eq!(
                first.recv_timeout(Duration::from_secs(1)).unwrap(),
                expected_first
            );
            run.stop();
            run.observation(|phase, handle, _, _, _| {
                assert_eq!(phase, "stopping");
                assert!(handle.is_none());
            });
            resume.send(()).unwrap();
            worker.join().unwrap();
            let expected_closed = if has_preview {
                vec!["preview", "input", "main"]
            } else {
                vec!["input", "main"]
            };
            assert_eq!(closed.into_iter().collect::<Vec<_>>(), expected_closed);
        }
    }

    #[test]
    fn cpal_chunk_and_converter_sample_mute_ramps_match_unsliced_references() {
        use crate::{backend::BackendKind, live_dsp::assert_mute_overlap_at_backend_boundary};

        for unit in [64, 1] {
            assert_mute_overlap_at_backend_boundary(
                BackendKind::Cpal,
                unit,
                |run, dsp, actual: &mut [f32]| {
                    let (queue, mut output) = audio_queue::channel(512);
                    let metrics = Arc::new(Metrics {
                        signals: Some(run.signals.clone()),
                        ..Metrics::new(0)
                    });
                    metrics.active.store(true, Ordering::Release);
                    if unit == 1 {
                        let mut capture = ResampledCapture {
                            input_channel: 1,
                            channels: 1,
                            input_rate: RATE,
                            input_converter: crate::dsp::resample::RateConverter::new(RATE, RATE)
                                .unwrap(),
                            output_converter: crate::dsp::resample::RateConverter::new(RATE, RATE)
                                .unwrap(),
                            processor: AudioProcessor::live(1, dsp),
                            queue,
                            preview: None,
                            metrics,
                        };
                        capture.process(&[0.25f32; 512]);
                    } else {
                        let mut capture = Capture {
                            input_channel: 1,
                            channels: 1,
                            processor: AudioProcessor::live(unit, dsp),
                            process_block: AudioProcessor::process_block,
                            mono: vec![0.0f32; unit],
                            processed: vec![0.0; unit],
                            queue,
                            preview: None,
                            metrics,
                        };
                        capture.process(&[0.25; 512]);
                    }
                    assert_eq!(output.len(), actual.len());
                    for sample in actual {
                        *sample = output.pop().unwrap();
                    }
                },
            );
        }
    }

    #[test]
    fn rejected_first_sample_does_not_reach_main_preview_or_converter() {
        use crate::live_dsp::RtPoint;

        for resampled in [false, true] {
            let input_rate = if resampled { 96_000 } else { RATE };
            let main_rate = if resampled { 32_000 } else { RATE };
            let (run, mut dsp, candidate) = live_capture_fixture(input_rate, main_rate, false);
            dsp.at = |point, signals| {
                if point == RtPoint::Commit {
                    signals.fault();
                }
            };
            let (queue, main) = audio_queue::channel::<f32>(512);
            let (preview_queue, preview) = audio_queue::channel::<f32>(512);
            let preview_metrics = Arc::new(Metrics::new(0));
            preview_metrics.active.store(true, Ordering::Release);
            let preview_tap = Some(PreviewTap {
                converter: crate::dsp::resample::RateConverter::new(main_rate, main_rate).unwrap(),
                queue: preview_queue,
                metrics: preview_metrics,
            });
            let metrics = Arc::new(Metrics {
                signals: Some(run.signals.clone()),
                input_period: Some((1, 256)),
                ..Metrics::with_sample_rate(0, main_rate)
            });
            metrics.active.store(true, Ordering::Release);
            let change = run.test_publish(candidate);
            if resampled {
                let mut capture = ResampledCapture {
                    input_channel: 1,
                    channels: 1,
                    input_rate,
                    input_converter: crate::dsp::resample::RateConverter::new(input_rate, RATE)
                        .unwrap(),
                    output_converter: crate::dsp::resample::RateConverter::new(RATE, main_rate)
                        .unwrap(),
                    processor: AudioProcessor::live(1, dsp),
                    queue,
                    preview: preview_tap,
                    metrics,
                };
                capture.process(&[0.25; 256]);
                capture.process(&[0.25; 32]);
                let count = capture.output_converter.next_input_output_count();
                assert_eq!((main.len(), preview.len(), count), (96, 96, 1));
                capture.process(&[0.25; 32]);
                assert_eq!(
                    (
                        main.len(),
                        preview.len(),
                        capture.output_converter.next_input_output_count()
                    ),
                    (96, 96, count)
                );
            } else {
                let mut capture = Capture {
                    input_channel: 1,
                    channels: 1,
                    processor: AudioProcessor::live(256, dsp),
                    process_block: AudioProcessor::process_block,
                    mono: vec![0.0f32; 256],
                    processed: vec![0.0; 256],
                    queue,
                    preview: preview_tap,
                    metrics,
                };
                capture.process(&[0.25; 256]);
                assert_eq!((main.len(), preview.len()), (0, 0));
            }
            assert!(run.maintain(false, None).is_some());
            run.maintain(true, Some("fault at first sample commit"));
            assert!(!run.apply_result(change.revision).unwrap().0.applied);
        }
    }

    #[test]
    fn main_and_preview_period_revoke_before_reserve_publish_and_acquire() {
        for preview in [false, true] {
            for ordering in 0..3 {
                let (run, mut dsp, candidate) = live_capture_fixture(RATE, RATE, preview);
                if preview {
                    run.signals.enable_preview();
                }
                let metrics = Arc::new(Metrics {
                    signals: Some(run.signals.clone()),
                    preview,
                    output_period: Some((64, 64)),
                    ..Metrics::new(0)
                });
                metrics.active.store(true, Ordering::Release);
                let detect = || {
                    let mut output = [0.0f32; 65];
                    if preview {
                        let (_, queue) = audio_queue::channel::<f32>(1);
                        let mut playback = PreviewPlayback::new(1, queue, metrics.clone());
                        playback.process(&mut output);
                        assert_ne!(metrics.faults.load(Ordering::Relaxed), 0);
                        assert!(!run.signals.preview_enabled());
                    } else {
                        let (_, queue) = audio_queue::channel::<f32>(512);
                        let mut playback = Playback {
                            output_channels: vec![1],
                            channels: 1,
                            queue,
                            metrics: metrics.clone(),
                            primed: false,
                            prime_output_periods: 0,
                            first_capture_pending: false,
                            late_frames: None,
                            observe_input_period: false,
                        };
                        playback.process(&mut output);
                    }
                };
                let handle = run.observation(|_, handle, _, _, _| handle.unwrap());
                if ordering == 0 {
                    detect();
                }
                let reserved = handle.reserve(&candidate);
                if ordering == 0 {
                    assert!(reserved.is_err());
                    assert!(run.signals.processing());
                    continue;
                }
                let reservation = reserved.unwrap().unwrap();
                let prepared = reservation.prepare(candidate).unwrap();
                if ordering == 1 {
                    detect();
                }
                let published = reservation.publish(prepared);
                if ordering == 1 {
                    assert!(published.is_err());
                    assert!(run.signals.processing());
                    continue;
                }
                let change = published.unwrap();
                detect();
                assert!(!dsp.begin_callback());
                assert!(run.maintain(false, None).is_some());
                run.maintain(true, None);
                assert!(!run.apply_result(change.revision).unwrap().0.applied);
            }
        }
    }

    #[test]
    fn direct_live_capture_acquires_once_after_buffer_and_queue_validation() {
        let (run, dsp, candidate) = live_capture_fixture(RATE, RATE, false);
        let (queue, mut output) = audio_queue::channel::<i16>(512);
        let metrics = Arc::new(Metrics {
            signals: Some(run.signals.clone()),
            input_period: Some((1, 256)),
            ..Metrics::new(0)
        });
        metrics.active.store(true, Ordering::Release);
        let mut capture = Capture {
            input_channel: 1,
            channels: 2,
            processor: AudioProcessor::live(64, dsp),
            process_block: AudioProcessor::process_into,
            mono: vec![0.0f32; 64],
            processed: vec![0; 64],
            queue,
            preview: None,
            metrics,
        };
        let change = run.test_publish(candidate);
        capture.process(&[]);
        assert!(run.apply_result(change.revision).is_none());
        COUNT.with(|count| count.set(Some(0)));
        DEALLOCATIONS.with(|count| count.set(Some(0)));
        capture.process(&[0.25; 512]);
        assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
        assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
        assert_eq!(output.len(), 256);
        for sample in 0..256 {
            let gain = if sample < 144 {
                1.0 - (sample + 1) as f64 / 144.0
            } else {
                (sample - 143) as f64 / 144.0
            };
            assert_eq!(output.pop(), Some(i16::from_normalized(0.25 * gain)));
        }
        assert!(run.maintain(false, None).is_none());
        assert!(run.apply_result(change.revision).unwrap().0.switching);
        capture.process(&[0.25; 64]);
        run.maintain(false, None);
        assert!(run.apply_result(change.revision).unwrap().1);
    }

    #[test]
    fn resampled_capture_can_ack_before_the_next_main_output_sample() {
        let input_rate = 96_000;
        let main_rate = 32_000;
        let (run, dsp, candidate) = live_capture_fixture(input_rate, main_rate, false);
        let (queue, consumer) = audio_queue::channel::<f32>(512);
        let metrics = Arc::new(Metrics {
            signals: Some(run.signals.clone()),
            input_period: Some((1, 256)),
            ..Metrics::with_sample_rate(0, main_rate)
        });
        metrics.active.store(true, Ordering::Release);
        let mut capture = ResampledCapture {
            input_channel: 1,
            channels: 1,
            input_rate,
            input_converter: crate::dsp::resample::RateConverter::new(input_rate, RATE).unwrap(),
            output_converter: crate::dsp::resample::RateConverter::new(RATE, main_rate).unwrap(),
            processor: AudioProcessor::live(1, dsp),
            queue,
            preview: None,
            metrics,
        };
        capture.process(&[0.25; 3]);
        let change = run.test_publish(candidate);
        // The fourth native sample produces no DSP sample at 2:1 conversion.
        capture.process(&[0.25; 1]);
        assert_eq!(consumer.len(), 2);
        COUNT.with(|count| count.set(Some(0)));
        DEALLOCATIONS.with(|count| count.set(Some(0)));
        capture.process(&[0.25; 256]);
        capture.process(&[0.25; 32]);
        assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
        assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
        assert!(run.maintain(false, None).is_none());
        assert!(run.apply_result(change.revision).is_none());
        let prior = consumer.len();
        COUNT.with(|count| count.set(Some(0)));
        DEALLOCATIONS.with(|count| count.set(Some(0)));
        capture.process(&[0.25; 1]);
        capture.process(&[0.25; 1]);
        assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
        assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
        assert_eq!(consumer.len(), prior);
        run.maintain(false, None);
        let (result, terminal) = run.apply_result(change.revision).unwrap();
        assert!(result.applied && !terminal);
    }

    #[test]
    fn preview_tap_duplicates_mono_without_consuming_main_output() {
        let (mut capture, mut main, _) = callbacks::<f32>(64, 1, &[]);
        let (producer, consumer) = audio_queue::channel(512);
        let metrics = Arc::new(Metrics::new(128));
        metrics.active.store(true, Ordering::Release);
        let tap = PreviewTap {
            converter: crate::dsp::resample::RateConverter::new(RATE, RATE).unwrap(),
            queue: producer,
            metrics: metrics.clone(),
        };
        let mut preview = Playback {
            output_channels: vec![1, 2],
            channels: 2,
            queue: consumer,
            metrics: metrics.clone(),
            primed: false,
            prime_output_periods: 0,
            first_capture_pending: false,
            observe_input_period: false,
            late_frames: None,
        };
        capture.preview = Some(tap);
        capture.process(&[0.25; 64]);
        capture.process(&[-0.5; 64]);
        let mut output = [0.0; 128 * 3];
        for block in output.as_chunks_mut::<{ 64 * 3 }>().0 {
            main.process(block);
        }
        assert!(main.primed);
        let mut heard = [0.0; 128 * 2];
        for block in heard.as_chunks_mut::<{ 64 * 2 }>().0 {
            preview.process(block);
        }
        assert!(preview.primed);
        assert_eq!(heard[0], 0.25);
        assert_eq!(heard[128], -0.5);
        for (expected, heard) in output
            .as_chunks::<3>()
            .0
            .iter()
            .zip(heard.as_chunks::<2>().0)
        {
            assert_eq!(heard, &[expected[0], expected[0]]);
            assert_eq!(&expected[1..], &[0.0, 0.0]);
        }
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resampled_capture_publishes_the_same_signal_to_preview() {
        let (queue, mut main) = audio_queue::channel::<f32>(4096);
        let (preview_queue, mut heard) = audio_queue::channel::<f32>(4096);
        let metrics = Arc::new(Metrics::with_sample_rate(128, 48000));
        let preview_metrics = Arc::new(Metrics::with_sample_rate(128, 44100));
        metrics.active.store(true, Ordering::Release);
        preview_metrics.active.store(true, Ordering::Release);
        let options = Options::default();
        let mut capture = ResampledCapture {
            input_channel: 1,
            channels: 1,
            input_rate: 44100,
            input_converter: crate::dsp::resample::RateConverter::new(44100, 48000).unwrap(),
            output_converter: crate::dsp::resample::RateConverter::new(48000, 48000).unwrap(),
            processor: AudioProcessor::new(
                48000,
                1,
                DspSettings::from(&options),
                crate::mute::Mute::shared(),
            )
            .unwrap(),
            queue,
            metrics,
            preview: Some(PreviewTap {
                converter: crate::dsp::resample::RateConverter::new(48000, 44100).unwrap(),
                queue: preview_queue,
                metrics: preview_metrics.clone(),
            }),
        };
        capture.process(&[0.25f32; 441]);
        capture.process(&[-0.5f32; 220]);
        let mut reference = crate::dsp::resample::RateConverter::new(48000, 44100).unwrap();
        let mut expected = Vec::new();
        while let Some(sample) = main.pop() {
            reference.push(sample as f64, |sample| expected.push(sample as f32));
        }
        assert!(!expected.is_empty());
        for sample in expected {
            assert_eq!(heard.pop(), Some(sample));
        }
        assert_eq!(heard.pop(), None);
        assert_eq!(preview_metrics.prime_frames.load(Ordering::Relaxed), 882);
        assert_eq!(preview_metrics.faults.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn preview_conversion_preserves_counts_across_blocks_and_reports_overflow() {
        let (producer, mut consumer) = audio_queue::channel(1024);
        let metrics = Arc::new(Metrics::new(128));
        metrics.active.store(true, Ordering::Release);
        let mut tap = PreviewTap {
            converter: crate::dsp::resample::RateConverter::new(48000, 44100).unwrap(),
            queue: producer,
            metrics: metrics.clone(),
        };
        let mut count = 0;
        for _ in 0..10 {
            for _ in 0..480 {
                tap.push(0.25);
            }
            while consumer.pop().is_some() {
                count += 1;
            }
        }
        assert_eq!(count, 4410);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
        for _ in 0..2048 {
            tap.push(0.5);
        }
        assert_eq!(metrics.faults.load(Ordering::Relaxed), OVERRUN);
        assert!(metrics.overruns.load(Ordering::Relaxed) > 0);
    }

    fn fixed_preview_layout(
        input_frames: usize,
        input_rate: u32,
        monitor_frames: usize,
        monitor_rate: u32,
    ) -> (usize, usize) {
        let config = |frames, sample_rate| StreamConfig {
            channels: 1,
            sample_rate,
            buffer_size: cpal::BufferSize::Fixed(frames as u32),
        };
        preview_queue_layout(
            input_frames,
            &config(input_frames, input_rate),
            input_rate,
            monitor_frames,
            &config(monitor_frames, monitor_rate),
        )
    }

    #[test]
    fn monitor_queue_covers_larger_period_across_native_rates() {
        for (input_frames, input_rate, monitor_frames, monitor_rate, reserve) in [
            (64, 48000, 128, 44100, 256),
            (64, 48000, 128, 192000, 512),
            (4096, 44100, 512, 192000, 35666),
            (2048, 8000, 2048, 192000, 98304),
            (8192, 48000, 128, 192000, 65536),
        ] {
            let (target, capacity) =
                fixed_preview_layout(input_frames, input_rate, monitor_frames, monitor_rate);
            assert_eq!(target, reserve);
            assert!(capacity >= target * 4 + 2);
            assert!(capacity.is_power_of_two());
        }
    }

    #[test]
    fn default_monitor_queue_has_headroom_for_observed_capture_bursts() {
        let input = StreamConfig {
            channels: 1,
            sample_rate: 48000,
            buffer_size: cpal::BufferSize::Default,
        };
        let monitor = StreamConfig {
            channels: 2,
            sample_rate: 192000,
            buffer_size: cpal::BufferSize::Default,
        };
        let (startup, capacity) = preview_queue_layout(64, &input, 48000, 128, &monitor);
        assert_eq!(startup, 512);
        let observed = preview_input_reserve(4096, 48000, 48000, 192000);
        assert_eq!(observed, 32768);
        assert!(capacity >= observed * 2 + 2);
    }

    #[test]
    fn cascaded_conversion_reserves_whole_native_output_bursts() {
        let input = StreamConfig {
            channels: 1,
            sample_rate: 192000,
            buffer_size: cpal::BufferSize::Fixed(8),
        };
        let (reserve, capacity) = preview_queue_layout(8, &input, 8000, 8, &input);
        assert_eq!(reserve, 48);
        let (queue, _primary) = audio_queue::channel::<f32>(512);
        let (monitor_queue, consumer) = audio_queue::channel(capacity);
        let metrics = Arc::new(Metrics::with_sample_rate(16, 8000));
        let monitor_metrics = Arc::new(Metrics::with_sample_rate(16, 192000));
        metrics.active.store(true, Ordering::Release);
        monitor_metrics.active.store(true, Ordering::Release);
        let mut capture = ResampledCapture {
            input_channel: 1,
            channels: 1,
            input_rate: 192000,
            input_converter: crate::dsp::resample::RateConverter::new(192000, 48000).unwrap(),
            output_converter: crate::dsp::resample::RateConverter::new(48000, 8000).unwrap(),
            processor: AudioProcessor::new(
                48000,
                1,
                DspSettings::from(&Options::default()),
                crate::mute::Mute::shared(),
            )
            .unwrap(),
            queue,
            preview: Some(PreviewTap {
                converter: crate::dsp::resample::RateConverter::new(8000, 192000).unwrap(),
                queue: monitor_queue,
                metrics: monitor_metrics.clone(),
            }),
            metrics: metrics.clone(),
        };
        let mut monitor = PreviewPlayback::new(2, consumer, monitor_metrics.clone());
        let mut heard = [0_i16; 16];
        for _ in 0..600 {
            capture.process(&[0.25_f32; 8]);
            monitor.process(&mut heard);
        }
        assert_eq!(
            monitor_metrics.prime_frames.load(Ordering::Relaxed),
            reserve
        );
        assert!(monitor_metrics.played_frames.load(Ordering::Relaxed) > 4600);
        for &[left, right] in heard.as_chunks::<2>().0 {
            assert!((left - 8192).abs() <= 2);
            assert_eq!(left, right);
        }
        assert_eq!(monitor_metrics.faults.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn monitor_refills_without_losing_waveform_and_leaves_primary_running_on_capacity_fault() {
        let (mut capture, mut primary, primary_metrics) = callbacks::<f32>(128, 1, &[]);
        let metrics = Arc::new(Metrics::new(128));
        metrics.active.store(true, Ordering::Release);
        let (producer, consumer) = audio_queue::channel(2048);
        capture.preview = Some(PreviewTap {
            converter: crate::dsp::resample::RateConverter::new(RATE, RATE).unwrap(),
            queue: producer,
            metrics: metrics.clone(),
        });
        let mut monitor = PreviewPlayback::new(2, consumer, metrics.clone());
        const SLOPE: f32 = 1.0 / 1024.0;
        let input: [f32; 1024] = std::array::from_fn(|i| i as f32 * SLOPE);
        capture.process(&input[..64]);
        capture.process(&input[64..128]);
        capture.process(&input[128..132]);
        let mut short = [0.0_f32; 128];
        monitor.process(&mut short);
        assert!(short[126] > 62.0 * SLOPE);
        let state = (monitor.phase, monitor.window);

        capture.process(&input[132..260]);
        monitor.process(&mut short);
        assert_eq!(short, [0.0; 128]);
        assert_eq!(metrics.prime_frames.load(Ordering::Relaxed), 256);
        let mut long = [1.0_f32; 512];
        monitor.process(&mut long);
        assert_eq!(long, [0.0; 512]);
        assert_eq!(metrics.prime_frames.load(Ordering::Relaxed), 512);
        assert_eq!((monitor.phase, monitor.window), state);

        for block in input[260..644].as_chunks::<128>().0 {
            capture.process(block);
        }
        monitor.process(&mut long);
        assert_eq!(monitor.target, Some(512));
        let expected = (state.1[1] + state.0 * SLOPE as f64) as f32;
        assert!((long[0] - expected).abs() < 1e-7);
        for [left, right] in long.as_chunks::<2>().0 {
            assert_eq!(left, right);
        }
        assert!(long[510] > long[0] + 250.0 * SLOPE);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
        assert_eq!(metrics.played_frames.load(Ordering::Relaxed), 320);

        let mut oversized = [1_i32; 1024];
        monitor.process(&mut oversized);
        assert_eq!(oversized, [0; 1024]);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), INVALID_BUFFER);
        capture.process(&input[644..708]);
        let mut main = [0.0_f32; 192];
        primary.process(&mut main);
        for (frame, &sample) in main.as_chunks::<3>().0.iter().zip(&input) {
            assert_eq!(*frame, [sample, 0.0, 0.0]);
        }
        assert_eq!(primary_metrics.faults.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn preview_tracks_independent_clocks_at_matching_and_mismatched_rates() {
        check_preview_clocks(48000, 300);
        check_preview_clocks(44100, 30);
    }

    fn check_preview_clocks(monitor_rate: u32, seconds: u64) {
        const RATE: u64 = 48000;
        const CAPTURE: usize = 64;
        const MONITOR: usize = 80;
        const SCALE: u64 = 1_000_000;
        // A repeating 1 kHz tone exposes discontinuous frame skipping and checks
        // interpolation across independently scheduled callback boundaries.
        let tone: [f32; 48] =
            std::array::from_fn(|i| (std::f64::consts::TAU * i as f64 / 48.0).sin() as f32);
        let max_delta = (std::f64::consts::TAU * 1000.0 / monitor_rate as f64) as f32 + 0.003;
        for clock in [SCALE - 1000, SCALE + 1000] {
            let (reserve, capacity) =
                fixed_preview_layout(CAPTURE, RATE as u32, MONITOR, monitor_rate);
            let metrics = Arc::new(Metrics::with_sample_rate(reserve, monitor_rate));
            metrics.active.store(true, Ordering::Release);
            let (producer, consumer) = audio_queue::channel(capacity);
            let mut tap = PreviewTap {
                converter: crate::dsp::resample::RateConverter::new(RATE as u32, monitor_rate)
                    .unwrap(),
                queue: producer,
                metrics: metrics.clone(),
            };
            let mut monitor = PreviewPlayback::new(1, consumer, metrics.clone());
            let mut input_frames = 0_u64;
            let mut output_frames = 0_u64;
            let mut previous = 0.0_f32;
            let mut heard = [0.0_f32; MONITOR];
            COUNT.with(|count| count.set(Some(0)));
            DEALLOCATIONS.with(|count| count.set(Some(0)));
            while input_frames < RATE * seconds {
                if (input_frames + CAPTURE as u64) * monitor_rate as u64 * clock
                    <= (output_frames + MONITOR as u64) * RATE * SCALE
                {
                    let start = input_frames as usize;
                    for i in start..start + CAPTURE {
                        tap.push(tone[i % tone.len()] as f64);
                    }
                    input_frames += CAPTURE as u64;
                } else {
                    monitor.process(&mut heard);
                    output_frames += MONITOR as u64;
                    if monitor.target.is_some() {
                        assert!(monitor.queue.len() > 16);
                        for sample in heard {
                            // Exclude the nominal converter's FIR startup transient.
                            if output_frames > 400 {
                                assert!(
                                    (sample - previous).abs() < max_delta,
                                    "rate={monitor_rate}, clock={clock}, frame={output_frames}: {previous} -> {sample}"
                                );
                            }
                            previous = sample;
                        }
                    }
                }
                assert_eq!(metrics.faults.load(Ordering::Relaxed), 0, "clock {clock}");
            }
            assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
            assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
            assert!(
                metrics.played_frames.load(Ordering::Relaxed)
                    >= monitor_rate as u64 * (seconds - 1)
            );
            assert!(metrics.queue_peak.load(Ordering::Relaxed) < 256);
        }
    }

    #[test]
    fn preview_faults_do_not_interrupt_primary_playback_or_session_checks() {
        let (mut capture, mut primary, metrics) = callbacks::<i32>(64, 1, &[]);
        let mut stream = CpalStream {
            run: RunControl::new(&Options::default()).unwrap(),
            capture: None,
            configuration: crate::backend::AudioConfiguration {
                device: "input".into(),
                output_device: "output".into(),
                sample_rate: RATE as f64,
                inputs: 1,
                outputs: 3,
            },
            input: None,
            output: None,
            preview: None,
            preview_metrics: None,
            metrics,
            details: String::new(),
            capacity: 512,
            started: true,
            running: true,
            started_at: Some(Instant::now()),
        };
        for fault in [
            INVALID_BUFFER,
            UNDERRUN,
            OVERRUN,
            DEVICE_ERROR,
            CALLBACK_TIMEOUT,
        ] {
            let (producer, consumer) = audio_queue::channel(512);
            let mut preview_metrics = Metrics::new(128);
            if fault == CALLBACK_TIMEOUT {
                // Advance the watchdog without sleeping. The primary heartbeat
                // remains current and is checked by the same poll.
                let timed_out_at = Instant::now() - Duration::from_secs(3);
                preview_metrics.origin = timed_out_at;
                stream.started_at = Some(timed_out_at);
            }
            preview_metrics.active.store(true, Ordering::Release);
            let preview_metrics = Arc::new(preview_metrics);
            stream.preview_metrics = Some(preview_metrics.clone());
            let mut tap = PreviewTap {
                converter: crate::dsp::resample::RateConverter::new(RATE, RATE).unwrap(),
                queue: producer,
                metrics: preview_metrics.clone(),
            };
            let mut preview = PreviewPlayback::new(2, consumer, preview_metrics.clone());
            match fault {
                INVALID_BUFFER => preview.process(&mut [0_f32; 3]),
                UNDERRUN => {
                    for _ in 0..130 {
                        tap.push(0.25);
                    }
                    let mut period = [0_f32; 128];
                    preview.process(&mut period);
                    assert_eq!(period[0], 0.25);
                    preview.process(&mut period);
                    preview.process(&mut period);
                }
                OVERRUN => {
                    for _ in 0..513 {
                        tap.push(0.25);
                    }
                }
                DEVICE_ERROR => {
                    preview_metrics
                        .faults
                        .fetch_or(DEVICE_ERROR, Ordering::Relaxed);
                }
                _ => {}
            }
            capture.preview = Some(tap);
            assert!(stream.check_events().is_ok());
            assert_eq!(preview_metrics.faults.load(Ordering::Relaxed), fault);
            let mut muted = [1_f32; 128];
            preview.process(&mut muted);
            assert_eq!(muted, [0.0; 128]);
            assert!(stream.details().contains(&format!("flags 0x{fault:x}")));
            capture.process(&[i32::MIN + 1; 64]);
            if !primary.primed {
                capture.process(&[i32::MIN + 1; 64]);
            }
            let mut playback = [0; 64 * 3];
            primary.process(&mut playback);
            assert!(playback
                .as_chunks::<3>()
                .0
                .iter()
                .all(|frame| *frame == [i32::MIN + 1, 0, 0]));
        }
        stream.metrics.faults.store(DEVICE_ERROR, Ordering::Relaxed);
        assert!(stream.check_events().is_err());
    }

    #[test]
    fn meter_taps_quantized_hardware_rate_playback_after_antialiasing() {
        const DSP_RATE: u32 = 48000;
        const OUTPUT_RATE: u32 = 8000;
        let (producer, consumer) = audio_queue::channel::<i16>(2048);
        let metrics = Arc::new(Metrics::with_sample_rate(16, OUTPUT_RATE));
        metrics.active.store(true, Ordering::Release);
        let options = Options::default();
        let mut capture = ResampledCapture {
            input_channel: 1,
            channels: 1,
            input_rate: DSP_RATE,
            input_converter: crate::dsp::resample::RateConverter::new(DSP_RATE, DSP_RATE).unwrap(),
            output_converter: crate::dsp::resample::RateConverter::new(DSP_RATE, OUTPUT_RATE)
                .unwrap(),
            processor: AudioProcessor::new(
                DSP_RATE,
                1,
                DspSettings::from(&options),
                crate::mute::Mute::shared(),
            )
            .unwrap(),
            queue: producer,
            preview: None,
            metrics: metrics.clone(),
        };
        let mut playback = Playback {
            output_channels: vec![2, 3],
            channels: 3,
            queue: consumer,
            metrics,
            primed: false,
            prime_output_periods: 0,
            first_capture_pending: false,
            observe_input_period: false,
            late_frames: None,
        };
        let input: [f32; 4800] = std::array::from_fn(|i| {
            (0.7 * (std::f64::consts::TAU * i as f64 / 8.0).sin()
                + 0.2 * (std::f64::consts::TAU * i as f64 / 48.0).sin()) as f32
        });
        for block in input.as_chunks::<48>().0 {
            capture.process(block);
        }
        let mut output = [0_i16; 800 * 3];
        let mut metered = Vec::new();
        let mut batch_lengths = Vec::new();
        for block in output.as_chunks_mut::<{ 200 * 3 }>().0 {
            playback.process_with_meter(block, |mono| {
                batch_lengths.push(mono.len());
                metered.extend_from_slice(mono);
            });
        }
        assert_eq!(batch_lengths, [128, 72, 128, 72, 128, 72, 128, 72]);
        assert_eq!(metered.len(), 800);
        for (sample, channels) in metered.iter().zip(output.as_chunks::<3>().0) {
            assert_eq!(channels, &[0, *sample, *sample]);
        }
        // 6 kHz would alias to 2 kHz without filtering. The 1 kHz tone should
        // survive quantization and agree with the declared FIR delay.
        let delay = crate::dsp::resample::RateConverter::delay_ms(DSP_RATE, OUTPUT_RATE) * 8.0;
        for (i, sample) in metered.iter().enumerate().skip(160) {
            let expected = 0.2 * (std::f64::consts::TAU * (i as f64 - delay) / 8.0).sin();
            assert!((sample.normalized() - expected).abs() < 0.0004);
        }
    }

    #[test]
    fn structured_log_retains_observed_periods_and_queue_state() {
        let (mut capture, mut playback, metrics) = callbacks::<f32>(
            64,
            1,
            &["--pitch", "0", "--gate", "off", "--auto-level", "off"],
        );
        capture.process(&[0.25; 64]);
        capture.process(&[0.25; 64]);
        playback.process(&mut [0.0; 48]);
        let stream = CpalStream {
            run: RunControl::new(&Options::default()).unwrap(),
            capture: None,
            configuration: crate::backend::AudioConfiguration {
                device: "input".into(),
                output_device: "output".into(),
                sample_rate: RATE as f64,
                inputs: 1,
                outputs: 3,
            },
            input: None,
            output: None,
            preview: None,
            preview_metrics: None,
            metrics,
            details: String::new(),
            capacity: 512,
            started: false,
            running: false,
            started_at: None,
        };
        let log = stream.telemetry();
        assert_eq!(log.observed_input_frames, Some(64));
        assert_eq!(log.observed_output_frames, Some(16));
        assert_eq!(log.queue_peak_frames, Some(128));
        assert_eq!(log.startup_queue_frames, Some(128));
        assert_eq!(log.queue_capacity_frames, Some(512));
        assert_eq!(log.queue_frames, Some(112));
        assert_eq!(log.output_blocks, Some(1));
        assert!(log.max_input_callback_us.is_some());
        assert!(log.max_output_callback_us.is_some());
    }

    fn callbacks<T: Sample + Send>(
        max_frames: usize,
        channels: usize,
        args: &[&str],
    ) -> (Capture<T, T>, Playback<T>, Arc<Metrics>) {
        callbacks_with_processor(max_frames, channels, args, AudioProcessor::process_block)
    }

    fn callbacks_with_processor<I: Sample + Send, O: Sample + Send>(
        max_frames: usize,
        channels: usize,
        args: &[&str],
        process_block: BlockProcessor<I, O>,
    ) -> (Capture<I, O>, Playback<O>, Arc<Metrics>) {
        let options = Options::parse(args.iter().map(|s| s.to_string())).unwrap();
        let (producer, consumer) =
            audio_queue::channel((max_frames * 8).max(32).next_power_of_two());
        let metrics = Arc::new(Metrics::with_sample_rate(
            max_frames * 2,
            options.sample_rate,
        ));
        metrics.active.store(true, Ordering::Release);
        (
            Capture {
                input_channel: options.input_channel,
                process_block,
                processor: AudioProcessor::new(
                    options.sample_rate,
                    max_frames,
                    DspSettings::from(&options),
                    crate::mute::Mute::shared(),
                )
                .unwrap(),
                mono: vec![I::default(); max_frames],
                processed: vec![O::default(); max_frames],
                channels,
                queue: producer,
                preview: None,
                metrics: metrics.clone(),
            },
            Playback {
                output_channels: options.output_channels.clone(),
                channels: 3,
                queue: consumer,
                metrics: metrics.clone(),
                primed: false,
                prime_output_periods: 0,
                first_capture_pending: false,
                observe_input_period: false,
                late_frames: None,
            },
            metrics,
        )
    }

    fn mapping<T: Sample + Send + std::fmt::Debug>(input: &[T]) -> Vec<T> {
        let (mut capture, mut playback, metrics) = callbacks::<T>(3, 2, &[]);
        let mut startup = [T::default(); 6];
        playback.process(&mut startup);
        assert_eq!(metrics.underruns.load(Ordering::Relaxed), 0);
        let interleaved: Vec<_> = input.iter().flat_map(|&s| [s, input[0]]).collect();
        capture.process(&interleaved); // A host block bigger than the preallocated DSP block.
        let mut output = Vec::new();
        for frames in [2, 3, 3] {
            let mut data = vec![input[0]; frames * 3];
            playback.process(&mut data);
            for frame in data.as_chunks::<3>().0 {
                output.push(frame[0]);
                assert_eq!(&frame[1..], &[T::default(); 2]);
            }
        }
        assert_eq!(input, output);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
        output
    }

    #[test]
    fn selected_input_is_duplicated_to_selected_outputs_in_all_formats() {
        fn verify<T: Sample + Send + std::fmt::Debug>(samples: &[T]) -> Vec<T> {
            let (mut capture, mut playback, metrics) =
                callbacks::<T>(2, 2, &["--input-channel", "2", "--output-channels", "1,3"]);
            let interleaved: Vec<_> = samples.iter().flat_map(|&s| [T::default(), s]).collect();
            capture.process(&interleaved);
            let mut output = vec![T::default(); samples.len() * 3];
            for block in output.chunks_mut(6) {
                playback.process(block);
            }
            for (frame, &sample) in output.as_chunks::<3>().0.iter().zip(samples) {
                assert_eq!(*frame, [sample, T::default(), sample]);
            }
            assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
            output
        }
        verify(&[i16::MIN, -1, 0, i16::MAX]);
        verify(&[i32::MIN, -1, 0, i32::MAX]);
        let samples = [-0.0_f32, f32::from_bits(1), -0.25, 1.0];
        let output = verify(&samples);
        for (frame, sample) in output.as_chunks::<3>().0.iter().zip(samples) {
            assert_eq!(frame[0].to_bits(), sample.to_bits());
            assert_eq!(frame[2].to_bits(), sample.to_bits());
        }
        let (mut capture, mut playback, metrics) =
            callbacks::<i16>(2, 2, &["--output-channels", "2"]);
        capture.process(&[7, 99, -8, 99, 9, 99, -10, 99]);
        let mut output = [99; 12];
        for block in output.chunks_mut(6) {
            playback.process(block);
        }
        assert_eq!(output, [0, 7, 0, 0, -8, 0, 0, 9, 0, 0, -10, 0]);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn bypass_mapping_preserves_all_formats_and_silences_other_outputs() {
        mapping(&[i16::MIN, -1, 0, 1, i16::MAX, 7, 13, -12]);
        mapping(&[i32::MIN, -1, 0, 1, i32::MAX, 7, 13, -12]);
        let input = [
            0.5_f32,
            -0.0,
            f32::from_bits(1),
            -0.25,
            1.0,
            -1.0,
            0.125,
            0.0,
        ];
        let output = mapping(&input);
        assert_eq!(
            input.map(f32::to_bits).to_vec(),
            output.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn xruns_do_not_overwrite_or_repeat_speech_and_faults_mute_following_callbacks() {
        let (mut capture, mut playback, metrics) = callbacks::<f32>(3, 1, &[]);
        capture.process(&[0.25; 6]);
        playback.process(&mut [0.0; 6]);
        let mut output = [1.0; 15];
        playback.process(&mut output); // Needs five samples, but four remain.
        assert_eq!(output, [0.0; 15]);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), UNDERRUN);
        assert_eq!(metrics.underruns.load(Ordering::Relaxed), 1);
        assert_eq!(playback.queue.len(), 4);
        capture.process(&[0.8; 3]);
        assert_eq!(playback.queue.len(), 4);

        let (mut capture, playback, metrics) = callbacks::<f32>(3, 1, &[]);
        capture.process(&[0.5; 33]);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), OVERRUN);
        assert_eq!(metrics.overruns.load(Ordering::Relaxed), 1);
        assert_eq!(playback.queue.len(), 0);
    }

    #[test]
    fn malformed_or_inactive_callbacks_do_not_process_samples() {
        let (mut capture, mut playback, metrics) = callbacks::<f32>(3, 2, &[]);
        metrics.active.store(false, Ordering::Release);
        capture.process(&[0.5; 12]);
        let mut output = [1.0; 6];
        playback.process(&mut output);
        assert_eq!(output, [0.0; 6]);
        assert_eq!(playback.queue.len(), 0);
        metrics.active.store(true, Ordering::Release);
        capture.process(&[0.5; 3]);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), INVALID_BUFFER);
        let (_, mut playback, metrics) = callbacks::<f32>(3, 1, &[]);
        playback.process(&mut [1.0; 5]);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), INVALID_BUFFER);
    }

    fn range(
        format: SampleFormat,
        channels: u16,
        rate: u32,
        buffer: SupportedBufferSize,
    ) -> SupportedStreamConfigRange {
        SupportedStreamConfigRange::new(channels, rate, rate, buffer, format)
    }
    #[test]
    fn channel_layouts_allow_independent_formats() {
        let buffer = SupportedBufferSize::Unknown;
        let input = [
            range(SampleFormat::F32, 8, 48000, buffer),
            range(SampleFormat::I16, 2, 48000, buffer),
        ];
        let output = [range(SampleFormat::I16, 8, 48000, buffer)];
        let rates = supported_rates(&input, &output);
        assert_eq!(
            rates.channels,
            crate::SAMPLE_RATES
                .map(|sample_rate| crate::backend::DeviceChannels {
                    sample_rate,
                    input: 8,
                    output: 8
                })
                .to_vec()
        );
        let output = [
            range(SampleFormat::F32, 2, 48000, buffer),
            range(SampleFormat::I16, 8, 48000, buffer),
        ];
        let rates = supported_rates(&input, &output);
        assert_eq!(rates.channels.len(), 2);
        for layout in rates.channels {
            for input_channel in 1..=layout.input {
                for output_channel in 1..=layout.output {
                    let routing = ChannelRouting {
                        input_channel,
                        output_channels: vec![output_channel],
                    };
                    assert!(negotiate_routing_at_rate(
                        &input,
                        &output,
                        128,
                        &routing,
                        layout.sample_rate
                    )
                    .is_ok());
                }
            }
        }
        assert!(negotiate_routing_at_rate(
            &input,
            &output,
            128,
            &ChannelRouting {
                input_channel: 8,
                output_channels: vec![8]
            },
            48000
        )
        .is_ok());
    }

    #[test]
    fn channel_choices_follow_rate_and_supported_formats() {
        let buffer = SupportedBufferSize::Unknown;
        let input = [
            range(SampleFormat::F32, 8, 44100, buffer),
            range(SampleFormat::I16, 2, 48000, buffer),
            range(SampleFormat::U16, 16, 48000, buffer),
        ];
        let output = [range(SampleFormat::I16, 4, 48000, buffer)];
        let rates = supported_rates(&input, &output);
        assert_eq!(
            rates.channels,
            crate::SAMPLE_RATES
                .map(|sample_rate| crate::backend::DeviceChannels {
                    sample_rate,
                    input: 8,
                    output: 4
                })
                .to_vec()
        );
        let empty = supported_rates(&[], &[]);
        assert!(empty.channels.is_empty());
    }

    #[test]
    fn device_rates_require_a_common_rate_with_independent_formats() {
        let buffer = SupportedBufferSize::Unknown;
        let input = [
            SupportedStreamConfigRange::new(1, 44100, 96000, buffer, SampleFormat::F32),
            range(SampleFormat::I16, 1, 44100, buffer),
            range(SampleFormat::U16, 1, 176400, buffer),
        ];
        let output = [
            range(SampleFormat::F32, 2, 48000, buffer),
            range(SampleFormat::I32, 2, 44100, buffer),
            range(SampleFormat::I16, 2, 192000, buffer),
        ];
        let rates = supported_rates(&input, &output);
        assert_eq!(rates.input, [44100, 48000]);
        assert_eq!(rates.output, [44100, 48000]);
        assert_eq!(rates.common, [44100, 48000]);
        let empty = supported_rates(&[], &output);
        assert!(empty.input.is_empty() && empty.common.is_empty());
        assert_eq!(empty.output, rates.output);
        assert!(
            supported_rates(&[range(SampleFormat::F32, 0, 48000, buffer)], &output)
                .common
                .is_empty()
        );
    }

    #[test]
    fn negotiates_native_rates_independently_when_conversion_is_needed() {
        let buffer = SupportedBufferSize::Range { min: 64, max: 512 };
        for rate in crate::SAMPLE_RATES {
            let input = [range(SampleFormat::F32, 2, rate, buffer)];
            let output = [range(SampleFormat::F32, 2, rate, buffer)];
            let (_, _, input_config, output_config) =
                negotiate_at_rate(&input, &output, 128, rate).unwrap();
            assert_eq!(input_config.sample_rate, rate);
            assert_eq!(output_config.sample_rate, rate);
            let other = if rate == 48000 { 44100 } else { 48000 };
            assert_eq!(
                negotiate_at_rate(&input, &output, 128, other)
                    .unwrap()
                    .2
                    .sample_rate,
                rate
            );
            assert!(negotiate_at_rate(
                &input,
                &[range(SampleFormat::F32, 2, other, buffer)],
                128,
                rate
            )
            .is_ok());
        }
        let broad = [SupportedStreamConfigRange::new(
            2,
            44100,
            192000,
            buffer,
            SampleFormat::F32,
        )];
        assert_eq!(
            negotiate_at_rate(&broad, &broad, 64, 44100)
                .unwrap()
                .2
                .sample_rate,
            44100
        );
        assert!(negotiate_at_rate(&broad, &broad, 64, 0).is_err());
    }

    #[test]
    fn inspection_and_open_negotiate_the_requested_channel_layout() {
        let input = [
            range(SampleFormat::F32, 1, RATE, SupportedBufferSize::Unknown),
            range(SampleFormat::F32, 2, RATE, SupportedBufferSize::Unknown),
        ];
        let output = [
            range(SampleFormat::F32, 1, RATE, SupportedBufferSize::Unknown),
            range(SampleFormat::F32, 3, RATE, SupportedBufferSize::Unknown),
        ];
        let routing = ChannelRouting {
            input_channel: 2,
            output_channels: vec![1, 3],
        };
        let (_, _, input_config, output_config) =
            negotiate_routing(&input, &output, 128, &routing).unwrap();
        assert_eq!(input_config.channels, 2);
        assert_eq!(output_config.channels, 3);
        assert!(negotiate_routing(&input[..1], &output, 128, &routing).is_err());
        assert!(negotiate_routing(&input, &output[..1], 128, &routing).is_err());
        let mono = ChannelRouting {
            input_channel: 1,
            output_channels: vec![1],
        };
        let (_, _, input_config, output_config) =
            negotiate_routing(&input, &output, 128, &mono).unwrap();
        assert_eq!(input_config.channels, 1);
        assert_eq!(output_config.channels, 1);
    }
    #[test]
    fn negotiation_validates_common_format_rate_and_period() {
        let known = SupportedBufferSize::Range { min: 64, max: 512 };
        let input = [
            range(SampleFormat::F32, 2, RATE, known),
            range(SampleFormat::I16, 1, RATE, known),
        ];
        let output = [range(
            SampleFormat::I16,
            2,
            RATE,
            SupportedBufferSize::Unknown,
        )];
        let (input_format, output_format, input_config, output_config) =
            negotiate(&input, &output, 128).unwrap();
        assert_eq!(input_format, SampleFormat::F32);
        assert_eq!(output_format, SampleFormat::I16);
        assert_eq!(input_config.channels, 2);
        assert_eq!(input_config.buffer_size, cpal::BufferSize::Fixed(128));
        assert_eq!(output_config.buffer_size, cpal::BufferSize::Default);
        assert!(negotiate(&input, &output, 32).is_err());
        assert!(negotiate(&input, &output, 0).is_err());
        assert_eq!(
            negotiate(&input, &[range(SampleFormat::I16, 2, 44100, known)], 128)
                .unwrap()
                .3
                .sample_rate,
            44100
        );
        assert!(negotiate(&input, &[range(SampleFormat::U16, 2, RATE, known)], 128).is_err());
    }

    #[test]
    fn monitor_selects_independent_fixed_buffer_when_primary_period_is_unsupported() {
        let primary = 64u32;
        let monitor = [range(
            SampleFormat::F32,
            2,
            RATE,
            SupportedBufferSize::Range { min: 128, max: 512 },
        )];
        assert!(
            negotiate_at_rate(&monitor, &monitor, primary, RATE).is_err(),
            "shared duplex negotiation must still reject primary 64 on a >=128 device"
        );
        let (format, config, frames) = negotiate_monitor_output(&monitor, primary, RATE).unwrap();
        assert_eq!(format, SampleFormat::F32);
        assert_eq!(frames, 128);
        assert_eq!(config.buffer_size, cpal::BufferSize::Fixed(128));
        let (reserve, _) = fixed_preview_layout(primary as usize, RATE, frames as usize, RATE);
        assert_eq!(reserve, 256);
        assert_ne!(
            fixed_preview_layout(primary as usize, RATE, primary as usize, RATE).0,
            reserve,
            "monitor queue must be sized from the monitor period, not primary 64"
        );
        let matched = [range(
            SampleFormat::F32,
            2,
            RATE,
            SupportedBufferSize::Range { min: 64, max: 512 },
        )];
        let (_, config, frames) = negotiate_monitor_output(&matched, primary, RATE).unwrap();
        assert_eq!(frames, 64);
        assert_eq!(config.buffer_size, cpal::BufferSize::Fixed(64));
        let unknown = [range(
            SampleFormat::I16,
            2,
            RATE,
            SupportedBufferSize::Unknown,
        )];
        let (format, config, frames) = negotiate_monitor_output(&unknown, primary, RATE).unwrap();
        assert_eq!(format, SampleFormat::I16);
        assert_eq!(frames, 64);
        assert_eq!(config.buffer_size, cpal::BufferSize::Default);
    }

    #[test]
    fn wet_callbacks_match_shared_dsp_across_interleaving_and_variable_host_blocks() {
        let args = ["--pitch", "3", "--gate", "on", "--auto-level", "on"];
        let input: Vec<f32> = (0..12000).map(|i| (i as f32 * 0.025).sin() * 0.1).collect();
        let options = Options::parse(args.map(String::from)).unwrap();
        let mut reference = AudioProcessor::new(
            RATE,
            512,
            DspSettings::from(&options),
            crate::mute::Mute::shared(),
        )
        .unwrap();
        let mut expected = vec![0.0; input.len()];
        for (a, b) in input.chunks(512).zip(expected.chunks_mut(512)) {
            reference.process_block(a, b).unwrap();
        }
        let (mut capture, mut playback, metrics) = callbacks::<f32>(64, 2, &args);
        let mut actual = Vec::new();
        let mut offset = 0;
        for count in [1, 127, 13, 37].into_iter().cycle() {
            let end = (offset + count).min(input.len());
            let interleaved: Vec<_> = input[offset..end]
                .iter()
                .flat_map(|&sample| [sample, 0.9])
                .collect();
            capture.process(&interleaved);
            while playback.queue.len() >= if playback.primed { 64 } else { 128 } {
                let mut output = [0.0; 64 * 3];
                playback.process(&mut output);
                actual.extend(output.as_chunks::<3>().0.iter().map(|frame| frame[0]));
            }
            offset = end;
            if end == input.len() {
                break;
            }
        }
        let remaining = playback.queue.len();
        let mut tail = vec![0.0; remaining * 3];
        playback.process(&mut tail);
        actual.extend(tail.as_chunks::<3>().0.iter().map(|frame| frame[0]));
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
        assert_eq!(
            expected.iter().map(|s| s.to_bits()).collect::<Vec<_>>(),
            actual.iter().map(|s| s.to_bits()).collect::<Vec<_>>()
        );
    }

    use crate::dsp::test_alloc::{COUNT, DEALLOCATIONS};

    #[test]
    fn every_format_pair_matches_f64_dsp_through_channel_mapping_without_allocations() {
        fn check<I: Sample + Send, O: Sample + Send + std::fmt::Debug>() {
            for wet in [false, true] {
                let mut args = vec!["--input-channel", "2", "--output-channels", "1,3"];
                if wet {
                    args.extend(["--pitch", "3", "--eq", "on", "--eq-band2", "3000,3,0.8"]);
                }
                let source: Vec<I> = (0..512)
                    .map(|i| {
                        I::from_normalized(
                            0.3 * (i as f64 * 0.03).sin() + 0.1 * (i as f64 * 0.2).cos(),
                        )
                    })
                    .collect();
                let input: Vec<I> = source
                    .iter()
                    .flat_map(|s| [I::from_normalized(0.9), *s])
                    .collect();
                let normalized: Vec<f64> = source.iter().map(|s| s.normalized()).collect();
                let mut reference = AudioProcessor::<f64>::new(
                    RATE,
                    512,
                    DspSettings::from(&Options::parse(args.iter().map(|s| s.to_string())).unwrap()),
                    crate::mute::Mute::shared(),
                )
                .unwrap();
                let mut expected = vec![0.0; 512];
                reference.process_block(&normalized, &mut expected).unwrap();
                let (mut capture, mut playback, metrics) =
                    callbacks_with_processor::<I, O>(64, 2, &args, AudioProcessor::process_into);
                let mut actual = [O::default(); 512 * 3];
                COUNT.with(|count| count.set(Some(0)));
                DEALLOCATIONS.with(|count| count.set(Some(0)));
                // Host blocks cross both DSP chunk and interleaved channel boundaries.
                for chunk in input.chunks(2 * 73) {
                    capture.process(chunk);
                }
                let mut offset = 0;
                for frames in [17, 64, 31].into_iter().cycle() {
                    let end = (offset + frames * 3).min(actual.len());
                    playback.process(&mut actual[offset..end]);
                    offset = end;
                    if offset == actual.len() {
                        break;
                    }
                }
                assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
                assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
                assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
                assert_eq!(
                    metrics.nonzero.load(Ordering::Relaxed),
                    source.iter().filter(|s| **s != I::default()).count() as u64
                );
                for (frame, expected) in actual.as_chunks::<3>().0.iter().zip(expected) {
                    let expected = O::from_normalized(expected);
                    assert_eq!(*frame, [expected, O::default(), expected]);
                }
            }
        }
        check::<f32, f32>();
        check::<f32, i32>();
        check::<f32, i16>();
        check::<i32, f32>();
        check::<i32, i32>();
        check::<i32, i16>();
        check::<i16, f32>();
        check::<i16, i32>();
        check::<i16, i16>();
    }

    #[test]
    fn negotiation_selects_input_and_output_formats_independently() {
        let formats = [SampleFormat::F32, SampleFormat::I32, SampleFormat::I16];
        for input_format in formats {
            for output_format in formats {
                let input = [range(input_format, 2, RATE, SupportedBufferSize::Unknown)];
                let output = [range(output_format, 4, RATE, SupportedBufferSize::Unknown)];
                let (selected_input, selected_output, input_config, output_config) =
                    negotiate(&input, &output, 64).unwrap();
                assert_eq!(
                    (selected_input, selected_output),
                    (input_format, output_format)
                );
                assert_eq!((input_config.channels, output_config.channels), (2, 4));
                assert_eq!(supported_rates(&input, &output).common, [RATE]);
            }
        }
    }

    #[test]
    fn resampling_primes_in_output_frames_across_device_callback_schedules() {
        for (input_rate, dsp_rate, output_rate, input_period, output_period) in [
            (44100, 48000, 192000, 128, 128),
            (44100, 48000, 192000, 512, 128),
            (96000, 48000, 44100, 128, 512),
            (44100, 44100, 48000, 128, 128),
        ] {
            let (reserve, capacity) = queue_layout(128, input_rate, output_rate);
            let (queue, consumer) = audio_queue::channel::<f32>(capacity);
            let metrics = Arc::new(Metrics::with_sample_rate(reserve, output_rate));
            metrics.active.store(true, Ordering::Release);
            let options = Options::parse(["--pitch", "0"].map(String::from)).unwrap();
            let mut capture = ResampledCapture {
                input_channel: 1,
                preview: None,
                channels: 1,
                input_rate,
                input_converter: crate::dsp::resample::RateConverter::new(input_rate, dsp_rate)
                    .unwrap(),
                output_converter: crate::dsp::resample::RateConverter::new(dsp_rate, output_rate)
                    .unwrap(),
                processor: AudioProcessor::new(
                    dsp_rate,
                    1,
                    DspSettings::from(&options),
                    crate::mute::Mute::shared(),
                )
                .unwrap(),
                queue,
                metrics: metrics.clone(),
            };
            let mut playback = Playback {
                output_channels: vec![1],
                channels: 1,
                queue: consumer,
                metrics: metrics.clone(),
                primed: false,
                prime_output_periods: 0,
                first_capture_pending: false,
                observe_input_period: false,
                late_frames: None,
            };
            let delay = (crate::dsp::resample::RateConverter::delay_ms(input_rate, dsp_rate)
                + crate::dsp::resample::RateConverter::delay_ms(dsp_rate, output_rate))
                / 1000.0;
            let mut captured = 0_u64;
            let mut played = 0_u64;
            // Merge independent device clocks, including output callbacks between captures.
            while captured < 64 {
                if captured * input_period as u64 * output_rate as u64
                    <= played * output_period as u64 * input_rate as u64
                {
                    let input: Vec<f32> = (0..input_period)
                        .map(|i| {
                            let position = captured * input_period as u64 + i as u64;
                            (0.25
                                * (std::f64::consts::TAU * 1000.0 * position as f64
                                    / input_rate as f64)
                                    .sin()) as f32
                        })
                        .collect();
                    capture.process(&input);
                    captured += 1;
                } else {
                    let before = metrics.played_frames.load(Ordering::Relaxed);
                    let mut output = vec![0.0; output_period];
                    playback.process(&mut output);
                    if metrics.played_frames.load(Ordering::Relaxed) > before {
                        for (i, sample) in output.iter().enumerate() {
                            let position = before + i as u64;
                            if position > 1024 {
                                let expected = 0.25
                                    * (std::f64::consts::TAU
                                        * 1000.0
                                        * (position as f64 / output_rate as f64 - delay))
                                        .sin();
                                assert!((*sample as f64 - expected).abs() < 0.001);
                            }
                        }
                    }
                    played += 1;
                }
                assert_eq!(metrics.faults.load(Ordering::Relaxed), 0,
                    "{input_rate}->{dsp_rate}->{output_rate}, periods {input_period}/{output_period}");
            }
            assert!(playback.primed);
            assert!(metrics.played_frames.load(Ordering::Relaxed) > 0);
            assert!(
                metrics.prime_frames.load(Ordering::Relaxed)
                    >= input_reserve(input_period, input_rate, output_rate)
            );
        }
    }

    #[test]
    fn stft_asym_48_khz_callbacks_preserve_the_neutral_delayed_signal() {
        const FRAMES: usize = 128;
        for mode in crate::pitch::StftMode::ALL {
            let args = [
                "--sample-rate",
                "48000",
                "--pitch-algorithm",
                "stft-asym",
                "--stft-mode",
                mode.name(),
            ];
            let (mut capture, mut playback, metrics) = callbacks::<f32>(FRAMES, 1, &args);
            let mut input = [0.0; FRAMES];
            let mut output = [0.0; FRAMES * 3];
            let mut rendered = Vec::new();
            for period in 0..10 {
                input[0] = if period == 0 { 0.25 } else { 0.0 };
                capture.process(&input);
                playback.process(&mut output);
                rendered.extend(output.as_chunks::<3>().0.iter().map(|frame| frame[0]));
                assert!(output
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .all(|frame| frame[1..] == [0.0; 2]));
            }
            assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
            let queue_start =
                rendered.len() - metrics.played_frames.load(Ordering::Relaxed) as usize;
            assert_eq!(rendered[queue_start + 512], 0.25, "{mode:?}");
            assert_eq!(rendered.iter().filter(|&&sample| sample != 0.0).count(), 1);
        }
    }

    #[test]
    fn fixed_native_aw_monitoring_delay_across_callback_orders() {
        for (rate, frames) in [(48_000, 20), (44_100, 128), (48_000, 128)] {
            let args = [
                "--backend",
                "cpal",
                "--frames",
                &frames.to_string(),
                "--sample-rate",
                &rate.to_string(),
                "--pitch-algorithm",
                "aw-sb-lppsola",
                "--pitch",
                "3",
            ];
            let options = Options::parse(args.map(String::from)).unwrap();
            let config = StreamConfig {
                channels: 1,
                sample_rate: rate,
                buffer_size: cpal::BufferSize::Fixed(frames as u32),
            };
            let mut reference: Option<Vec<f32>> = None;
            // Each pattern specifies whether output or input runs first in its period.
            // [false, true] starts with I1 → O1 → O2 → I2.
            // Input and output share the same sample ticks; order breaks ties.
            for order in [
                &[false][..],
                &[true],
                &[false, true],
                &[true, false],
                &[false, true, true, false],
            ] {
                let (mut capture, mut playback, metrics) = callbacks::<f32>(frames, 1, &args);
                playback.observe_input_period = true;
                playback.late_frames = preserve_monitoring_timeline(&config, &config).then_some(0);
                let mut rendered = Vec::new();
                let mut input = vec![0.0; frames];
                let mut output = vec![0.0; frames * 3];
                let periods = 4096 / frames;
                let startup_periods = if order[1 % order.len()] { 2 } else { 1 };
                for period in 0..periods {
                    for (offset, sample) in input.iter_mut().enumerate() {
                        let time = period * frames + offset;
                        *sample = match time {
                            0 => 0.15,
                            1024.. => 0.12 * (time as f32 * 0.014).sin(),
                            _ => 0.0,
                        };
                    }
                    let output_first = order[period % order.len()];
                    let instant = sample_tick(&metrics, period * frames);
                    if output_first {
                        playback.process_at(&mut output, instant);
                        capture.process_before_publish(&input, instant, || {});
                    } else {
                        capture.process_before_publish(&input, instant, || {});
                        playback.process_at(&mut output, instant);
                    }
                    rendered.extend(output.as_chunks::<3>().0.iter().map(|frame| frame[0]));
                    assert_eq!(
                        metrics.faults.load(Ordering::Relaxed),
                        0,
                        "{order:?}, period {period}"
                    );
                    assert_eq!(
                        metrics.played_frames.load(Ordering::Relaxed) as usize,
                        (period + 1).saturating_sub(startup_periods) * frames
                    );
                }
                assert_eq!(metrics.underruns.load(Ordering::Relaxed), 0);
                let (peak_index, peak) = rendered[..1024]
                    .iter()
                    .enumerate()
                    .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                    .unwrap();
                assert!(peak.abs() > 0.05);
                assert_eq!(
                    peak_index,
                    options.pitch.latency() + startup_periods * frames
                );
                assert_eq!(
                    peak_index * 100 <= rate as usize,
                    rate == 48_000 && frames == 20
                );
                let audio = &rendered[startup_periods * frames..];
                if let Some(reference) = &reference {
                    assert_eq!(audio, &reference[..audio.len()]);
                } else {
                    assert!(audio[2000..].iter().any(|sample| sample.abs() > 0.01));
                    reference = Some(audio.to_vec());
                }
            }
        }
    }

    #[test]
    fn fixed_native_aw_monitoring_discards_input_lead_at_startup() {
        const RATE: u32 = 48_000;
        const FRAMES: usize = 20;
        let args = [
            "--backend",
            "cpal",
            "--frames",
            "20",
            "--sample-rate",
            "48000",
            "--pitch-algorithm",
            "aw-sb-lppsola",
            "--pitch",
            "3",
        ];
        let options = Options::parse(args.map(String::from)).unwrap();
        let config = StreamConfig {
            channels: 1,
            sample_rate: RATE,
            buffer_size: cpal::BufferSize::Fixed(FRAMES as u32),
        };
        let render = |first_output_tick| {
            let (mut capture, mut playback, metrics) = callbacks::<f32>(FRAMES, 1, &args);
            playback.observe_input_period = true;
            playback.late_frames = preserve_monitoring_timeline(&config, &config).then_some(0);
            let mut rendered = vec![0.0; first_output_tick];
            // Input starts at tick 0 and publishes at ticks 1, 21, 41, 61, …
            // A first output at tick 62 therefore sees four published periods.
            for period in 0..160 {
                let input = std::array::from_fn::<_, FRAMES, _>(|offset| {
                    let sample = period * FRAMES + offset;
                    match sample {
                        0 => 0.15,
                        1024.. => 0.12 * (sample as f32 * 0.014).sin(),
                        _ => 0.0,
                    }
                });
                capture.process_before_publish(
                    &input,
                    sample_tick(&metrics, period * FRAMES),
                    || {},
                );
                let output_tick = period * FRAMES + 2;
                if output_tick >= first_output_tick {
                    let mut output = [f32::NAN; FRAMES * 3];
                    playback.process_at(&mut output, sample_tick(&metrics, output_tick));
                    rendered.extend(output.as_chunks::<3>().0.iter().map(|frame| frame[0]));
                }
            }
            assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
            assert_eq!(metrics.underruns.load(Ordering::Relaxed), 0);
            (rendered, playback.queue.len())
        };
        let (reference, _) = render(FRAMES + 2);
        let first_output_tick = 3 * FRAMES + 2;
        let (rendered, queued) = render(first_output_tick);
        let (peak_tick, peak) = rendered[..1024]
            .iter()
            .enumerate()
            .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
            .unwrap();
        assert!(peak.abs() > 0.05);
        assert!(peak_tick <= RATE as usize / 100, "peak at tick {peak_tick}");
        assert_eq!(peak_tick, options.pitch.latency() + FRAMES + 2);
        assert_eq!(queued, FRAMES);
        assert_eq!(
            rendered[first_output_tick..],
            reference[first_output_tick..]
        );
        assert!(rendered[2000..].iter().any(|sample| sample.abs() > 0.01));
    }

    #[test]
    fn fixed_native_aw_monitoring_keeps_its_timeline_when_publication_is_late() {
        const RATE: u32 = 48_000;
        const FRAMES: usize = 20;
        const PERIODS: usize = 160;
        // One-period late publish drains the remaining primed period (O2 empty → O3 soft
        // underrun). A 65-tick stall covers O1–O2 drain plus O3/O4 before the next input.
        const ONE_PERIOD_LATE: usize = 23;
        const MULTI_PERIOD_LATE: usize = 65;
        let args = [
            "--backend",
            "cpal",
            "--frames",
            "20",
            "--sample-rate",
            "48000",
            "--pitch-algorithm",
            "aw-sb-lppsola",
            "--pitch",
            "3",
        ];
        let options = Options::parse(args.map(String::from)).unwrap();
        let config = StreamConfig {
            channels: 1,
            sample_rate: RATE,
            buffer_size: cpal::BufferSize::Fixed(FRAMES as u32),
        };
        let mut reference = Vec::new();
        for (
            late_at,
            late_ticks,
            preroll_periods,
            first_output_tick,
            processing_ticks,
            expected_underruns,
        ) in [
            (&[][..], 0, 0, 2, 1, 0),
            (&[2, 100][..], ONE_PERIOD_LATE, 0, 2, 1, 2),
            (&[40][..], MULTI_PERIOD_LATE, 0, 2, 1, 3),
            (&[0][..], MULTI_PERIOD_LATE, 0, 2, 1, 3),
            (&[0][..], MULTI_PERIOD_LATE, 5, 2, 1, 3),
            (&[0][..], MULTI_PERIOD_LATE, 0, FRAMES - 1, 1, 2),
            (&[0][..], MULTI_PERIOD_LATE, 0, FRAMES + 2, 1, 2),
            (&[][..], 0, 0, FRAMES + 2, 3, 0),
        ] {
            let startup_late = late_at.first() == Some(&0);
            let (mut capture, mut playback, metrics) = callbacks::<f32>(FRAMES, 1, &args);
            playback.observe_input_period = true;
            playback.late_frames = preserve_monitoring_timeline(&config, &config).then_some(0);
            for _ in 0..preroll_periods {
                let mut output = [f32::NAN; FRAMES * 3];
                playback.process(&mut output);
                assert_eq!(output, [0.0; FRAMES * 3]);
            }
            assert!(!playback.primed);
            assert_eq!(metrics.underruns.load(Ordering::Relaxed), 0);
            // Index 0 is the start of input, including time before the first output.
            let mut rendered = vec![0.0; first_output_tick];
            let mut next_output = first_output_tick;
            let mut capture_ready = 0;
            let mut silent_output_periods = Vec::new();
            for period in 0..PERIODS {
                let input = std::array::from_fn::<_, FRAMES, _>(|offset| {
                    let sample = period * FRAMES + offset;
                    match sample {
                        0 => 0.15,
                        1024.. => 0.12 * (sample as f32 * 0.014).sin(),
                        _ => 0.0,
                    }
                });
                // The virtual clock counts 48 kHz sample ticks. Capture callbacks
                // serialize with one another, while output stays on its own clock.
                let ticks = if late_at.contains(&period) {
                    late_ticks
                } else {
                    processing_ticks
                };
                let capture_start = capture_ready.max(period * FRAMES);
                capture_ready = capture_start + ticks;
                capture.process_before_publish(
                    &input,
                    sample_tick(&metrics, capture_start),
                    || {
                        while next_output < capture_ready {
                            let before_underruns = metrics.underruns.load(Ordering::Relaxed);
                            let mut output = [f32::NAN; FRAMES * 3];
                            playback.process_at(&mut output, sample_tick(&metrics, next_output));
                            if metrics.underruns.load(Ordering::Relaxed) > before_underruns {
                                silent_output_periods.push(next_output);
                            }
                            rendered.extend(output.as_chunks::<3>().0.iter().map(|frame| frame[0]));
                            next_output += FRAMES;
                        }
                    },
                );
            }
            assert_eq!(metrics.input_blocks.load(Ordering::Relaxed), PERIODS as u64);
            assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
            assert_eq!(
                metrics.underruns.load(Ordering::Relaxed),
                expected_underruns
            );
            assert_eq!(playback.late_frames, Some(0));
            assert!(playback.primed);
            assert!(metrics.played_frames.load(Ordering::Relaxed) > 0);
            let (peak_tick, peak) = rendered[..1024]
                .iter()
                .enumerate()
                .max_by(|(_, a), (_, b)| a.abs().total_cmp(&b.abs()))
                .unwrap();
            assert!(peak.abs() > 0.05);
            assert!(peak_tick <= RATE as usize / 100, "peak at tick {peak_tick}");
            let output_phase = first_output_tick % FRAMES;
            assert_eq!(peak_tick, options.pitch.latency() + FRAMES + output_phase);
            if late_at.is_empty() {
                assert_eq!(
                    metrics.output_blocks.load(Ordering::Relaxed),
                    (PERIODS - 1) as u64
                );
                assert_eq!(
                    metrics.played_frames.load(Ordering::Relaxed),
                    ((PERIODS - 2) * FRAMES) as u64
                );
                reference = rendered[first_output_tick..].to_vec();
            } else {
                assert_eq!(silent_output_periods.len() as u64, expected_underruns);
                for &tick in &silent_output_periods {
                    assert_eq!(&rendered[tick..tick + FRAMES], &[0.0; FRAMES]);
                }
                // Late samples are discarded to the playback timeline, so speech returns
                // after the soft-underrun gap without growing monitoring delay.
                let resume_at = silent_output_periods.last().unwrap() + 3 * FRAMES;
                assert!(
                    rendered[resume_at..]
                        .iter()
                        .any(|sample| sample.abs() > 0.01),
                    "expected speech after soft-underrun catch-up"
                );
                if startup_late {
                    assert_eq!(
                        silent_output_periods,
                        (1..=expected_underruns as usize)
                            .map(|period| first_output_tick + period * FRAMES)
                            .collect::<Vec<_>>()
                    );
                    assert_eq!(
                        &rendered[resume_at..],
                        &reference[resume_at - output_phase..rendered.len() - output_phase]
                    );
                } else if expected_underruns == 2 {
                    for (period, (actual, expected)) in rendered[first_output_tick..]
                        .as_chunks::<FRAMES>()
                        .0
                        .iter()
                        .zip(reference.as_chunks::<FRAMES>().0)
                        .enumerate()
                    {
                        if silent_output_periods.contains(&(first_output_tick + period * FRAMES)) {
                            assert_eq!(actual, &[0.0; FRAMES], "period {period}");
                        } else {
                            assert_eq!(actual, expected, "period {period}");
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn hard_underrun_still_stops_non_monitoring_periods() {
        let (mut capture, mut playback, metrics) = callbacks::<f32>(20, 1, &[]);
        playback.observe_input_period = true;
        let mut output = [0.0; 60];
        capture.process(&[0.25; 20]);
        capture.process(&[0.25; 20]);
        playback.process(&mut output);
        assert!(playback.primed);
        playback.process(&mut output);
        assert_eq!(playback.queue.len(), 0);
        playback.process(&mut output); // O3 runs before the next input publishes.
        assert_eq!(metrics.faults.load(Ordering::Relaxed), UNDERRUN);
        assert_eq!(metrics.underruns.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn playback_primes_for_observed_host_period() {
        let (mut capture, mut playback, metrics) = callbacks::<f32>(32, 1, &[]);
        playback.observe_input_period = true;

        let mut output = [0.0; 32 * 3];
        capture.process(&[0.25; 64]);
        playback.process(&mut output);
        assert!(!playback.primed);
        assert_eq!(metrics.prime_frames.load(Ordering::Relaxed), 128);
        capture.process(&[0.25; 64]);
        playback.process(&mut output);
        assert!(playback.primed);
        assert_eq!(output[0], 0.25);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn queue_capacity_covers_converted_periods_at_extreme_supported_rates() {
        assert_eq!(input_reserve(128, 44100, 192000), 1116);
        assert_eq!(queue_layout(128, 48000, 48000), (256, 32768));
        let (reserve, capacity) = queue_layout(8192, 8000, 192000);
        assert_eq!(reserve, 393216);
        assert!(capacity >= reserve * 4 && capacity.is_power_of_two());
    }

    #[test]
    fn resampled_neutral_voice_preserves_frequency_and_declared_delay() {
        let options = Options::parse(["--pitch", "0"].map(String::from)).unwrap();
        let (queue, mut output) = audio_queue::channel::<f32>(16384);
        let metrics = Arc::new(Metrics::with_sample_rate(128, 44100));
        metrics.active.store(true, Ordering::Release);
        let mut capture = ResampledCapture {
            input_channel: 2,
            preview: None,
            channels: 2,
            input_rate: 96000,
            input_converter: crate::dsp::resample::RateConverter::new(96000, 48000).unwrap(),
            output_converter: crate::dsp::resample::RateConverter::new(48000, 44100).unwrap(),
            processor: AudioProcessor::new(
                48000,
                1,
                DspSettings::from(&options),
                crate::mute::Mute::shared(),
            )
            .unwrap(),
            queue,
            metrics: metrics.clone(),
        };
        let input: Vec<f32> = (0..9600)
            .flat_map(|i| {
                [
                    0.9,
                    (0.25 * (std::f64::consts::TAU * 1000.0 * i as f64 / 96000.0).sin()) as f32,
                ]
            })
            .collect();
        for chunk in input.chunks(254) {
            capture.process(chunk);
        }
        let delay = (crate::dsp::resample::RateConverter::delay_ms(96000, 48000)
            + crate::dsp::resample::RateConverter::delay_ms(48000, 44100))
            / 1000.0;
        let mut index = 0;
        while let Some(sample) = output.pop() {
            if index > 1024 {
                let expected = 0.25
                    * (std::f64::consts::TAU * 1000.0 * (index as f64 / 44100.0 - delay)).sin();
                assert!((sample as f64 - expected).abs() < 0.001);
            }
            index += 1;
        }
        assert_eq!(index, 4410);
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn resampled_capture_maps_every_format_pair_without_callback_allocations() {
        fn check<I: Sample, O: Sample + Send>() {
            for pitch in ["0", "3", "12"] {
                let options = Options::parse(["--pitch", pitch].map(String::from)).unwrap();
                let (queue, mut output) = audio_queue::channel::<O>(16384);
                let metrics = Arc::new(Metrics::with_sample_rate(128, 44100));
                metrics.active.store(true, Ordering::Release);
                let mut capture = ResampledCapture {
                    input_channel: 2,
                    preview: None,
                    channels: 2,
                    input_rate: 96000,
                    input_converter: crate::dsp::resample::RateConverter::new(96000, 48000)
                        .unwrap(),
                    output_converter: crate::dsp::resample::RateConverter::new(48000, 44100)
                        .unwrap(),
                    processor: AudioProcessor::new(
                        48000,
                        1,
                        DspSettings::from(&options),
                        crate::mute::Mute::shared(),
                    )
                    .unwrap(),
                    queue,
                    metrics: metrics.clone(),
                };
                // An unselected nonzero channel must never leak into the mono path.
                let input = [I::from_normalized(0.8), I::default()].repeat(9600);
                COUNT.with(|count| count.set(Some(0)));
                DEALLOCATIONS.with(|count| count.set(Some(0)));
                let start = Instant::now();
                for chunk in input.chunks(146) {
                    capture.process(chunk);
                }
                let elapsed = start.elapsed();
                assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
                assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
                assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
                assert_eq!(metrics.nonzero.load(Ordering::Relaxed), 0);
                assert_eq!(output.len(), 4410);
                while let Some(sample) = output.pop() {
                    assert_eq!(sample.normalized(), 0.0);
                }
                eprintln!(
                    "resampling {:?}->{:?}, pitch {pitch}: {elapsed:?}/100 ms",
                    std::any::type_name::<I>(),
                    std::any::type_name::<O>()
                );
            }
        }
        check::<f32, f32>();
        check::<f32, i32>();
        check::<f32, i16>();
        check::<i32, f32>();
        check::<i32, i32>();
        check::<i32, i16>();
        check::<i16, f32>();
        check::<i16, i32>();
        check::<i16, i16>();
    }

    #[test]
    fn capture_dsp_queue_and_playback_allocate_nothing() {
        let (mut capture, mut playback, metrics) = callbacks::<f32>(
            64,
            2,
            &["--pitch", "3", "--gate", "on", "--auto-level", "on"],
        );
        let input = [0.1; 128];
        let mut output = [0.0; 192];
        COUNT.with(|count| count.set(Some(0)));
        DEALLOCATIONS.with(|count| count.set(Some(0)));
        capture.process(&input);
        for _ in 0..128 {
            capture.process(&input);
            playback.process(&mut output);
        }
        assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
        assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
        assert_eq!(metrics.faults.load(Ordering::Relaxed), 0);
    }
}
