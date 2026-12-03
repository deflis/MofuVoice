//! Direct ASIO duplex processing via asio-sys public Driver APIs.
use crate::live_dsp::{LiveDsp, NativePath, Route, RunControl, RunSignals};
use crate::{dsp::Sample, RATE};
use asio_sys::{
    AsioBufferInfo, AsioDriverEvent, AsioMessageSelectors, AsioStreams, BufferCallbackId,
    BufferPreference, BufferSizeRange, CallbackInfo, Driver, DriverEventCallbackId,
};
use std::{
    cell::UnsafeCell,
    error::Error,
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Instant,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;
/// ASIO and asio-sys share one process-global buffer set; only one Engine may own it.
static ENGINE_OWNED: AtomicBool = AtomicBool::new(false);

pub(crate) struct EngineOwner;
impl EngineOwner {
    pub(crate) fn try_acquire() -> Result<Self> {
        if ENGINE_OWNED
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("Another ASIO engine is already active".into());
        }
        Ok(Self)
    }
}
impl Drop for EngineOwner {
    fn drop(&mut self) {
        ENGINE_OWNED.store(false, Ordering::SeqCst);
    }
}

const OK: i32 = 0;
const SUCCESS: i32 = 0x3f4847a0;
const RESET: u32 = 1;
const RESYNC: u32 = 2;
const RATE_CHANGE: u32 = 4;
const INVALID_BUFFER: u32 = 8;
const OVERLOAD: u32 = 16;
const REENTRY: u32 = 32;

fn check(code: i32, operation: &str) -> Result<()> {
    if code == OK || code == SUCCESS {
        Ok(())
    } else {
        Err(format!("{operation} failed: ASIO error {code}").into())
    }
}

/// Matches the ASIO SDK `ASIOChannelInfo` layout used by asio-sys bindgen.
#[repr(C)]
struct ChannelInfo {
    channel: i32,
    is_input: i32,
    is_active: i32,
    channel_group: i32,
    type_: i32,
    name: [i8; 32],
}

// asio-sys keeps ASIOGetChannelInfo behind the private `asio_import` module; bind the
// MSVC C++ export so every allocated channel's sample type can still be validated.
unsafe extern "C" {
    #[link_name = "\x01?ASIOGetChannelInfo@@YAJPEAUASIOChannelInfo@@@Z"]
    fn asio_get_channel_info(info: *mut ChannelInfo) -> i32;
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Format {
    F32,
    I32,
    I16,
}
impl Format {
    fn from_raw(value: i32) -> Result<Self> {
        match value {
            19 => Ok(Self::F32), // ASIOSTFloat32LSB
            18 => Ok(Self::I32), // ASIOSTInt32LSB
            16 => Ok(Self::I16), // ASIOSTInt16LSB
            _ => Err(format!(
                "Unsupported ASIO format {value}; expected little-endian f32/i32/i16"
            )
            .into()),
        }
    }
    fn bytes(self) -> usize {
        if self == Self::I16 {
            2
        } else {
            4
        }
    }
}

pub struct Configuration {
    inputs: usize,
    outputs: usize,
    format: Format,
    rate: f64,
    min: i32,
    max: i32,
    preferred: BufferPreference,
}
impl Configuration {
    pub fn query(driver: &Driver) -> Result<Self> {
        let channels = driver.channels()?;
        if channels.ins < 1 || channels.outs < 1 || channels.ins > 512 || channels.outs > 512 {
            return Err("ASIO requires 1..512 input and output channels".into());
        }
        let mut format = None;
        for input in [true, false] {
            let count = if input { channels.ins } else { channels.outs };
            for channel in 0..count {
                // Zero is a valid initial representation for the SDK channel-info POD.
                let mut info = ChannelInfo {
                    channel,
                    is_input: i32::from(input),
                    is_active: 0,
                    channel_group: 0,
                    type_: 0,
                    name: [0; 32],
                };
                // SAFETY: driver is initialized; info is writable and lives through the call.
                check(
                    unsafe { asio_get_channel_info(&mut info) },
                    "ASIOGetChannelInfo",
                )?;
                let current = Format::from_raw(info.type_)?;
                if format.is_some_and(|previous| previous != current) {
                    return Err(
                        "All selected input/output channels must have the same format".into(),
                    );
                }
                format = Some(current);
            }
        }
        let BufferSizeRange {
            min,
            max,
            preferred,
        } = driver.buffersize_range()?;
        Ok(Self {
            inputs: channels.ins as usize,
            outputs: channels.outs as usize,
            format: format.expect("channels validated"),
            rate: driver.sample_rate()?,
            min,
            max,
            preferred,
        })
    }
    pub fn audio_configuration(&self) -> crate::backend::AudioConfiguration {
        crate::backend::AudioConfiguration {
            device: String::new(),
            output_device: String::new(),
            sample_rate: self.rate,
            inputs: self.inputs,
            outputs: self.outputs,
        }
    }
    pub fn print(&self) {
        println!("{}", self.summary());
    }
    pub fn summary(&self) -> String {
        let preferred = match self.preferred {
            BufferPreference::Only(size) | BufferPreference::Preferred(size) => size,
            BufferPreference::Stepped { preferred, .. } => preferred,
        };
        let granularity = match self.preferred {
            // asio-sys maps ASIO granularity -1 (power-of-two) to Only.
            BufferPreference::Only(_) => -1,
            // asio-sys maps ASIO granularity 0 (preferred-only) to Preferred.
            BufferPreference::Preferred(_) => 0,
            BufferPreference::Stepped { step, .. } => step as i32,
        };
        format!("Input/output: {}/{} channels, {:?}, {} Hz; buffer min/max/preferred={}/{}/{}, granularity={}", self.inputs, self.outputs, self.format, self.rate, self.min, self.max, preferred, granularity)
    }
    pub fn validate(&self, frames: u32) -> Result<()> {
        self.validate_rate(frames, RATE)
    }
    pub fn validate_rate(&self, frames: u32, rate: u32) -> Result<()> {
        crate::validate_sample_rate(rate)?;
        crate::audio::DspChain::validate_block_frames(frames as usize)?;
        if self.rate != rate as f64 {
            return Err(format!(
                "Driver currently runs at {} Hz; set the ASIO driver to {rate} Hz to match the selected sample rate",
                self.rate
            )
            .into());
        }
        if !buffer_supported(frames, self.min, self.max, self.preferred) {
            let preferred = match self.preferred {
                BufferPreference::Only(size) | BufferPreference::Preferred(size) => size,
                BufferPreference::Stepped { preferred, .. } => preferred,
            };
            let granularity = match self.preferred {
                BufferPreference::Only(_) => -1,
                BufferPreference::Preferred(_) => 0,
                BufferPreference::Stepped { step, .. } => step as i32,
            };
            return Err(format!("Requested {frames} frames not supported by ASIO min/max/preferred={}/{}/{}, granularity={}; specify the current size explicitly", self.min, self.max, preferred, granularity).into());
        }
        Ok(())
    }
}

fn buffer_supported(frames: u32, min: i32, max: i32, preferred: BufferPreference) -> bool {
    if min < 1 || max < min || frames < min as u32 || frames > max as u32 {
        return false;
    }
    match preferred {
        // asio-sys maps ASIO granularity -1 (power-of-two) to Only.
        BufferPreference::Only(_) => frames.is_power_of_two(),
        // asio-sys maps ASIO granularity 0 (preferred-only) to Preferred.
        BufferPreference::Preferred(size) => frames == size,
        BufferPreference::Stepped { step, .. } => {
            step > 0 && (frames - min as u32).is_multiple_of(step)
        }
    }
}

#[derive(Default)]
struct Metrics {
    blocks: AtomicU64,
    nonzero: AtomicU64,
    max_ns: AtomicU64,
    late: AtomicU64,
    faults: AtomicU32,
    latencies_changed: AtomicBool,
    signals: Arc<RunSignals>,
}
impl Metrics {
    fn fault(&self, reason: u32) {
        self.faults.fetch_or(reason, Ordering::Relaxed);
        self.signals.fault();
    }
}
fn handle_event(metrics: &Metrics, expected_rate: f64, event: AsioDriverEvent) -> bool {
    match event {
        AsioDriverEvent::Message { selector, value } => match selector {
            AsioMessageSelectors::kAsioSelectorSupported => {
                matches!(
                    value,
                    v if v == AsioMessageSelectors::kAsioOverload as i32
                        || v == AsioMessageSelectors::kAsioBufferSizeChange as i32
                )
            }
            // Master treated BufferSizeChange like ResetRequest: restart is required.
            AsioMessageSelectors::kAsioResetRequest
            | AsioMessageSelectors::kAsioBufferSizeChange => {
                metrics.fault(RESET);
                true
            }
            AsioMessageSelectors::kAsioResyncRequest => {
                metrics.fault(RESYNC);
                true
            }
            AsioMessageSelectors::kAsioLatenciesChanged => {
                metrics.latencies_changed.store(true, Ordering::Relaxed);
                true
            }
            AsioMessageSelectors::kAsioOverload => {
                metrics.fault(OVERLOAD);
                true
            }
            _ => false,
        },
        AsioDriverEvent::SampleRateChanged(new_rate) => {
            if !new_rate.is_finite() || (new_rate - expected_rate).abs() >= 1.0 {
                metrics.fault(RATE_CHANGE);
            }
            false
        }
    }
}

struct CallbackState {
    sample_rate: u32,
    input_channel: usize,
    output_channels: Vec<usize>,
    frames: usize,
    format: Format,
    active: AtomicBool,
    processing: AtomicBool,
    metrics: Arc<Metrics>,
    dsp: UnsafeCell<Option<LiveDsp>>,
    scratch: UnsafeCell<Vec<f64>>,
    /// Buffer descriptors copied after prepare; valid until dispose. Callback reads these
    /// without locking the shared `AsioStreams` mutex.
    input_buffers: OnceLock<Vec<AsioBufferInfo>>,
    output_buffers: OnceLock<Vec<AsioBufferInfo>>,
}
// SAFETY: ASIO delivers callbacks on one thread; the control thread only touches DSP after stop.
unsafe impl Send for CallbackState {}
unsafe impl Sync for CallbackState {}

impl CallbackState {
    unsafe fn process<T: Sample>(
        &self,
        input_infos: &[AsioBufferInfo],
        output_infos: &[AsioBufferInfo],
        index: usize,
    ) -> u64 {
        // SAFETY: open validates distinct, aligned buffers of frames*T bytes. ASIO owns them
        // until dispose; the callback's processing guard excludes simultaneous buffer writers.
        let input = unsafe {
            std::slice::from_raw_parts(
                input_infos[self.input_channel - 1].buffers[index].cast::<T>(),
                self.frames,
            )
        };
        let mut nonzero = 0;
        for (channel, info) in output_infos.iter().enumerate() {
            let output = unsafe {
                std::slice::from_raw_parts_mut(info.buffers[index].cast::<T>(), self.frames)
            };
            if channel == self.output_channels[0] - 1 {
                // SAFETY: only the callback holding the processing guard accesses DSP.
                // The control thread never reads or mutates it during streaming.
                let dsp = unsafe { &mut *self.dsp.get() };
                // SAFETY: the processing guard gives this callback exclusive scratch access.
                let scratch = unsafe { &mut *self.scratch.get() };
                if let Some(dsp) = dsp.as_mut() {
                    if dsp.begin_callback() {
                        if let Ok(count) =
                            dsp.process(input, output, scratch, crate::audio::preserve_sample)
                        {
                            nonzero = count;
                            crate::spectrum::push_output_samples(output);
                        }
                    } else {
                        output.fill(T::default());
                    }
                } else {
                    output.fill(T::default());
                }
            } else if self.output_channels.contains(&(channel + 1)) {
                let source = unsafe {
                    std::slice::from_raw_parts(
                        output_infos[self.output_channels[0] - 1].buffers[index].cast::<T>(),
                        self.frames,
                    )
                };
                output.copy_from_slice(source);
            } else {
                output.fill(T::default());
            }
        }
        nonzero
    }
    fn validate_pointers(
        &self,
        input: &asio_sys::AsioStream,
        output: &asio_sys::AsioStream,
    ) -> Result<()> {
        let bytes = self
            .frames
            .checked_mul(self.format.bytes())
            .ok_or("ASIO buffer size overflow")?;
        let mut ranges = Vec::new();
        for info in input.buffer_infos.iter().chain(output.buffer_infos.iter()) {
            for buffer in info.buffers {
                let start = buffer as usize;
                if start == 0 || !start.is_multiple_of(self.format.bytes()) {
                    return Err("ASIO returned null or misaligned buffers".into());
                }
                let end = start
                    .checked_add(bytes)
                    .ok_or("ASIO buffer address overflow")?;
                if ranges.iter().any(|&(a, b)| start < b && a < end) {
                    return Err("ASIO returned overlapping input/output buffers".into());
                }
                ranges.push((start, end));
            }
        }
        Ok(())
    }
}

fn process_callback(state: &CallbackState, info: &CallbackInfo) {
    if !state.active.load(Ordering::Acquire) {
        return;
    }
    let index = info.buffer_index;
    if !(0..=1).contains(&index) {
        state.metrics.fault(INVALID_BUFFER);
        return;
    }
    if state.processing.swap(true, Ordering::Acquire) {
        state.metrics.fault(REENTRY);
        return;
    }
    let start = Instant::now();
    let (Some(input_infos), Some(output_infos)) =
        (state.input_buffers.get(), state.output_buffers.get())
    else {
        state.metrics.fault(INVALID_BUFFER);
        state.processing.store(false, Ordering::Release);
        return;
    };
    // SAFETY: index checked, buffers immutable since preparation, exclusive callback writer.
    let nonzero = unsafe {
        match state.format {
            Format::F32 => state.process::<f32>(input_infos, output_infos, index as usize),
            Format::I32 => state.process::<i32>(input_infos, output_infos, index as usize),
            Format::I16 => state.process::<i16>(input_infos, output_infos, index as usize),
        }
    };
    state.metrics.nonzero.fetch_add(nonzero, Ordering::Relaxed);
    let ns = start.elapsed().as_nanos().min(u64::MAX as u128) as u64;
    state.metrics.max_ns.fetch_max(ns, Ordering::Relaxed);
    if ns > state.frames as u64 * 1_000_000_000 / state.sample_rate as u64 {
        state.metrics.late.fetch_add(1, Ordering::Relaxed);
    }
    state.metrics.blocks.fetch_add(1, Ordering::Relaxed);
    state.processing.store(false, Ordering::Release);
}

/// Query only; never change the driver's clock or allocate audio buffers.
/// The caller keeps the initialized driver alive and excludes an active stream.
pub(crate) fn supported_sample_rates(driver: &Driver) -> Result<Vec<u32>> {
    let mut rates = Vec::new();
    for rate in crate::SAMPLE_RATES {
        if driver.can_sample_rate(rate as f64)? {
            rates.push(rate);
        }
    }
    Ok(rates)
}

pub use crate::audio::DspSettings;
/// Dispose and destroy are ordered after the stop/detach proof. Any failure
/// permanently disarms native cleanup while keeping ownership with the caller.
struct NativeRelease {
    prepared: bool,
    retained: bool,
}
impl NativeRelease {
    fn finish(&mut self, quiesced: bool, driver: &mut Option<Box<dyn NativeDriver>>) -> Result<()> {
        if self.retained || !quiesced {
            self.retained = true;
            return Err("ASIO native resources remain held".into());
        }
        if self.prepared {
            if let Some(driver) = driver.as_ref() {
                if let Err(error) = driver.dispose_buffers() {
                    self.retained = true;
                    return Err(error.into());
                }
            }
            self.prepared = false;
        }
        if let Some(owned) = driver.take() {
            if let Err((owned, error)) = owned.destroy_owned() {
                *driver = Some(owned);
                self.retained = true;
                return Err(format!("ASIO driver destruction unconfirmed: {error:?}").into());
            }
        }
        Ok(())
    }
}

// Native calls stay on the device owner thread. Keeping this boundary separate
// from the callback lets teardown failures be injected without touching a driver.
type DriverError = asio_sys::AsioError;
type DestroyResult = std::result::Result<(), (Box<dyn NativeDriver>, Option<DriverError>)>;
trait NativeDriver {
    fn start(&self) -> std::result::Result<(), DriverError>;
    fn stop(&self) -> std::result::Result<(), DriverError>;
    fn stop_after_failed_start(&self) -> std::result::Result<(), DriverError>;
    fn latencies(&self) -> std::result::Result<asio_sys::Latencies, DriverError>;
    fn remove_callback(&self, id: BufferCallbackId);
    fn remove_event_callback(&self, id: DriverEventCallbackId);
    fn dispose_buffers(&self) -> std::result::Result<(), DriverError>;
    fn destroy_owned(self: Box<Self>) -> DestroyResult;
}

impl NativeDriver for Driver {
    fn start(&self) -> std::result::Result<(), DriverError> {
        Driver::start(self)
    }
    fn stop(&self) -> std::result::Result<(), DriverError> {
        Driver::stop(self)
    }
    fn stop_after_failed_start(&self) -> std::result::Result<(), DriverError> {
        Driver::stop_after_failed_start(self)
    }
    fn latencies(&self) -> std::result::Result<asio_sys::Latencies, DriverError> {
        Driver::latencies(self)
    }
    fn remove_callback(&self, id: BufferCallbackId) {
        Driver::remove_callback(self, id);
    }
    fn remove_event_callback(&self, id: DriverEventCallbackId) {
        Driver::remove_event_callback(self, id);
    }
    fn dispose_buffers(&self) -> std::result::Result<(), DriverError> {
        Driver::dispose_buffers(self)
    }
    fn destroy_owned(self: Box<Self>) -> DestroyResult {
        Driver::destroy_owned(*self)
            .map_err(|(driver, error)| (Box::new(driver) as Box<dyn NativeDriver>, error))
    }
}

pub struct Engine {
    run: Arc<RunControl>,
    configuration: crate::backend::AudioConfiguration,
    details: String,
    driver: Option<Box<dyn NativeDriver>>,
    state: Arc<CallbackState>,
    streams: Arc<Mutex<AsioStreams>>,
    callback_id: Option<BufferCallbackId>,
    event_id: Option<DriverEventCallbackId>,
    native_release: NativeRelease,
    running: bool,
    start_failed: bool,
    stop_failed: bool,
    /// Released after Drop disposes buffers so a rejected second open never tears down the first.
    owner: Option<EngineOwner>,
}
/// Neither start nor buffer callback registration has been attempted here.
pub(crate) fn release_unstarted(
    driver: Driver,
    owner: EngineOwner,
    run: &RunControl,
) -> Result<()> {
    if let Err(error) = driver.dispose_buffers() {
        run.retain_native();
        std::mem::forget((driver, owner));
        return Err(format!("ASIO buffer release failed: {error}").into());
    }
    if let Err((driver, error)) = driver.destroy_owned() {
        run.retain_native();
        std::mem::forget((driver, owner));
        return Err(format!("ASIO driver release failed: {error:?}").into());
    }
    Ok(())
}

pub(crate) struct OpenConfig<'a> {
    pub(crate) frames: u32,
    pub(crate) rate: u32,
    pub(crate) routing: &'a crate::backend::ChannelRouting,
    pub(crate) dsp: DspSettings,
    pub(crate) mute: std::sync::Arc<crate::mute::Mute>,
}

impl Engine {
    pub fn set_device_name(&mut self, name: &str) {
        self.configuration.device = name.to_string();
        self.configuration.output_device = name.to_string();
    }
    pub(crate) fn open_with_sample_rate(
        driver: Driver,
        owner: EngineOwner,
        open: OpenConfig<'_>,
        run: Arc<RunControl>,
    ) -> Result<Self> {
        let OpenConfig {
            frames,
            rate,
            routing,
            dsp,
            mute,
        } = open;
        let initialized = (|| -> Result<_> {
            if !run.allow_opening_call() {
                return Err(crate::backend::OpeningCancelled.into());
            }
            let config = Configuration::query(&driver)?;
            if !run.allow_opening_call() {
                return Err(crate::backend::OpeningCancelled.into());
            }
            config.validate_rate(frames, rate)?;
            routing.validate(config.inputs, config.outputs)?;
            let dsp = configure_dsp(&run, config.format, rate, frames, dsp, mute)?;
            Ok((config, dsp))
        })();
        let (config, dsp) = match initialized {
            Ok(pair) => pair,
            Err(error) => {
                run.stop();
                release_unstarted(driver, owner, &run)?;
                return Err(error);
            }
        };
        let input_channel = routing.input_channel;
        let mut output_channels = routing.output_channels.clone();
        output_channels.sort_unstable();
        let state = Arc::new(CallbackState {
            sample_rate: rate,
            input_channel,
            output_channels,
            frames: frames as usize,
            format: config.format,
            active: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            metrics: Arc::new(Metrics {
                signals: run.signals.clone(),
                ..Metrics::default()
            }),
            dsp: UnsafeCell::new(Some(dsp)),
            scratch: UnsafeCell::new(vec![0.0; frames as usize]),
            input_buffers: OnceLock::new(),
            output_buffers: OnceLock::new(),
        });
        let streams_slot = driver.streams();
        let prepared = (|| -> Result<()> {
            if !run.allow_opening_call() {
                return Err(crate::backend::OpeningCancelled.into());
            }
            let mut held = streams_slot
                .lock()
                .map_err(|_| "ASIO stream lock poisoned")?;
            *held = driver.prepare_duplex(config.inputs, config.outputs, frames as i32)?;
            let (Some(input), Some(output)) = (&held.input, &held.output) else {
                return Err("ASIO failed to prepare duplex buffers".into());
            };
            state.validate_pointers(input, output)?;
            state
                .input_buffers
                .set(input.buffer_infos.clone())
                .map_err(|_| "ASIO input buffers already installed")?;
            state
                .output_buffers
                .set(output.buffer_infos.clone())
                .map_err(|_| "ASIO output buffers already installed")?;
            for info in &output.buffer_infos {
                for buffer in info.buffers {
                    unsafe {
                        ptr::write_bytes(buffer, 0, frames as usize * config.format.bytes());
                    }
                }
            }
            if !run.allow_opening_call() {
                return Err(crate::backend::OpeningCancelled.into());
            }
            if driver.sample_rate()? != rate as f64 {
                return Err("Driver rate changed during buffer preparation".into());
            }
            Ok(())
        })();
        if let Err(error) = prepared {
            run.stop();
            release_unstarted(driver, owner, &run)?;
            return Err(error);
        }
        if !run.allow_opening_call() {
            release_unstarted(driver, owner, &run)?;
            return Err(crate::backend::OpeningCancelled.into());
        }
        let callback_state = Arc::clone(&state);
        let callback_id = driver.add_callback(move |info| {
            process_callback(&callback_state, info);
        });
        let event_metrics = Arc::clone(&state.metrics);
        let expected_rate = rate as f64;
        let event_id = driver
            .add_event_callback(move |event| handle_event(&event_metrics, expected_rate, event));
        Ok(Self {
            run,
            configuration: config.audio_configuration(),
            details: config.summary(),
            driver: Some(Box::new(driver)),
            state,
            streams: streams_slot,
            callback_id: Some(callback_id),
            event_id: Some(event_id),
            native_release: NativeRelease {
                prepared: true,
                retained: false,
            },
            running: false,
            owner: Some(owner),
            start_failed: false,
            stop_failed: false,
        })
    }
    fn driver(&self) -> &dyn NativeDriver {
        self.driver
            .as_deref()
            .expect("ASIO engine owned without a driver")
    }
    pub fn start(&mut self) -> Result<()> {
        if !self.run.allow_opening_call() {
            return Ok(());
        }
        self.state.active.store(true, Ordering::Release);
        self.start_failed = true;
        if let Err(error) = self.driver().start() {
            self.state.active.store(false, Ordering::Release);
            self.run.stop();
            return Err(error.into());
        }
        self.start_failed = false;
        self.running = true;
        Ok(())
    }
    pub fn stop(&mut self) -> Result<()> {
        self.run.stop();
        self.state.active.store(false, Ordering::Release);
        if self.stop_failed {
            return Err("ASIO quiescence was not confirmed".into());
        }
        let result = if self.start_failed {
            self.driver().stop_after_failed_start()
        } else if self.running {
            self.driver().stop()
        } else {
            Ok(())
        };
        self.stop_failed = result.is_err();
        self.running = false;
        self.start_failed = false;
        self.detach_callbacks();
        result.map_err(Into::into)
    }
    fn release_native(&mut self) -> Result<()> {
        let quiesced =
            !self.stop_failed && !self.running && !self.start_failed && self.callback_id.is_none();
        let result = self.native_release.finish(quiesced, &mut self.driver);
        if result.is_err() {
            self.run.retain_native();
        } else {
            self.owner.take();
        }
        result
    }
    pub fn blocks(&self) -> u64 {
        self.state.metrics.blocks.load(Ordering::Relaxed)
    }
    pub fn report(&self) {
        println!("{}", self.summary());
    }
    pub fn summary(&self) -> String {
        let metrics = &self.state.metrics;
        let (_, _, metadata) = self.run.metadata().expect("ASIO DSP configuration missing");
        let latency = metadata.active_samples;
        let neutral = metadata.neutral_samples;
        // asio-sys CallbackInfo does not expose ASIO sample positions, so timestamp and gap
        // counters are unavailable rather than reported as a false zero.
        format!("duplex blocks={}; frames={}; active DSP={latency} samples ({:.2} ms), neutral DSP={neutral} samples; nonzero input samples={}; max callback={:.3} us; deadline misses={}; timestamp blocks=unavailable; sample-position gaps=unavailable; fault flags=0x{:x}", self.blocks(), self.state.frames, latency as f64 * 1000.0 / self.configuration.sample_rate, metrics.nonzero.load(Ordering::Relaxed), metrics.max_ns.load(Ordering::Relaxed) as f64 / 1000.0, metrics.late.load(Ordering::Relaxed), metrics.faults.load(Ordering::Relaxed))
    }
    pub fn print_latencies(&self) -> Result<()> {
        println!("{}", self.latency_summary()?);
        Ok(())
    }
    pub fn latency_summary(&self) -> Result<String> {
        if self.stop_failed {
            return Err("ASIO stopped latency unavailable".into());
        }
        let latencies = self.driver().latencies()?;
        Ok(format!("Driver-reported ASIO latency: input={} samples ({:.3} ms), output={} samples ({:.3} ms). Not a microphone round-trip measurement.", latencies.input, latencies.input as f64 * 1000.0 / self.configuration.sample_rate, latencies.output, latencies.output as f64 * 1000.0 / self.configuration.sample_rate))
    }
    pub fn check_events(&self) -> Result<()> {
        let faults = self.state.metrics.faults.load(Ordering::Relaxed);
        if faults != 0 {
            return Err(format!("ASIO requests restart or reports invalid processing (flags 0x{faults:x}: reset=1,resync=2,rate=4,buffer=8,overload=16,reentry=32)").into());
        }
        Ok(())
    }
    pub fn check_test_result(&self) -> Result<()> {
        if self.blocks() == 0 {
            return Err("No full-duplex ASIO callbacks observed".into());
        }
        if self.state.metrics.late.load(Ordering::Relaxed) != 0 {
            return Err("ASIO test had deadline misses".into());
        }
        Ok(())
    }
    fn detach_callbacks(&mut self) {
        if let Some(id) = self.callback_id.take() {
            self.driver().remove_callback(id);
        }
        if let Some(id) = self.event_id.take() {
            self.driver().remove_event_callback(id);
        }
    }
}
impl crate::backend::AudioStream for Engine {
    fn configuration(&self) -> crate::backend::AudioConfiguration {
        self.configuration.clone()
    }
    fn details(&self) -> String {
        self.details.clone()
    }
    fn start(&mut self) -> Result<()> {
        Engine::start(self)
    }
    fn stop(&mut self) -> Result<()> {
        Engine::stop(self)
    }
    fn release_processing(&mut self) {
        if self.callback_id.is_none() {
            // SAFETY: remove_callback synchronized with and detached the only reader.
            unsafe { (&mut *self.state.dsp.get()).take() };
        }
    }
    fn release(&mut self) -> Result<()> {
        self.release_native()
    }
    fn latency_stale(&self) -> bool {
        self.state.metrics.latencies_changed.load(Ordering::Relaxed)
    }
    fn blocks(&self) -> u64 {
        Engine::blocks(self)
    }
    fn telemetry(&self) -> crate::backend::AudioTelemetry {
        let metrics = &self.state.metrics;
        crate::backend::AudioTelemetry {
            blocks: self.blocks(),
            nonzero_samples: metrics.nonzero.load(Ordering::Relaxed),
            max_callback_us: metrics.max_ns.load(Ordering::Relaxed) as f64 / 1000.0,
            deadline_misses: metrics.late.load(Ordering::Relaxed),
            // Unavailable: asio-sys CallbackInfo omits ASIO sample-position fields.
            timestamp_blocks: None,
            sample_position_gaps: None,
            fault_flags: metrics.faults.load(Ordering::Relaxed),
            ..crate::backend::AudioTelemetry::default()
        }
    }
    fn latency_ms(&self) -> Result<(Option<f64>, Option<f64>)> {
        let latencies = self.driver().latencies()?;
        Ok((
            Some(latencies.input as f64 * 1000.0 / self.configuration.sample_rate),
            Some(latencies.output as f64 * 1000.0 / self.configuration.sample_rate),
        ))
    }
    fn summary(&self) -> String {
        Engine::summary(self)
    }
    fn latency_summary(&self) -> Result<String> {
        Engine::latency_summary(self)
    }
    fn check_events(&self) -> Result<()> {
        Engine::check_events(self)
    }
    fn check_test_result(&self) -> Result<()> {
        Engine::check_test_result(self)
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if self.driver.is_none() {
            return;
        }
        if !self.run.native_retained() {
            let _ = self.stop();
            let _ = self.release_native();
        }
        if self.run.native_retained() {
            // Retention is terminal. Never run implicit native cleanup after failure.
            std::mem::forget((self.driver.take(), self.owner.take(), self.streams.clone()));
        }
    }
}

fn configure_dsp(
    run: &RunControl,
    format: Format,
    rate: u32,
    frames: u32,
    dsp: DspSettings,
    mute: Arc<crate::mute::Mute>,
) -> Result<LiveDsp> {
    let native = NativePath {
        format: match format {
            Format::F32 => "f32",
            Format::I16 => "i16",
            Format::I32 => "i32",
        },
        rate,
        frames: Some((frames, frames)),
    };
    run.configure(
        dsp,
        rate,
        Route {
            backend: crate::backend::BackendKind::Asio,
            input: native,
            main: native,
            preview: None,
        },
        mute,
    )
}

#[cfg(all(test, not(debug_assertions)))]
pub(crate) fn render_profile(
    route: Route,
    settings: DspSettings,
    source: &[f64],
    transition: Option<(usize, DspSettings)>,
) -> Vec<Vec<f64>> {
    const FRAMES: usize = 512;
    assert!(source.len().is_multiple_of(FRAMES));
    let options = crate::cli::Options::default();
    let run = RunControl::new(&options).unwrap();
    let dsp = run
        .configure(settings, 48_000, route, crate::mute::Mute::shared())
        .unwrap();
    let mut input = [[0i32; FRAMES]; 2];
    let mut outputs = [[[0i32; FRAMES]; 2]; 3];
    let buffers = |pair: &mut [[i32; FRAMES]; 2]| AsioBufferInfo {
        is_input: 0,
        channel_num: 0,
        buffers: [pair[0].as_mut_ptr().cast(), pair[1].as_mut_ptr().cast()],
    };
    let state = CallbackState {
        sample_rate: 48_000,
        input_channel: 1,
        output_channels: vec![1, 3],
        frames: FRAMES,
        format: Format::I32,
        active: AtomicBool::new(true),
        processing: AtomicBool::new(false),
        metrics: Arc::new(Metrics {
            signals: run.signals.clone(),
            ..Metrics::default()
        }),
        dsp: UnsafeCell::new(Some(dsp)),
        scratch: UnsafeCell::new(vec![0.0; FRAMES]),
        input_buffers: OnceLock::from(vec![buffers(&mut input)]),
        output_buffers: OnceLock::from(outputs.iter_mut().map(buffers).collect::<Vec<_>>()),
    };
    assert!(run.publish_running(|| {}));
    let mut primary = Vec::with_capacity(source.len());
    let mut fanout = Vec::with_capacity(source.len());
    let mut transition = transition;
    let mut change = None;
    for (index, block) in source.chunks_exact(FRAMES).enumerate() {
        if transition
            .as_ref()
            .is_some_and(|(offset, _)| *offset == index * FRAMES)
        {
            change = Some(run.test_publish(transition.take().unwrap().1));
        }
        let buffer = index % 2;
        for (out, sample) in input[buffer].iter_mut().zip(block) {
            *out = i32::from_normalized(*sample);
        }
        process_callback(
            &state,
            &CallbackInfo {
                buffer_index: buffer as i32,
                system_time: 0,
                callback_flag: 0,
            },
        );
        assert_eq!(outputs[1][buffer], [0; FRAMES]);
        assert_eq!(outputs[0][buffer], outputs[2][buffer]);
        primary.extend(outputs[0][buffer].iter().map(|sample| sample.normalized()));
        fanout.extend(outputs[2][buffer].iter().map(|sample| sample.normalized()));
    }
    assert_eq!(state.metrics.faults.load(Ordering::Relaxed), 0);
    assert_eq!(primary.len(), source.len());
    if let Some(change) = change {
        run.maintain(false, None);
        assert!(run
            .apply_result(change.revision)
            .is_some_and(|(ack, done)| ack.applied && done));
    }
    vec![primary, fanout]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gate::GateSettings, pitch::PitchShifter};
    #[test]
    fn native_teardown_failures_retain_the_run_and_engine_drop_cannot_retry() {
        use std::sync::Mutex;
        static RETAINED: AtomicBool = AtomicBool::new(false);

        struct FakeDriver {
            failed: &'static str,
            calls: Arc<Mutex<Vec<&'static str>>>,
        }
        impl Drop for FakeDriver {
            fn drop(&mut self) {
                self.calls.lock().unwrap().push("driver drop");
            }
        }
        impl FakeDriver {
            fn step(&self, action: &'static str) -> std::result::Result<(), DriverError> {
                self.calls.lock().unwrap().push(action);
                if self.failed == action {
                    Err(DriverError::HardwareMalfunction)
                } else {
                    Ok(())
                }
            }
        }
        impl NativeDriver for FakeDriver {
            fn start(&self) -> std::result::Result<(), DriverError> {
                self.step("start")
            }
            fn stop(&self) -> std::result::Result<(), DriverError> {
                self.step("stop")
            }
            fn stop_after_failed_start(&self) -> std::result::Result<(), DriverError> {
                self.step("stop")
            }
            fn latencies(&self) -> std::result::Result<asio_sys::Latencies, DriverError> {
                unreachable!()
            }
            fn remove_callback(&self, _: BufferCallbackId) {
                unreachable!();
            }
            fn remove_event_callback(&self, _: DriverEventCallbackId) {
                unreachable!();
            }
            fn dispose_buffers(&self) -> std::result::Result<(), DriverError> {
                self.step("dispose")
            }
            fn destroy_owned(self: Box<Self>) -> DestroyResult {
                match self.step("destroy") {
                    Ok(()) => Ok(()),
                    Err(error) => Err((self, Some(error))),
                }
            }
        }

        // Exercise Engine::stop, Engine::release_native and the actual Drop
        // policy with each operation injected at the native driver boundary.
        for failed in ["stop", "dispose", "destroy", "none"] {
            let expected: &[&str] = match failed {
                "stop" => &["stop"],
                "dispose" => &["stop", "dispose"],
                "destroy" => &["stop", "dispose", "destroy"],
                _ => &["stop", "dispose", "destroy", "driver drop"],
            };
            for explicit_release in [false, true] {
                RETAINED.store(false, Ordering::Release);
                let run = RunControl::test_with_native_retention(&RETAINED);
                let calls = Arc::new(Mutex::new(Vec::new()));
                let mut engine = Engine {
                    run: run.clone(),
                    configuration: crate::backend::AudioConfiguration {
                        device: "fake".into(),
                        output_device: "fake".into(),
                        sample_rate: 48_000.0,
                        inputs: 1,
                        outputs: 1,
                    },
                    details: String::new(),
                    driver: Some(Box::new(FakeDriver {
                        failed,
                        calls: calls.clone(),
                    })),
                    state: Arc::new(CallbackState {
                        sample_rate: 48_000,
                        input_channel: 1,
                        output_channels: vec![1],
                        frames: 512,
                        format: Format::F32,
                        active: AtomicBool::new(true),
                        processing: AtomicBool::new(false),
                        metrics: Arc::new(Metrics {
                            signals: run.signals.clone(),
                            ..Metrics::default()
                        }),
                        dsp: UnsafeCell::new(None),
                        scratch: UnsafeCell::new(Vec::new()),
                        input_buffers: OnceLock::new(),
                        output_buffers: OnceLock::new(),
                    }),
                    streams: Arc::new(Mutex::new(AsioStreams {
                        input: None,
                        output: None,
                    })),
                    callback_id: None,
                    event_id: None,
                    native_release: NativeRelease {
                        prepared: true,
                        retained: false,
                    },
                    running: true,
                    start_failed: false,
                    stop_failed: false,
                    owner: None,
                };
                if explicit_release {
                    assert_eq!(engine.stop().is_err(), failed == "stop");
                    assert_eq!(engine.release_native().is_err(), failed != "none");
                    assert_eq!(run.native_retained(), failed != "none");
                    assert_eq!(RETAINED.load(Ordering::Acquire), failed != "none");
                }
                drop(engine);
                assert_eq!(run.native_retained(), failed != "none");
                assert_eq!(RETAINED.load(Ordering::Acquire), failed != "none");
                assert_eq!(calls.lock().unwrap().as_slice(), expected);
            }
        }
    }

    #[test]
    fn late_event_only_updates_generation_local_signals_without_allocation() {
        use crate::dsp::test_alloc::{COUNT, DEALLOCATIONS};
        let options = crate::cli::Options::default();
        let old = RunControl::new(&options).unwrap();
        let next = RunControl::new(&options).unwrap();
        let metrics = Metrics {
            signals: old.signals.clone(),
            ..Metrics::default()
        };
        COUNT.with(|count| count.set(Some(0)));
        DEALLOCATIONS.with(|count| count.set(Some(0)));
        let latency = handle_event(
            &metrics,
            48_000.0,
            AsioDriverEvent::Message {
                selector: AsioMessageSelectors::kAsioLatenciesChanged,
                value: 0,
            },
        );
        let reset = handle_event(
            &metrics,
            48_000.0,
            AsioDriverEvent::Message {
                selector: AsioMessageSelectors::kAsioResetRequest,
                value: 0,
            },
        );
        assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
        assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
        assert!(latency && reset);
        assert!(!old.signals.processing());
        assert!(next.signals.processing());
        assert_eq!(metrics.faults.load(Ordering::Acquire), RESET);
        assert!(metrics.latencies_changed.load(Ordering::Acquire));
    }

    #[test]
    fn exclusive_engine_owner_rejects_a_second_acquire() {
        let first = EngineOwner::try_acquire().unwrap();
        assert!(EngineOwner::try_acquire().is_err());
        drop(first);
        assert!(EngineOwner::try_acquire().is_ok());
    }
    #[test]
    fn validates_selected_rate_without_reinterpreting_driver_samples() {
        for rate in crate::SAMPLE_RATES {
            let config = Configuration {
                inputs: 1,
                outputs: 1,
                format: Format::F32,
                rate: rate as f64,
                min: 64,
                max: 512,
                preferred: BufferPreference::Only(512),
            };
            assert!(config.validate_rate(128, rate).is_ok());
            let other = if rate == RATE { 44100 } else { RATE };
            assert!(config.validate_rate(128, other).is_err());
        }
    }
    #[test]
    fn validates_fixed_power_of_two_and_stepped_buffers() {
        assert!(buffer_supported(
            512,
            512,
            512,
            BufferPreference::Preferred(512)
        ));
        assert!(!buffer_supported(
            64,
            512,
            512,
            BufferPreference::Preferred(512)
        ));
        assert!(buffer_supported(64, 32, 1024, BufferPreference::Only(512)));
        assert!(!buffer_supported(96, 32, 1024, BufferPreference::Only(512)));
        assert!(buffer_supported(
            96,
            32,
            1024,
            BufferPreference::Stepped {
                preferred: 512,
                step: 32
            }
        ));
        assert!(!buffer_supported(
            100,
            32,
            1024,
            BufferPreference::Stepped {
                preferred: 512,
                step: 32
            }
        ));
    }
    #[test]
    fn public_startup_rejects_buffers_above_dsp_limit_before_callbacks() {
        let limit = crate::audio::MAX_DSP_FRAMES as u32;
        let config = Configuration {
            inputs: 1,
            outputs: 1,
            format: Format::F32,
            rate: RATE as f64,
            min: 64,
            max: (limit * 2) as i32,
            preferred: BufferPreference::Stepped {
                preferred: 512,
                step: 64,
            },
        };
        assert!(config.validate_rate(limit, RATE).is_ok());
        assert!(buffer_supported(
            limit + 64,
            config.min,
            config.max,
            config.preferred
        ));
        let err = config.validate_rate(limit + 64, RATE).unwrap_err();
        assert!(
            err.to_string().contains(&limit.to_string()),
            "expected DSP limit in error, got {err}"
        );
        assert!(config.validate_rate(0, RATE).is_err());
        assert!(config.validate_rate(1, RATE).is_err());
        let tight = Configuration {
            inputs: 1,
            outputs: 1,
            format: Format::F32,
            rate: RATE as f64,
            min: 1,
            max: limit as i32,
            preferred: BufferPreference::Stepped {
                preferred: 1,
                step: 1,
            },
        };
        assert!(tight.validate_rate(1, RATE).is_ok());
        assert!(tight.validate_rate(limit, RATE).is_ok());
        assert!(tight.validate_rate(limit + 1, RATE).is_err());
    }
    #[test]
    fn asio_primary_block_mute_ramp_matches_unsliced_reference_before_fanout() {
        use crate::{backend::BackendKind, live_dsp::assert_mute_overlap_at_backend_boundary};

        assert_mute_overlap_at_backend_boundary(
            BackendKind::Asio,
            512,
            |run, dsp, actual: &mut [f32]| {
                let mut input = [[0.25f32; 512]; 2];
                let mut primary = [[0.0f32; 512]; 2];
                let mut secondary = [[0.0f32; 512]; 2];
                let descriptors = |buffer: &mut [[f32; 512]; 2]| AsioBufferInfo {
                    is_input: 0,
                    channel_num: 0,
                    buffers: [buffer[0].as_mut_ptr().cast(), buffer[1].as_mut_ptr().cast()],
                };
                let state = CallbackState {
                    sample_rate: RATE,
                    input_channel: 1,
                    output_channels: vec![1, 2],
                    frames: 512,
                    format: Format::F32,
                    active: AtomicBool::new(true),
                    processing: AtomicBool::new(false),
                    metrics: Arc::new(Metrics {
                        signals: run.signals.clone(),
                        ..Metrics::default()
                    }),
                    dsp: UnsafeCell::new(Some(dsp)),
                    scratch: UnsafeCell::new(vec![0.0; 512]),
                    input_buffers: OnceLock::from(vec![descriptors(&mut input)]),
                    output_buffers: OnceLock::from(vec![
                        descriptors(&mut primary),
                        descriptors(&mut secondary),
                    ]),
                };
                process_callback(
                    &state,
                    &CallbackInfo {
                        buffer_index: 0,
                        system_time: 0,
                        callback_flag: 0,
                    },
                );
                assert_eq!(primary[0], secondary[0]);
                actual.copy_from_slice(&primary[0]);
            },
        );
    }

    #[test]
    fn asio_primary_linearizes_install_ack_and_fanout_around_faults_without_allocating() {
        use crate::{
            dsp::test_alloc::{COUNT, DEALLOCATIONS},
            live_dsp::RtPoint,
        };
        use std::cell::Cell;

        thread_local! {
            static FAULT_AT: Cell<Option<RtPoint>> = const { Cell::new(None) };
        }
        for point in [
            None,
            Some(RtPoint::Acquire),
            Some(RtPoint::Install),
            Some(RtPoint::Installed),
            Some(RtPoint::Commit),
            Some(RtPoint::Committed),
        ] {
            let options = crate::cli::Options {
                voice_enabled: false,
                backend: crate::backend::BackendKind::Asio,
                ..crate::cli::Options::default()
            };
            let native = NativePath {
                format: "f32",
                rate: RATE,
                frames: Some((512, 512)),
            };
            let route = Route {
                backend: options.backend,
                input: native,
                main: native,
                preview: None,
            };
            let run = RunControl::test_with_profiles(&options, RATE, &[route]);
            let mut dsp = configure_dsp(
                &run,
                Format::F32,
                RATE,
                512,
                (&options).into(),
                crate::mute::Mute::shared(),
            )
            .unwrap();
            dsp.at = |observed, signals| {
                if FAULT_AT.with(Cell::get) == Some(observed) {
                    signals.fault();
                }
            };
            let mut input_a = [0.25f32; 512];
            let mut input_b = input_a;
            let mut out = [[99.0f32; 512]; 6];
            let info = |a: *mut f32, b: *mut f32| AsioBufferInfo {
                is_input: 0,
                channel_num: 0,
                buffers: [a.cast(), b.cast()],
            };
            let input_buffers = vec![info(input_a.as_mut_ptr(), input_b.as_mut_ptr())];
            let output_buffers: Vec<_> = out
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .map(|[a, b]| info(a.as_mut_ptr(), b.as_mut_ptr()))
                .collect();
            let state = CallbackState {
                sample_rate: RATE,
                input_channel: 1,
                output_channels: vec![1, 3],
                frames: 512,
                format: Format::F32,
                active: AtomicBool::new(true),
                processing: AtomicBool::new(false),
                metrics: Arc::new(Metrics {
                    signals: run.signals.clone(),
                    ..Metrics::default()
                }),
                dsp: UnsafeCell::new(Some(dsp)),
                scratch: UnsafeCell::new(vec![0.0; 512]),
                input_buffers: OnceLock::from(input_buffers),
                output_buffers: OnceLock::from(output_buffers),
            };
            assert!(run.publish_running(|| {}));
            let mut candidate = DspSettings::from(&options);
            candidate.pitch.semitones = 1.0;
            let change = run.test_publish(candidate);
            FAULT_AT.with(|at| at.set(point));
            COUNT.with(|count| count.set(Some(0)));
            DEALLOCATIONS.with(|count| count.set(Some(0)));
            process_callback(
                &state,
                &CallbackInfo {
                    buffer_index: 0,
                    system_time: 0,
                    callback_flag: 0,
                },
            );
            assert_eq!(COUNT.with(|count| count.replace(None)), Some(0));
            assert_eq!(DEALLOCATIONS.with(|count| count.replace(None)), Some(0));
            assert_eq!(out[0], out[4]);
            assert_eq!(out[2], [0.0; 512]);
            assert_eq!(out[1], [99.0; 512]);
            if point.is_some() {
                assert!(run.maintain(false, None).is_some());
                run.maintain(true, Some("injected fault"));
            } else {
                assert!(run.maintain(false, None).is_none());
                assert_eq!(out[0][143], 0.0);
                assert!(out[0][144] > 0.0);
                assert_eq!(state.metrics.nonzero.load(Ordering::Relaxed), 512);
            }
            let (ack, terminal) = run.apply_result(change.revision).unwrap();
            assert!(terminal);
            assert_eq!(
                ack.applied,
                point.is_none() || point == Some(RtPoint::Committed)
            );
            if matches!(
                point,
                Some(RtPoint::Acquire | RtPoint::Installed | RtPoint::Commit)
            ) {
                assert_eq!(out[0], [0.0; 512]);
            }
        }
    }

    #[test]
    fn direct_buffer_copy_has_no_fifo_and_silences_other_outputs() {
        let mut input_a = [1.0_f32, -0.0, 0.25, -0.5];
        let mut input_b = [0.1_f32; 4];
        let mut output_a = [99.0_f32; 4];
        let mut output_b = [99.0_f32; 4];
        let mut other_a = [99.0_f32; 4];
        let mut other_b = [99.0_f32; 4];
        let info = |a: *mut f32, b: *mut f32| AsioBufferInfo {
            is_input: 0,
            channel_num: 0,
            buffers: [a.cast(), b.cast()],
        };
        let input_infos = [info(input_a.as_mut_ptr(), input_b.as_mut_ptr())];
        let mut output_infos = [
            info(output_a.as_mut_ptr(), output_b.as_mut_ptr()),
            info(other_a.as_mut_ptr(), other_b.as_mut_ptr()),
        ];
        let run = RunControl::new(&crate::cli::Options::default()).unwrap();
        let state = CallbackState {
            sample_rate: RATE,
            input_channel: 1,
            output_channels: vec![1],
            frames: 4,
            format: Format::F32,
            active: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            metrics: Arc::new(Metrics {
                signals: run.signals.clone(),
                ..Metrics::default()
            }),
            dsp: UnsafeCell::new(Some(
                configure_dsp(
                    &run,
                    Format::F32,
                    RATE,
                    4,
                    DspSettings::from(&crate::cli::Options::parse(Vec::<String>::new()).unwrap()),
                    crate::mute::Mute::shared(),
                )
                .unwrap(),
            )),
            scratch: UnsafeCell::new(vec![0.0; 4]),
            input_buffers: OnceLock::new(),
            output_buffers: OnceLock::new(),
        };
        let input_stream = asio_sys::AsioStream {
            buffer_infos: input_infos.to_vec(),
            buffer_size: 4,
        };
        let output_stream = asio_sys::AsioStream {
            buffer_infos: output_infos.to_vec(),
            buffer_size: 4,
        };
        state
            .validate_pointers(&input_stream, &output_stream)
            .unwrap();
        assert_eq!(
            unsafe { state.process::<f32>(&input_infos, &output_infos, 0) },
            3
        );
        assert_eq!(input_a.map(f32::to_bits), output_a.map(f32::to_bits));
        assert_eq!(other_a, [0.0; 4]);
        assert_eq!(output_b, [99.0; 4]);
        assert_eq!(
            unsafe { state.process::<f32>(&input_infos, &output_infos, 1) },
            4
        );
        assert_eq!(input_b, output_b);
        assert_eq!(other_b, [0.0; 4]);
        // Select input 2, fan out once-processed samples, and silence deselected outputs.
        let mut selected_input_a = [-0.0_f32, f32::from_bits(1), -0.25, 0.5];
        let mut selected_input_b = [0.1_f32, 0.2, -0.3, 0.4];
        let input_infos = [
            info(input_a.as_mut_ptr(), input_b.as_mut_ptr()),
            info(selected_input_a.as_mut_ptr(), selected_input_b.as_mut_ptr()),
        ];
        let run = RunControl::new(&crate::cli::Options::default()).unwrap();
        let mut state = CallbackState {
            sample_rate: RATE,
            input_channel: 2,
            output_channels: vec![1, 2],
            frames: 4,
            format: Format::F32,
            active: AtomicBool::new(false),
            processing: AtomicBool::new(false),
            metrics: Arc::new(Metrics {
                signals: run.signals.clone(),
                ..Metrics::default()
            }),
            dsp: UnsafeCell::new(Some(
                configure_dsp(
                    &run,
                    Format::F32,
                    RATE,
                    4,
                    DspSettings::from(&crate::cli::Options::parse(Vec::<String>::new()).unwrap()),
                    crate::mute::Mute::shared(),
                )
                .unwrap(),
            )),
            scratch: UnsafeCell::new(vec![0.0; 4]),
            input_buffers: OnceLock::new(),
            output_buffers: OnceLock::new(),
        };
        assert_eq!(
            unsafe { state.process::<f32>(&input_infos, &output_infos, 0) },
            3
        );
        assert_eq!(
            output_a.map(f32::to_bits),
            selected_input_a.map(f32::to_bits)
        );
        assert_eq!(
            other_a.map(f32::to_bits),
            selected_input_a.map(f32::to_bits)
        );
        state.output_channels = vec![2];
        assert_eq!(
            unsafe { state.process::<f32>(&input_infos, &output_infos, 1) },
            4
        );
        assert_eq!(output_b, [0.0; 4]);
        assert_eq!(other_b, selected_input_b);
        state.input_channel = 1;
        state.output_channels = vec![1];
        state.dsp.get_mut().as_mut().unwrap().test_chain().pitch = PitchShifter::new(
            0.0,
            true,
            0.0,
            crate::pitch::PitchAlgorithm::PhaseLocked,
            crate::pitch::SpectralWindows::default(),
            Default::default(),
        )
        .unwrap();
        state.dsp.get_mut().as_mut().unwrap().test_chain().gate = GateSettings {
            enabled: true,
            threshold: crate::gate::GateThreshold::Db(-90.0),
            attack_ms: 0.1,
            release_ms: 80.0,
        }
        .build()
        .unwrap();
        state.dsp.get_mut().as_mut().unwrap().test_chain().level = crate::level::LevelSettings {
            enabled: true,
            compressor_enabled: true,
            ..Default::default()
        }
        .build()
        .unwrap();
        let input_infos = [info(input_a.as_mut_ptr(), input_b.as_mut_ptr())];
        unsafe { state.process::<f32>(&input_infos, &output_infos, 0) };
        assert!(output_a[0] > 0.0 && output_a[0] <= 0.892);
        assert_eq!(output_a[1], 0.0);
        assert_eq!(other_a, [0.0; 4]);
        output_infos[0].buffers[0] = input_infos[0].buffers[0];
        let bad_output = asio_sys::AsioStream {
            buffer_infos: output_infos.to_vec(),
            buffer_size: 4,
        };
        let good_input = asio_sys::AsioStream {
            buffer_infos: input_infos.to_vec(),
            buffer_size: 4,
        };
        assert!(state.validate_pointers(&good_input, &bad_output).is_err());

        // Exercise the wet route through the raw ASIO descriptors, including ring wraps.
        output_infos[0].buffers[0] = output_a.as_mut_ptr().cast();
        state.dsp.get_mut().as_mut().unwrap().test_chain().gate = GateSettings {
            enabled: false,
            threshold: crate::gate::GateThreshold::Auto,
            attack_ms: 5.0,
            release_ms: 80.0,
        }
        .build()
        .unwrap();
        state.dsp.get_mut().as_mut().unwrap().test_chain().level =
            crate::level::LevelSettings::default().build().unwrap();
        state.dsp.get_mut().as_mut().unwrap().test_chain().pitch = PitchShifter::new(
            3.0,
            true,
            0.0,
            crate::pitch::PitchAlgorithm::PhaseLocked,
            crate::pitch::SpectralWindows::default(),
            Default::default(),
        )
        .unwrap();
        for _ in 0..1024 {
            assert_eq!(
                unsafe { state.process::<f32>(&input_infos, &output_infos, 0) },
                3
            );
        }
        assert_ne!(input_a.map(f32::to_bits), output_a.map(f32::to_bits));
        assert!(output_a.iter().all(|s| s.is_finite() && s.abs() <= 1.0));
        assert_eq!(other_a, [0.0; 4]);
        assert_eq!(output_b, [0.0; 4]); // Last index 1 routing muted this output; index 0 leaves it untouched.
        for _ in 0..4096 {
            assert_eq!(
                unsafe { state.process::<f32>(&input_infos, &output_infos, 1) },
                4
            );
        }
        assert!(output_b.iter().all(|s| (*s - 0.1).abs() < 0.001));
        assert_eq!(other_b, [0.0; 4]);
    }
}
