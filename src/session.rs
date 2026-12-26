//! Owns the audio worker independently of the presentation layer.
use crate::{
    audio::DspSettings,
    backend,
    cli::Options,
    live_dsp::{RunControl, RunningDspHandle},
    mute::Mute,
};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
#[cfg(all(windows, feature = "asio"))]
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
#[cfg(all(windows, feature = "asio"))]
pub(crate) struct ComApartment(std::marker::PhantomData<std::rc::Rc<()>>);
#[cfg(all(windows, feature = "asio"))]
impl ComApartment {
    pub(crate) fn initialize() -> Result<Self, Box<dyn Error>> {
        // SAFETY: called on the owning control thread, before loading ASIO.
        let result = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if result.is_err() {
            return Err(format!(
                "ASIO control thread COM initialization failed: HRESULT 0x{:08x}",
                result.0 as u32
            )
            .into());
        }
        Ok(Self(std::marker::PhantomData))
    }
}
#[cfg(all(windows, feature = "asio"))]
impl Drop for ComApartment {
    fn drop(&mut self) {
        // SAFETY: the non-Send guard stays on its initializing thread; the driver drops first.
        unsafe { CoUninitialize() };
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioInfo {
    pub phase: &'static str,
    pub error: Option<String>,
    pub device: Option<String>,
    pub backend: Option<String>,
    pub output_device: Option<String>,
    pub sample_rate: Option<f64>,
    pub inputs: Option<usize>,
    pub outputs: Option<usize>,
    pub frames: Option<u32>,
    pub period_ms: Option<f64>,
    pub dsp_ms: Option<f64>,
    pub dsp_revision: Option<u64>,
    pub pitch_algorithm: Option<&'static str>,
    pub latency_stale: bool,
    pub input_latency_ms: Option<f64>,
    pub output_latency_ms: Option<f64>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioLog {
    pub elapsed_seconds: Option<f64>,
    pub telemetry: Option<backend::AudioTelemetry>,
}

type SessionSnapshot = (
    AudioInfo,
    Option<RunningDspHandle>,
    Option<Arc<RunControl>>,
    Option<u32>,
);

pub(crate) struct WorkerState {
    pub(crate) status: Arc<Mutex<String>>,
    pub(crate) info: Arc<Mutex<AudioInfo>>,
    pub(crate) log: Arc<Mutex<AudioLog>>,
    pub(crate) logging: Arc<AtomicBool>,
    pub(crate) mute: Arc<Mute>,
}

pub struct Session {
    worker: Option<JoinHandle<()>>,
    detached: bool,
    info: Arc<Mutex<AudioInfo>>,
    log: Arc<Mutex<AudioLog>>,
    logging: Arc<AtomicBool>,
    run: Option<Arc<RunControl>>,
    status: Arc<Mutex<String>>,
    mute: Arc<Mute>,
}
impl Session {
    pub fn new() -> Self {
        Self {
            worker: None,
            detached: false,
            info: Arc::new(Mutex::new(AudioInfo {
                phase: "ready",
                ..AudioInfo::default()
            })),
            log: Arc::new(Mutex::new(AudioLog::default())),
            logging: Arc::new(AtomicBool::new(false)),
            run: None,
            status: Arc::new(Mutex::new("Ready. Inspect settings or start audio.".into())),
            mute: Mute::shared(),
        }
    }
    pub fn start(&mut self, options: Options) -> Result<(), String> {
        let run = RunControl::new(&options)?;
        self.start_worker(options, run, |options, run, shared| {
            run_audio(
                options,
                run,
                &shared.status,
                &shared.info,
                &shared.log,
                &shared.logging,
                shared.mute.clone(),
            )
        })
    }

    fn start_worker(
        &mut self,
        options: Options,
        run: Arc<RunControl>,
        work: impl FnOnce(Options, &Arc<RunControl>, &WorkerState) -> backend::Result<()>
            + Send
            + 'static,
    ) -> Result<(), String> {
        if self.poll() || crate::live_dsp::native_resources_retained() {
            return Err("Audio is already active or native resources are still held".into());
        }
        self.mute.censor_key_held.store(false, Ordering::Relaxed);
        self.mute.censor_button_held.store(false, Ordering::Relaxed);
        self.run = Some(run.clone());
        let shared = WorkerState {
            status: self.status.clone(),
            info: self.info.clone(),
            log: self.log.clone(),
            logging: self.logging.clone(),
            mute: self.mute.clone(),
        };
        *shared.log.lock().unwrap() = AudioLog::default();
        *shared.info.lock().unwrap() = AudioInfo {
            phase: "opening",
            ..AudioInfo::default()
        };
        set_status(&shared.status, "Opening audio device...".into());
        match thread::Builder::new()
            .name("audio-control".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    work(options, &run, &shared)
                }))
                .unwrap_or_else(|_| Err("Audio worker panicked".into()));
                run.stop();
                if run.inspect() {
                    run.inspection_finished();
                }
                if let Err(error) = result {
                    let retained = run.native_retained();
                    let mut info = shared.info.lock().unwrap();
                    if error.is::<backend::OpeningCancelled>() && !retained {
                        info.phase = "stopped";
                        set_status(&shared.status, "Stopped before playback.".into());
                    } else {
                        info.phase = if retained { "stopping" } else { "error" };
                        info.error = Some(error.to_string());
                        let previous = shared.status.lock().unwrap().clone();
                        set_status(&shared.status, format!("ERROR: {error}\n\n{previous}"));
                    }
                }
                if run.native_retained() {
                    // Native ownership cannot be safely reused. Keep the worker
                    // and COM thread alive until the process exits.
                    loop {
                        thread::park();
                    }
                }
                run.ended();
            }) {
            Ok(worker) => self.worker = Some(worker),
            Err(error) => {
                self.run.take();
                let message = format!("Cannot start audio thread: {error}");
                let mut info = self.info.lock().unwrap();
                info.phase = "error";
                info.error = Some(message.clone());
                return Err(message);
            }
        }
        Ok(())
    }
    #[cfg(all(test, feature = "desktop-tests"))]
    pub(crate) fn start_test_worker(
        &mut self,
        options: Options,
        run: Arc<RunControl>,
        work: impl FnOnce(Options, &Arc<RunControl>, &WorkerState) -> backend::Result<()>
            + Send
            + 'static,
    ) -> Result<(), String> {
        self.start_worker(options, run, work)
    }

    pub fn poll(&mut self) -> bool {
        if self
            .worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            // The worker has published its result and dropped its resources.
            // Discard the completed thread handle without joining under Session's lock.
            self.worker.take();
        }
        self.detached || self.worker.is_some()
    }
}
impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}
impl Session {
    pub fn stop(&self) {
        if let Some(run) = &self.run {
            run.stop();
        }
    }
    pub fn set_logging(&self, logging: bool) {
        self.logging.store(logging, Ordering::Release);
    }
    pub fn muted(&self) -> bool {
        self.mute.muted()
    }
    pub fn set_muted(&self, muted: bool) {
        self.mute.set_muted(muted);
    }
    pub fn toggle_mute(&self) -> bool {
        self.mute.toggle()
    }
    #[cfg(feature = "desktop")]
    pub(crate) fn set_censor_key(&self, held: bool) {
        self.mute
            .censor_key_held
            .store(held && self.info().phase == "running", Ordering::Relaxed);
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn set_censor_button(&self, held: bool) {
        self.mute
            .censor_button_held
            .store(held && self.info().phase == "running", Ordering::Relaxed);
    }
    pub fn mute_handle(&self) -> Arc<Mute> {
        Arc::clone(&self.mute)
    }
    pub fn info(&self) -> AudioInfo {
        self.snapshot().0
    }
    pub(crate) fn snapshot(&self) -> SessionSnapshot {
        self.observe(None).0
    }

    #[cfg(feature = "desktop")]
    pub(crate) fn save_snapshot(&self, settings: &DspSettings) -> (SessionSnapshot, bool) {
        self.observe(Some(settings))
    }

    fn observe(&self, candidate: Option<&DspSettings>) -> (SessionSnapshot, bool) {
        let Some(run) = &self.run else {
            return ((self.info.lock().unwrap().clone(), None, None, None), false);
        };
        run.observation(|phase, handle, rate, active, metadata| {
            let mut info = self.info.lock().unwrap().clone();
            if phase != "ended" {
                info.phase = if phase == "inspect" { "opening" } else { phase };
            }
            if let Some((revision, metadata)) = metadata {
                info.dsp_revision = Some(revision);
                info.pitch_algorithm = Some(metadata.algorithm);
                info.dsp_ms =
                    rate.map(|rate| metadata.active_samples as f64 * 1000.0 / f64::from(rate));
            }
            let snapshot = (info, handle, (phase != "ended").then(|| run.clone()), rate);
            (snapshot, candidate == Some(active))
        })
    }
    pub fn log_info(&self) -> Option<AudioLog> {
        if !self.logging.load(Ordering::Acquire) {
            return None;
        }
        Some(self.log.lock().unwrap().clone())
    }
    pub fn status(&self) -> String {
        self.status.lock().unwrap().clone()
    }
    pub(crate) fn detach_worker(&mut self) {
        if self
            .worker
            .take()
            .is_some_and(|worker| !worker.is_finished())
        {
            // Detachment gives up the ability to prove quiescence. This Session
            // is now exit-only, even if the old worker eventually returns.
            self.detached = true;
        }
    }

    pub fn shutdown(&mut self) {
        self.shutdown_until(Instant::now() + Duration::from_secs(2));
    }

    fn shutdown_until(&mut self, deadline: Instant) {
        self.stop();
        while !self.detached && self.poll() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            thread::sleep(left.min(Duration::from_millis(10)));
        }
        self.detach_worker();
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
    }
}
fn set_status(status: &Mutex<String>, message: String) {
    *status.lock().unwrap() = message;
}

fn update_configuration(
    info: &Mutex<AudioInfo>,
    config: &backend::AudioConfiguration,
    options: &Options,
    phase: &'static str,
    kind: backend::BackendKind,
) {
    *info.lock().unwrap() = AudioInfo {
        phase,
        device: Some(config.device.clone()),
        backend: Some(kind.name().into()),
        output_device: Some(config.output_device.clone()),
        sample_rate: Some(config.sample_rate),
        inputs: Some(config.inputs),
        outputs: Some(config.outputs),
        frames: Some(options.frames),
        period_ms: Some(options.frames as f64 * 1000.0 / config.sample_rate),
        ..AudioInfo::default()
    };
}

fn run_audio(
    options: Options,
    run: &Arc<RunControl>,
    status: &Mutex<String>,
    info: &Mutex<AudioInfo>,
    log: &Mutex<AudioLog>,
    logging: &AtomicBool,
    mute: Arc<Mute>,
) -> Result<(), Box<dyn Error>> {
    struct CloseOnExit<'a>(&'a RunControl);
    impl Drop for CloseOnExit<'_> {
        fn drop(&mut self) {
            self.0.stop();
        }
    }
    let _close = CloseOnExit(run);
    if !run.allow_opening_call() {
        info.lock().unwrap().phase = "stopped";
        return Ok(());
    }
    let kind = backend::resolve(options.backend);
    #[cfg(all(windows, feature = "asio"))]
    let apartment = if kind == backend::BackendKind::Asio {
        Some(ComApartment::initialize()?)
    } else {
        None
    };
    let state = StreamState {
        status,
        info,
        log,
        logging,
    };
    let result = run_native(&options, run, state, mute, kind);
    #[cfg(all(windows, feature = "asio"))]
    if run.native_retained() {
        std::mem::forget(apartment);
    }
    result
}

#[derive(Clone, Copy)]
pub(crate) struct StreamState<'a> {
    pub(crate) status: &'a Mutex<String>,
    pub(crate) info: &'a Mutex<AudioInfo>,
    pub(crate) log: &'a Mutex<AudioLog>,
    pub(crate) logging: &'a AtomicBool,
}

fn run_native(
    options: &Options,
    run: &Arc<RunControl>,
    state: StreamState<'_>,
    mute: Arc<Mute>,
    kind: backend::BackendKind,
) -> Result<(), Box<dyn Error>> {
    let StreamState { status, info, .. } = state;
    let mut backend =
        backend::select_with_sample_rate(kind, &options.output_device, options.sample_rate)?;
    backend.set_preview_device(&options.preview_device)?;
    let routing = backend::ChannelRouting::from(options);
    if !run.allow_opening_call() {
        info.lock().unwrap().phase = "stopped";
        return Ok(());
    }
    if options.inspect {
        let inspection =
            backend.inspect_configuration(&options.device, options.frames, &routing, run)?;
        update_configuration(info, &inspection.configuration, options, "inspected", kind);
        set_status(
            status,
            format!(
                "Inspection OK. No audio buffers created.\n{}",
                inspection.details
            ),
        );
        return Ok(());
    }
    // The engine owner stays outside the unwind boundary until explicit quiesce.
    let mut engine = backend.open(
        &options.device,
        options.frames,
        &routing,
        options.into(),
        mute,
        run.clone(),
    )?;
    run_stream(engine.as_mut(), options, run, state, kind)
}

pub(crate) fn run_stream(
    engine: &mut dyn backend::AudioStream,
    options: &Options,
    run: &Arc<RunControl>,
    state: StreamState<'_>,
    kind: backend::BackendKind,
) -> backend::Result<()> {
    let StreamState {
        status,
        info,
        log,
        logging,
    } = state;
    let started = Instant::now();
    let running = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<(), Box<dyn Error>> {
        let config = engine.configuration();
        update_configuration(info, &config, options, "opening", kind);
        if !run.allow_opening_call() {
            return Ok(());
        }
        if kind != backend::BackendKind::Cpal {
            crate::spectrum::set_sample_rate(options.sample_rate);
        }
        engine.start()?;
        if !run.allow_opening_call() {
            // A stopped or faulted start cannot proceed to a native latency call.
            engine.check_events()?;
            return Ok(());
        }
        let (input, output) = engine.latency_ms()?;
        engine.check_events()?;
        update_dsp_info(run, info);
        if !run.publish_running(|| {
            let mut snapshot = info.lock().unwrap();
            snapshot.input_latency_ms = input;
            snapshot.output_latency_ms = output;
        }) {
            engine.check_events()?;
            return Ok(());
        }
        let mut last_progress = run.deadline_now();
        let mut last_blocks = 0;
        let mut shown = String::new();
        loop {
            engine.check_events()?;
            if let Some(error) = run.maintain(false, None) {
                return Err(error.into());
            }
            update_dsp_info(run, info);
            if run.closed() {
                return Ok(());
            }
            let mut details = engine.details();
            if let Some((revision, rate, metadata)) = run.metadata() {
                details.push_str(&format!("\nDSP revision {revision} / {} / voice {} / {:.3} ms active (wet={} samples, neutral={} samples); measured round trip unavailable",
                    metadata.algorithm, metadata.voice_enabled, metadata.active_samples as f64 * 1000.0 / rate as f64,
                    metadata.wet_samples, metadata.neutral_samples));
            }
            if engine.latency_stale() {
                info.lock().unwrap().latency_stale = true;
                details.push_str("\nDriver latency changed; cached values have not been refreshed.");
            }
            if details != shown {
                set_status(status, details.clone());
                shown = details;
            }
            let blocks = engine.blocks();
            let now = run.deadline_now();
            if blocks != last_blocks {
                last_progress = now;
                last_blocks = blocks;
            }
            if now - last_progress > Duration::from_secs(2) {
                run.signals.fault();
                return Err("No audio callbacks for 2 seconds".into());
            }
            if logging.load(Ordering::Acquire) {
                *log.lock().unwrap() = AudioLog {
                    elapsed_seconds: Some(started.elapsed().as_secs_f64()),
                    telemetry: Some(engine.telemetry()),
                };
            }
            thread::sleep(Duration::from_millis(10));
        }
    })).unwrap_or_else(|_| Err("Audio worker panicked".into()));
    run.stop();
    let stop = engine.stop();
    let reason = running
        .as_ref()
        .err()
        .or(stop.as_ref().err())
        .map(ToString::to_string);
    // Both backend stop implementations detach processing before returning,
    // including an ASIO native stop failure. Native release is separate.
    run.maintain(true, reason.as_deref());
    engine.release_processing();
    update_dsp_info(run, info);
    if logging.load(Ordering::Acquire) {
        *log.lock().unwrap() = AudioLog {
            elapsed_seconds: Some(started.elapsed().as_secs_f64()),
            telemetry: Some(engine.telemetry()),
        };
    }
    let summary = engine.summary();
    // Publish the fault and final processing result before optional native I/O.
    if let Some(reason) = &reason {
        info.lock().unwrap().error = Some(reason.clone());
    }
    set_status(
        status,
        format!("{}\n{summary}", reason.as_deref().unwrap_or("Stopped.")),
    );
    let test = if engine.has_playback() {
        engine.check_test_result()
    } else {
        Ok(())
    };
    let latency = if stop.is_ok() {
        engine
            .latency_summary()
            .unwrap_or_else(|error| format!("Driver latency unavailable: {error}"))
    } else {
        "Driver latency unavailable: native stop failed".into()
    };
    set_status(
        status,
        format!(
            "{}\n{summary}\n{latency}",
            reason.as_deref().unwrap_or("Stopped.")
        ),
    );
    let release = engine.release();
    info.lock().unwrap().phase = "stopped";
    running.and(stop).and(release).and(test)
}

fn update_dsp_info(run: &RunControl, info: &Mutex<AudioInfo>) {
    if let Some((revision, rate, metadata)) = run.metadata() {
        let mut snapshot = info.lock().unwrap();
        snapshot.dsp_revision = Some(revision);
        snapshot.pitch_algorithm = Some(metadata.algorithm);
        snapshot.dsp_ms = Some(metadata.active_samples as f64 * 1000.0 / rate as f64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(all(windows, feature = "asio"))]
    #[test]
    fn asio_discovery_can_initialize_and_release_com_on_a_fresh_worker() {
        std::thread::spawn(|| {
            let _outer = ComApartment::initialize().unwrap();
            {
                let _nested = ComApartment::initialize().unwrap();
            }
            let _still_initialized = ComApartment::initialize().unwrap();
        })
        .join()
        .unwrap();
    }
    struct PausedStart {
        entered: std::sync::mpsc::SyncSender<()>,
        resume: std::sync::mpsc::Receiver<()>,
        calls: Vec<&'static str>,
    }

    impl backend::AudioStream for PausedStart {
        fn start(&mut self) -> backend::Result<()> {
            self.calls.push("start");
            self.entered.send(()).unwrap();
            self.resume.recv().unwrap();
            Ok(())
        }
        fn stop(&mut self) -> backend::Result<()> {
            self.calls.push("stop");
            Ok(())
        }
        fn release(&mut self) -> backend::Result<()> {
            self.calls.push("release");
            Ok(())
        }
        fn configuration(&self) -> backend::AudioConfiguration {
            backend::AudioConfiguration {
                device: "fake".into(),
                output_device: "fake".into(),
                sample_rate: 48_000.0,
                inputs: 1,
                outputs: 1,
            }
        }
        fn latency_ms(&self) -> backend::Result<(Option<f64>, Option<f64>)> {
            panic!("Stop won before latency acquisition")
        }
        fn latency_summary(&self) -> backend::Result<String> {
            Ok(String::new())
        }
        fn telemetry(&self) -> backend::AudioTelemetry {
            backend::AudioTelemetry::default()
        }
        fn blocks(&self) -> u64 {
            0
        }
        fn details(&self) -> String {
            String::new()
        }
        fn summary(&self) -> String {
            String::new()
        }
        fn check_events(&self) -> backend::Result<()> {
            Ok(())
        }
        fn check_test_result(&self) -> backend::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn stop_closes_opening_before_a_permitted_blocking_driver_call_returns() {
        let mut session = Session::new();
        let options = Options::default();
        let run = RunControl::new(&options).unwrap();
        session.run = Some(run.clone());
        let worker_info = session.info.clone();
        let (entered, wait_start) = std::sync::mpsc::sync_channel(0);
        let (resume_call, resume) = std::sync::mpsc::sync_channel(0);
        let worker = thread::spawn(move || {
            let mut engine = PausedStart {
                entered,
                resume,
                calls: Vec::new(),
            };
            run_stream(
                &mut engine,
                &options,
                &run,
                StreamState {
                    status: &Mutex::new(String::new()),
                    info: &worker_info,
                    log: &Mutex::new(AudioLog::default()),
                    logging: &AtomicBool::new(false),
                },
                backend::BackendKind::Cpal,
            )
            .unwrap();
            run.ended();
            engine.calls
        });
        wait_start.recv().unwrap();
        assert_eq!(session.info().phase, "opening");
        session.stop();
        assert_eq!(session.info().phase, "stopping");
        assert!(session.snapshot().1.is_none());
        resume_call.send(()).unwrap();
        assert_eq!(worker.join().unwrap(), ["start", "stop", "release"]);
        assert_eq!(session.info().phase, "stopped");
    }

    #[test]
    fn status_uses_opened_devices_and_keeps_requested_period_separate() {
        let options = Options::parse(
            ["--backend", "cpal", "--frames", "64"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        let configuration = backend::AudioConfiguration {
            device: "Actual microphone".into(),
            output_device: "Actual headphones".into(),
            sample_rate: crate::RATE as f64,
            inputs: 1,
            outputs: 2,
        };
        let info = Mutex::new(AudioInfo::default());
        update_configuration(
            &info,
            &configuration,
            &options,
            "opening",
            backend::BackendKind::Cpal,
        );
        let info = info.lock().unwrap();
        assert_eq!(info.device.as_deref(), Some("Actual microphone"));
        assert_eq!(info.output_device.as_deref(), Some("Actual headphones"));
        assert_eq!(info.backend.as_deref(), Some("cpal"));
        assert_eq!(info.frames, Some(64));
        assert_eq!(info.period_ms, Some(64.0 * 1000.0 / crate::RATE as f64));
    }

    #[test]
    fn logging_is_opt_in_and_keeps_initial_status_stable() {
        let session = Session::new();
        assert!(!session.logging.load(Ordering::Acquire));
        assert_eq!(session.info().phase, "ready");
        assert!(session.log.lock().unwrap().telemetry.is_none());
        assert!(session.log_info().is_none());
        {
            let mut log = session.log.lock().unwrap();
            log.elapsed_seconds = Some(1.0);
            log.telemetry = Some(backend::AudioTelemetry::default());
        }
        session.set_logging(true);
        assert!(session.logging.load(Ordering::Acquire));
        assert_eq!(session.log_info().unwrap().elapsed_seconds, Some(1.0));
        let status = session.info();
        session.log.lock().unwrap().elapsed_seconds = Some(2.0);
        assert_eq!(session.info(), status);
        session.set_logging(false);
        assert!(!session.logging.load(Ordering::Acquire));
        assert!(session.log_info().is_none());
        assert_eq!(session.info().phase, "ready");
    }
    #[test]
    fn stop_and_shutdown_join_worker_without_audio_hardware() {
        let mut session = Session::new();
        let run = RunControl::new(&Options::default()).unwrap();
        session.run = Some(run.clone());
        session.worker = Some(thread::spawn(move || {
            while !run.closed() {
                thread::yield_now();
            }
        }));
        assert!(session.poll());
        assert!(session
            .start(Options::parse_gui(Vec::new()).unwrap())
            .is_err());
        session.shutdown();
        assert!(!session.poll());
    }
    #[test]
    fn final_ack_and_fault_survive_a_failed_native_latency_summary() {
        use crate::live_dsp::{LiveDsp, NativePath, Route};
        use std::cell::{Cell, RefCell};

        struct FailedLatency {
            run: Arc<RunControl>,
            runtime: RefCell<LiveDsp>,
            checked: Cell<bool>,
            released: bool,
        }
        impl backend::AudioStream for FailedLatency {
            fn start(&mut self) -> backend::Result<()> {
                Ok(())
            }
            fn stop(&mut self) -> backend::Result<()> {
                Ok(())
            }
            fn release(&mut self) -> backend::Result<()> {
                self.released = true;
                Ok(())
            }
            fn blocks(&self) -> u64 {
                0
            }
            fn configuration(&self) -> backend::AudioConfiguration {
                backend::AudioConfiguration {
                    device: "fake ASIO".into(),
                    output_device: "fake ASIO".into(),
                    sample_rate: 48_000.0,
                    inputs: 1,
                    outputs: 1,
                }
            }
            fn details(&self) -> String {
                String::new()
            }
            fn telemetry(&self) -> backend::AudioTelemetry {
                backend::AudioTelemetry::default()
            }
            fn latency_ms(&self) -> backend::Result<(Option<f64>, Option<f64>)> {
                Ok((None, None))
            }
            fn summary(&self) -> String {
                "final".into()
            }
            fn latency_summary(&self) -> backend::Result<String> {
                let (result, terminal) = self.run.apply_result(1).unwrap();
                assert!(terminal && result.applied);
                assert_eq!(self.run.metadata().unwrap().0, 1);
                Err("native latency query failed".into())
            }
            fn check_events(&self) -> backend::Result<()> {
                if !self.checked.replace(true) {
                    return Ok(());
                }
                let mut candidate = DspSettings::from(&Options::default());
                candidate.pitch.semitones = 3.0;
                self.run.test_publish(candidate);
                let mut dsp = self.runtime.borrow_mut();
                assert!(dsp.begin_callback());
                dsp.process(
                    &[0.25; 145],
                    &mut [0.0; 145],
                    &mut [0.0; 145],
                    crate::audio::preserve_sample,
                )
                .unwrap();
                self.run.signals.fault();
                Err("native processing fault".into())
            }
            fn check_test_result(&self) -> backend::Result<()> {
                Ok(())
            }
        }

        let options = Options {
            backend: backend::BackendKind::Asio,
            ..Options::default()
        };
        let run = RunControl::new(&options).unwrap();
        let path = NativePath {
            format: "i32",
            rate: 48_000,
            frames: Some((512, 512)),
        };
        let route = Route {
            backend: options.backend,
            input: path,
            main: path,
            preview: None,
        };
        let runtime = run
            .configure((&options).into(), 48_000, route, Mute::shared())
            .unwrap();
        let mut engine = FailedLatency {
            run: run.clone(),
            runtime: RefCell::new(runtime),
            checked: Cell::new(false),
            released: false,
        };
        let info = Mutex::new(AudioInfo::default());
        let status = Mutex::new(String::new());
        let result = run_stream(
            &mut engine,
            &options,
            &run,
            StreamState {
                status: &status,
                info: &info,
                log: &Mutex::new(AudioLog::default()),
                logging: &AtomicBool::new(false),
            },
            options.backend,
        );
        assert_eq!(result.unwrap_err().to_string(), "native processing fault");
        let info = info.into_inner().unwrap();
        assert_eq!(info.dsp_revision, Some(1));
        assert_eq!(info.error.as_deref(), Some("native processing fault"));
        assert!(status
            .into_inner()
            .unwrap()
            .contains("native latency query failed"));
        assert!(engine.released);
    }

    #[test]
    fn timed_out_shutdown_detaches_and_permanently_excludes_start_and_inspect() {
        let mut session = Session::new();
        let options = Options::default();
        let run = RunControl::new(&options).unwrap();
        let (stopping, reached_stop) = std::sync::mpsc::sync_channel(0);
        let (resume, release) = std::sync::mpsc::sync_channel(0);
        let (done, released) = std::sync::mpsc::sync_channel(0);
        session
            .start_worker(options.clone(), run, move |_, run, _| {
                while !run.closed() {
                    thread::yield_now();
                }
                stopping.send(()).unwrap();
                release.recv().unwrap();
                done.send(()).unwrap();
                Ok(())
            })
            .unwrap();

        session.stop();
        reached_stop.recv_timeout(Duration::from_secs(1)).unwrap();
        let before = Instant::now();
        session.shutdown_until(before + Duration::from_millis(10));
        assert!(before.elapsed() < Duration::from_secs(1));
        assert!(session.detached && session.worker.is_none());
        assert!(session.start(options.clone()).is_err());
        assert!(session
            .start(Options {
                inspect: true,
                ..options
            })
            .is_err());
        resume.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn completed_worker_can_be_reaped() {
        let mut session = Session::new();
        let worker = thread::spawn(|| {});
        while !worker.is_finished() {
            thread::yield_now();
        }
        session.worker = Some(worker);
        assert!(!session.poll());
    }
}
