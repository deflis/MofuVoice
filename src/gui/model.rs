use super::{
    draft::{DraftError, ErrorField, Generation},
    hotkey::MuteHotkey,
    preferences::{Preferences, Section},
    windows,
};
use crate::{
    audio::{DspChain, DspSettings},
    backend,
    cli::Options,
    live_dsp::{PreparedDsp, PublishedDsp, Reservation, RunControl, TransportSnapshot},
    session::{AudioInfo, AudioLog, Session},
};
use gpui_kit::*;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

/// Published by the settings ViewModel so AppModel never reads a View.
#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct AudioStartGate {
    pub blocks: bool,
    pub message: Option<&'static str>,
}

/// Draft snapshot for quit validation while the settings window is open.
#[derive(Clone)]
pub(super) struct SettingsHostSnapshot {
    pub gate: AudioStartGate,
    pub quit_options: Result<Options, String>,
    pub rates: Option<DiscoveredRates>,
}

#[derive(Clone)]
pub(super) struct PersistedSnapshot {
    pub options: Options,
    pub preferences: Preferences,
}
impl PersistedSnapshot {
    pub fn new(options: Options, preferences: Preferences) -> Self {
        Self {
            options,
            preferences,
        }
    }
    fn matches(&self, options: &Options, preferences: Preferences) -> bool {
        self.preferences == preferences
            && TransportSnapshot::from(&self.options) == TransportSnapshot::from(options)
            && DspSettings::from(&self.options) == DspSettings::from(options)
            && self.options.input_eq_mode == options.input_eq_mode
            && self.options.pre_conversion_eq_mode == options.pre_conversion_eq_mode
            && self.options.eq_mode == options.eq_mode
            && self.options.pitch_unit == options.pitch_unit
            && self.options.deesser_pro == options.deesser_pro
    }
}

pub(super) struct SavePlan {
    pub options: Options,
    preferences: Preferences,
    reservation: Option<Reservation>,
    validate_rate: Option<u32>,
    pub device_operation: Option<DeviceTicket>,
    verified_backend: Option<backend::BackendKind>,
}
pub(super) struct SaveWritten {
    plan: SavePlan,
    wrote: bool,
    prepared: Option<PreparedDsp>,
}
impl SavePlan {
    pub fn validate_device(&mut self) -> Result<(), String> {
        let options = &self.options;
        let kind = backend::resolve(options.backend);
        #[cfg(all(windows, feature = "asio"))]
        let _apartment = if kind == backend::BackendKind::Asio {
            Some(crate::session::ComApartment::initialize().map_err(|e| e.to_string())?)
        } else {
            None
        };
        let mut backend =
            backend::select_with_sample_rate(kind, &options.output_device, options.sample_rate)
                .map_err(|e| e.to_string())?;
        backend
            .set_preview_device(&options.preview_device)
            .map_err(|e| e.to_string())?;
        let run = RunControl::new(options)?;
        backend
            .inspect_configuration(&options.device, options.frames, &options.into(), &run)
            .map_err(|e| {
                #[cfg(all(windows, feature = "asio"))]
                if run.native_retained() {
                    std::mem::forget(_apartment);
                }
                e.to_string()
            })?;
        self.verified_backend = Some(kind);
        Ok(())
    }

    pub fn execute(self, path: PathBuf, write: bool) -> Result<SaveWritten, String> {
        let settings = DspSettings::from(&self.options);
        let prepared = match &self.reservation {
            Some(reservation) => Some(reservation.prepare(settings)?),
            None => {
                if let Some(rate) = self.validate_rate {
                    DspChain::with_sample_rate(settings, rate).map_err(|e| e.to_string())?;
                }
                None
            }
        };
        if write {
            crate::gui_settings::save(&path, &self.options, &self.preferences.stored())
                .map_err(|e| e.to_string())?;
        }
        Ok(SaveWritten {
            plan: self,
            wrote: write,
            prepared,
        })
    }
}

fn compare_transport(
    options: &Options,
    current: &TransportSnapshot,
    preferences: Preferences,
) -> Result<(), String> {
    let candidate = TransportSnapshot::from(options);
    let mut fields = Vec::new();
    for (changed, label) in [
        (candidate.backend != current.backend, "音声バックエンド"),
        (candidate.device != current.device, "入力デバイス"),
        (
            candidate.output_device != current.output_device,
            "出力デバイス",
        ),
        (
            candidate.preview_device != current.preview_device,
            "モニター出力デバイス",
        ),
        (
            candidate.input_channel != current.input_channel,
            "入力チャンネル",
        ),
        (
            candidate.output_channels != current.output_channels,
            "出力チャンネル",
        ),
        (
            candidate.sample_rate != current.sample_rate,
            "サンプルレート",
        ),
        (
            candidate.frames != current.frames,
            "バッファサイズ（サンプル）",
        ),
    ] {
        if changed {
            fields.push(preferences.text(label));
        }
    }
    if fields.is_empty() {
        Ok(())
    } else {
        let sep = if preferences.language == super::preferences::Language::Ja {
            "、"
        } else {
            ", "
        };
        Err(format!(
            "{} ({})",
            preferences.text("デバイス設定を変更するには、音声を停止してから保存してください。"),
            fields.join(sep)
        ))
    }
}

#[derive(Clone)]
pub(super) struct DeviceTicket {
    id: u64,
    completed: Arc<Mutex<Option<Instant>>>,
}

impl DeviceTicket {
    pub fn complete(&self) {
        *self.completed.lock().unwrap() = Some(Instant::now());
    }
    fn completed_at(&self) -> Option<Instant> {
        *self.completed.lock().unwrap()
    }
}

struct DeviceOperation {
    ticket: DeviceTicket,
    quit_generation: Option<u64>,
}

#[derive(Clone)]
pub(super) struct DiscoveredRates {
    pub backend: backend::BackendKind,
    pub input: String,
    pub output: String,
    pub resolved: backend::BackendKind,
    pub rates: backend::DeviceSampleRates,
}

impl DiscoveredRates {
    fn matches(&self, options: &Options) -> bool {
        self.backend == options.backend
            && self.input == options.device
            && self.output == options.output_device
    }

    fn validate(&self, options: &Options, preferences: Preferences) -> Result<(), String> {
        if self.matches(options)
            && self.resolved == backend::BackendKind::Asio
            && !self.rates.common.contains(&options.sample_rate)
        {
            return Err(preferences.text("選択中のサンプルレートには対応していません。"));
        }
        Ok(())
    }
}

#[derive(Clone)]
struct QuitRequest {
    generation: u64,
    deadline: Instant,
    run: Option<Arc<RunControl>>,
    rate: Option<u32>,
    options: Options,
    preferences: Preferences,
    device: Option<DeviceTicket>,
    rates: Option<DiscoveredRates>,
    accept_device_result: bool,
}

pub struct AppModel {
    pub session: Arc<Mutex<Session>>,
    pub saved: Options,
    pub(super) persisted: Option<PersistedSnapshot>,
    startup: PersistedSnapshot,
    pub preferences: Preferences,
    pub path: PathBuf,
    pub info: AudioInfo,
    pub log: Option<AudioLog>,
    pub logging: bool,
    auto_backend: backend::BackendKind,
    pub device_warning: Option<DeviceWarning>,
    device_check: Generation,
    device_operation: Option<DeviceOperation>,
    pub status: String,
    pub error: String,
    pub busy: bool,
    pub saving: bool,
    pub disk_pending: bool,
    pub apply_notice: String,
    quit_generation: u64,
    quit: Option<QuitRequest>,
    pub quit_writing: bool,
    pub active: bool,
    pub muted: bool,
    pub hotkey_error: Option<String>,
    pub closing: bool,
    pub quit_requested: bool,
    pub quit_save_failed: bool,
    opening_settings: bool,
    opening_log: bool,
    opening_spectrum: bool,
    pub settings: Option<AnyWindowHandle>,
    /// Live settings draft published by SettingsModel; cleared when the window closes.
    settings_host: Option<SettingsHostSnapshot>,
    pub log_window: Option<AnyWindowHandle>,
    pub spectrum_window: Option<AnyWindowHandle>,
    pub generation: Generation,
    _hotkey: Option<MuteHotkey>,
    _poll: Task<()>,
}
impl AppModel {
    pub fn new(
        saved: Options,
        persisted: Option<PersistedSnapshot>,
        path: PathBuf,
        preferences: Preferences,
        cx: &mut Context<Self>,
    ) -> Self {
        let session = Arc::new(Mutex::new(Session::new()));
        let poll_session = session.clone();
        let (hotkey, hotkey_error) = match MuteHotkey::start() {
            Ok(hotkey) => (Some(hotkey), None),
            Err(error) => (None, Some(error)),
        };
        let executor = cx.background_executor().clone();
        let poll = cx.spawn(async move |this, cx| loop {
            executor.timer(Duration::from_millis(50)).await;
            let generation = match this.update(cx, |m, _| {
                if m.closing {
                    None
                } else {
                    Some(m.generation.current())
                }
            }) {
                Ok(Some(generation)) => generation,
                Ok(None) => continue,
                Err(_) => break,
            };
            let hotkey_toggle = this
                .update(cx, |m, _| {
                    m._hotkey.as_ref().is_some_and(|h| h.poll_toggle())
                })
                .unwrap_or(false);
            let session = poll_session.clone();
            let snapshot = executor
                .spawn(async move {
                    let mut s = session.lock().expect("session control lock");
                    if hotkey_toggle {
                        s.toggle_mute();
                    }
                    (s.poll(), s.info(), s.status(), s.log_info(), s.muted())
                })
                .await;
            if this
                .update(cx, |m, cx| {
                    if m.closing {
                        return false;
                    }
                    // A start may overtake a previously requested status snapshot.
                    if !m.generation.accepts(generation) {
                        return true;
                    }
                    if m.active != snapshot.0
                        || m.info != snapshot.1
                        || m.status != snapshot.2
                        || (m.logging && m.log != snapshot.3)
                        || m.muted != snapshot.4
                    {
                        m.active = snapshot.0;
                        m.info = snapshot.1;
                        m.status = snapshot.2;
                        m.log = if m.logging { snapshot.3 } else { None };
                        m.muted = snapshot.4;
                        cx.notify();
                    }
                    true
                })
                .ok()
                != Some(true)
            {
                break;
            }
        });
        let auto_backend = backend::resolve(backend::BackendKind::Auto);
        Self {
            session,
            startup: PersistedSnapshot::new(saved.clone(), preferences),
            saved,
            persisted,
            preferences,
            path,
            info: AudioInfo::default(),
            log: None,
            logging: false,
            auto_backend,
            device_warning: None,
            device_check: Generation::default(),
            device_operation: None,
            status: String::new(),
            error: String::new(),
            busy: false,
            saving: false,
            disk_pending: false,
            apply_notice: String::new(),
            quit_generation: 0,
            quit: None,
            quit_writing: false,
            active: false,
            muted: false,
            hotkey_error,
            closing: false,
            quit_requested: false,
            quit_save_failed: false,
            opening_settings: false,
            opening_log: false,
            opening_spectrum: false,
            settings: None,
            settings_host: None,
            log_window: None,
            spectrum_window: None,
            generation: Generation::default(),
            _hotkey: hotkey,
            _poll: poll,
        }
    }

    pub fn publish_settings_host(
        &mut self,
        snapshot: SettingsHostSnapshot,
        cx: &mut Context<Self>,
    ) {
        self.settings_host = Some(snapshot);
        cx.notify();
    }

    pub fn clear_settings_host(&mut self, cx: &mut Context<Self>) {
        self.settings = None;
        self.settings_host = None;
        cx.notify();
    }

    pub fn set_language(&mut self, language: super::preferences::Language, cx: &mut Context<Self>) {
        if self.dsp_locked() {
            return;
        }
        self.preferences.language = language;
        self.quit_save_failed = false;
        cx.notify();
    }

    pub fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        if self.shutting_down() {
            return;
        }
        self.muted = self
            .session
            .lock()
            .expect("session control lock")
            .toggle_mute();
        cx.notify();
    }
    pub fn text(&self, key: &str) -> String {
        self.preferences.text(key)
    }
    pub fn transport_locked(&self) -> bool {
        self.active
            || self.busy
            || self.saving
            || self.shutting_down()
            || crate::live_dsp::native_resources_retained()
    }
    pub fn dsp_locked(&self) -> bool {
        self.saving || self.shutting_down()
    }
    pub fn device_operation_locked(&mut self) -> bool {
        self.busy
            || self.saving
            || self.shutting_down()
            || crate::live_dsp::native_resources_retained()
            || self.session.lock().expect("session control lock").poll()
    }
    pub fn close_matches(&self, options: &Options) -> bool {
        self.persisted
            .as_ref()
            .unwrap_or(&self.startup)
            .matches(options, self.preferences)
    }
    pub fn write_needed(&self, options: &Options, preferences: Preferences) -> bool {
        !self
            .persisted
            .as_ref()
            .is_some_and(|snapshot| snapshot.matches(options, preferences))
    }
    pub fn shutting_down(&self) -> bool {
        self.closing || self.quit_requested
    }
    pub fn report(&mut self, error: impl ToString, cx: &mut Context<Self>) {
        self.error = error.to_string();
        cx.notify();
    }
    pub fn resolve_backend(&self, kind: backend::BackendKind) -> backend::BackendKind {
        match kind {
            backend::BackendKind::Auto => self.auto_backend,
            explicit => explicit,
        }
    }
    pub fn needs_input_device(&self) -> bool {
        self.saved.device.is_empty()
            && self.resolve_backend(self.saved.backend) == backend::BackendKind::Asio
    }
    pub fn can_start(&self, _cx: &App) -> bool {
        !self.transport_locked()
            && !self.needs_input_device()
            && self.device_warning.is_none()
            && !self.has_unsaved_audio_draft()
    }
    pub fn has_unsaved_audio_draft(&self) -> bool {
        self.settings_host
            .as_ref()
            .is_some_and(|host| host.gate.blocks)
    }
    pub fn start_blocked_message(&self, _cx: &App) -> Option<&'static str> {
        if let Some(message) = self
            .settings_host
            .as_ref()
            .and_then(|host| host.gate.message)
        {
            return Some(message);
        }
        self.device_warning.map(DeviceWarning::message).or_else(|| {
            self.needs_input_device()
                .then_some("まず入出力デバイスを選択してください。")
        })
    }
    pub fn check_saved_devices(&mut self, cx: &mut Context<Self>) {
        if self.device_operation_locked() {
            return;
        }
        let ticket = self.begin_device_operation();
        let worker_ticket = ticket.clone();
        let options = self.saved.clone();
        let task = cx.background_executor().spawn(async move {
            let choices = device_choices(options.backend).ok();
            let resolved_auto = (options.backend == backend::BackendKind::Auto)
                .then(|| choices.as_ref().map(|c| c.resolved))
                .flatten();
            let warning = saved_device_warning(&options, choices.as_ref());
            worker_ticket.complete();
            (resolved_auto, warning)
        });
        cx.spawn(async move |this, cx| {
            let (resolved_auto, warning) = task.await;
            _ = this.update(cx, |m, cx| {
                if m.finish_device_operation(&ticket, None) {
                    if let Some(resolved) = resolved_auto {
                        m.auto_backend = resolved;
                    }
                    m.device_warning = warning;
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn begin_device_operation(&mut self) -> DeviceTicket {
        let ticket = DeviceTicket {
            id: self.device_check.advance(),
            completed: Arc::new(Mutex::new(None)),
        };
        assert!(
            self.device_operation.is_none(),
            "device operations must be exclusive"
        );
        self.busy = true;
        self.device_operation = Some(DeviceOperation {
            ticket: ticket.clone(),
            quit_generation: None,
        });
        ticket
    }

    /// Completion releases the native-operation gate regardless of whether
    /// the result may still be displayed or used for a fixed Quit candidate.
    pub(super) fn finish_device_operation(
        &mut self,
        ticket: &DeviceTicket,
        rates: Option<DiscoveredRates>,
    ) -> bool {
        let Some(operation) = self
            .device_operation
            .as_ref()
            .filter(|op| op.ticket.id == ticket.id)
        else {
            return false;
        };
        let binding = operation.quit_generation;
        self.device_operation = None;
        self.busy = false;
        if let Some(generation) = binding {
            if let Some(quit) = &mut self.quit {
                if quit.generation == generation
                    && quit.accept_device_result
                    && quit
                        .device
                        .as_ref()
                        .is_some_and(|device| device.id == ticket.id)
                    && ticket
                        .completed_at()
                        .is_some_and(|finished| finished <= quit.deadline)
                {
                    if let Some(rates) = rates.filter(|rates| rates.matches(&quit.options)) {
                        quit.rates = Some(rates);
                    }
                }
            }
            return false;
        }
        !self.shutting_down()
    }

    pub(super) fn quit_epoch(&self) -> u64 {
        self.quit_generation
    }

    pub fn update_saved_device_warning(
        &mut self,
        kind: backend::BackendKind,
        choices: Option<&DeviceChoices>,
    ) {
        if self.closing {
            return;
        }
        if kind == backend::BackendKind::Auto {
            if let Some(choices) = choices {
                self.auto_backend = choices.resolved;
            }
        }
        if kind == self.saved.backend {
            // A completed discovery supersedes an earlier background check for the saved backend.
            self.device_check.advance();
            self.device_warning = saved_device_warning(&self.saved, choices);
        }
    }
    pub fn start(&mut self, inspect: bool, cx: &mut Context<Self>) {
        if !self.can_start(cx) || self.device_operation_locked() {
            return;
        }
        self.error.clear();
        self.apply_notice.clear();
        let mut options = self.saved.clone();
        options.inspect = inspect;
        self.generation.advance();
        let result = {
            self.session
                .lock()
                .expect("session control lock")
                .start(options)
        };
        match result {
            Ok(()) => {
                self.active = true;
                self.info = self.session.lock().expect("session control lock").info();
            }
            Err(error) => self.error = error,
        }
        cx.notify();
    }
    pub fn stop(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.session.lock().expect("session control lock").stop();
        cx.notify();
    }
    pub fn open_settings(&mut self, section: Option<Section>, cx: &mut Context<Self>) {
        if self.shutting_down() || self.opening_settings {
            return;
        }
        if let Some(section) = section {
            if !self.dsp_locked() && self.preferences.section != section {
                self.preferences.section = section;
                self.quit_save_failed = false;
            }
        }
        let model = cx.entity();
        if let Some(handle) = self.settings {
            cx.defer(move |cx| {
                if model.read(cx).shutting_down() {
                    return;
                }
                if handle.update(cx, |_, w, _| w.activate_window()).is_err() {
                    model.update(cx, |m, cx| {
                        m.clear_settings_host(cx);
                        m.open_settings(None, cx);
                    });
                }
            });
            cx.notify();
            return;
        }
        self.opening_settings = true;
        let options = self.saved.clone();
        // Creating/activating a window can render it synchronously. Release the model first.
        cx.defer(move |cx| {
            if model.read(cx).shutting_down() {
                model.update(cx, |m, _| m.opening_settings = false);
                return;
            }
            let result = windows::settings::open_settings_window(model.clone(), options, cx);
            let mut stale_window = None;
            model.update(cx, |m, cx| {
                m.opening_settings = false;
                match result {
                    Ok(handle) if !m.shutting_down() => {
                        m.settings = Some(handle);
                    }
                    Ok(handle) => stale_window = Some(handle),
                    Err(e) => m.error = e.to_string(),
                }
                cx.notify();
            });
            if let Some(handle) = stale_window {
                _ = handle.update(cx, |_, w, _| w.remove_window());
            }
        });
        cx.notify();
    }
    pub fn open_log(&mut self, cx: &mut Context<Self>) {
        if self.shutting_down() || self.opening_log {
            return;
        }
        let model = cx.entity();
        if let Some(handle) = self.log_window {
            cx.defer(move |cx| {
                if model.read(cx).shutting_down() {
                    return;
                }
                if handle.update(cx, |_, w, _| w.activate_window()).is_err() {
                    model.update(cx, |m, cx| {
                        m.log_window = None;
                        m.set_logging(false, cx);
                        m.open_log(cx);
                    });
                }
            });
            return;
        }
        self.opening_log = true;
        cx.defer(move |cx| {
            if model.read(cx).shutting_down() {
                model.update(cx, |m, _| m.opening_log = false);
                return;
            }
            let close = model.clone();
            let observed = model.clone();
            let result = gpui_kit::open_window(windows::log::window_options(), cx, |window, cx| {
                window.on_window_should_close(cx, move |_, cx| {
                    close.update(cx, |m, cx| {
                        m.log_window = None;
                        m.set_logging(false, cx);
                    });
                    true
                });
                cx.new(|cx| windows::log::LogView::new(observed, cx))
            });
            let mut stale_window = None;
            model.update(cx, |m, cx| {
                m.opening_log = false;
                match result {
                    Ok((handle, _)) if !m.shutting_down() => {
                        m.log_window = Some(handle);
                    }
                    Ok((handle, _)) => stale_window = Some(handle),
                    Err(e) => m.error = e.to_string(),
                };
                cx.notify();
            });
            if let Some(handle) = stale_window {
                _ = handle.update(cx, |_, w, _| w.remove_window());
            }
        });
    }
    pub fn set_logging(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.closing {
            self.logging = false;
            self.log = None;
            cx.notify();
            return;
        }
        self.session
            .lock()
            .expect("session control lock")
            .set_logging(enabled);
        self.logging = enabled;
        if !enabled {
            self.log = None;
        }
        cx.notify();
    }
    pub fn open_spectrum(&mut self, cx: &mut Context<Self>) {
        if self.shutting_down() || self.opening_spectrum {
            return;
        }
        let model = cx.entity();
        if let Some(handle) = self.spectrum_window {
            cx.defer(move |cx| {
                if model.read(cx).shutting_down() {
                    return;
                }
                if handle.update(cx, |_, w, _| w.activate_window()).is_err() {
                    model.update(cx, |m, cx| {
                        m.spectrum_window = None;
                        m.open_spectrum(cx);
                    });
                }
            });
            return;
        }
        self.opening_spectrum = true;
        cx.defer(move |cx| {
            if model.read(cx).shutting_down() {
                model.update(cx, |m, _| m.opening_spectrum = false);
                return;
            }
            let controller = match crate::spectrum::SpectrumController::start() {
                Ok(c) => c,
                Err(e) => {
                    model.update(cx, |m, cx| {
                        m.opening_spectrum = false;
                        m.report(e, cx);
                    });
                    return;
                }
            };
            let close = model.clone();
            let observed = model.clone();
            let result =
                gpui_kit::open_window(windows::spectrum::window_options(), cx, |window, cx| {
                    window.on_window_should_close(cx, move |_, cx| {
                        close.update(cx, |m, cx| {
                            m.spectrum_window = None;
                            cx.notify();
                        });
                        true
                    });
                    cx.new(|cx| windows::spectrum::SpectrumView::new(controller, observed, cx))
                });
            let mut stale_window = None;
            model.update(cx, |m, cx| {
                m.opening_spectrum = false;
                match result {
                    Ok((handle, _)) if !m.shutting_down() => m.spectrum_window = Some(handle),
                    Ok((handle, _)) => stale_window = Some(handle),
                    Err(e) => m.error = e.to_string(),
                };
                cx.notify();
            });
            if let Some(handle) = stale_window {
                _ = handle.update(cx, |_, w, _| w.remove_window());
            }
        });
    }
    pub(super) fn normal_save(
        &mut self,
        options: Options,
        rates: Option<&DiscoveredRates>,
    ) -> Result<SavePlan, DraftError> {
        if self.saving || self.shutting_down() || self.busy {
            return Err(DraftError::plain("設定を保存しています…"));
        }
        let candidate = DspSettings::from(&options);
        let ((info, handle, run, _), same_dsp) = self
            .session
            .lock()
            .expect("session control lock")
            .save_snapshot(&candidate);
        let mut reservation = None;
        let mut validate_rate = None;
        let mut validate_transport = false;
        if let Some(run) = run {
            compare_transport(&options, &run.transport, self.preferences)
                .map_err(DraftError::plain)?;
            if let Some(handle) = handle {
                if !same_dsp {
                    reservation = handle.reserve(&candidate).map_err(DraftError::plain)?;
                }
            } else if !same_dsp
                || !self.persisted.as_ref().is_some_and(|p| {
                    candidate == DspSettings::from(&p.options)
                        && TransportSnapshot::from(&options) == TransportSnapshot::from(&p.options)
                })
            {
                return Err(DraftError::plain(format!(
                    "{} ({})",
                    self.text("音声の開始・停止が終わってから保存してください。"),
                    self.text(phase_label(info.phase))
                )));
            }
        } else {
            if let Some(rates) = rates {
                rates
                    .validate(&options, self.preferences)
                    .map_err(|message| DraftError::for_field(ErrorField::SampleRate, message))?;
            }
            validate_transport =
                TransportSnapshot::from(&options) != TransportSnapshot::from(&self.saved);
            if candidate != DspSettings::from(&self.saved)
                || options.sample_rate != self.saved.sample_rate
            {
                validate_rate = Some(options.sample_rate);
            }
        }
        if validate_transport && crate::live_dsp::native_resources_retained() {
            return Err(DraftError::plain(
                "デバイスを安全に解放できませんでした。アプリを再起動してください。",
            ));
        }
        self.saving = true;
        let device_operation = validate_transport.then(|| self.begin_device_operation());
        self.disk_pending = device_operation.is_none();
        self.apply_notice.clear();
        Ok(SavePlan {
            options,
            preferences: self.preferences,
            reservation,
            validate_rate,
            device_operation,
            verified_backend: None,
        })
    }

    pub(super) fn saved_on_disk(
        &mut self,
        written: SaveWritten,
    ) -> (Options, Option<PublishedDsp>, String) {
        let SaveWritten {
            plan,
            prepared,
            wrote,
        } = written;
        let SavePlan {
            options,
            preferences,
            reservation,
            verified_backend,
            ..
        } = plan;
        if wrote {
            self.persisted = Some(PersistedSnapshot::new(options.clone(), preferences));
        }
        self.saved = options.clone();
        if let Some(resolved) = verified_backend {
            // The complete candidate transport was successfully inspected
            // under the same device exclusion as discovery.
            self.device_warning = None;
            if options.backend == backend::BackendKind::Auto {
                self.auto_backend = resolved;
            }
        }
        self.error.clear();
        self.disk_pending = false;
        self.quit_save_failed = false;
        let (published, message) = match reservation.zip(prepared) {
            Some((reservation, prepared)) => match reservation.publish(prepared) {
                Ok(published) => (
                    Some(published),
                    self.text("設定を保存しました。反映しています…"),
                ),
                Err(reason) => (
                    None,
                    format!(
                        "{} {}",
                        self.text("設定を保存しました（次回の開始時から反映されます）。"),
                        self.text(reason)
                    ),
                ),
            },
            None => (None, self.text("設定を保存しました。")),
        };
        self.apply_notice = message.clone();
        (options, published, message)
    }

    pub fn request_quit(&mut self, cx: &mut Context<Self>) {
        if self.shutting_down() {
            return;
        }
        self.quit_generation = self
            .quit_generation
            .checked_add(1)
            .expect("Quit generation exhausted");
        let generation = self.quit_generation;
        let deadline = Instant::now() + Duration::from_secs(2);
        let device = self.device_operation.as_ref().map(|op| op.ticket.clone());
        if let Some(op) = &mut self.device_operation {
            op.quit_generation.get_or_insert(generation);
        }
        let options = match &self.settings_host {
            Some(host) => host.quit_options.clone(),
            None => Ok(self.saved.clone()),
        };
        let options = match options {
            Ok(options) => options,
            Err(error) => {
                self.quit_failed(error, cx);
                return;
            }
        };
        let (_, _, run, rate) = self
            .session
            .lock()
            .expect("session control lock")
            .snapshot();
        let rates = self
            .settings_host
            .as_ref()
            .and_then(|host| host.rates.clone());
        self.quit = Some(QuitRequest {
            generation,
            deadline,
            run,
            rate,
            options,
            preferences: self.preferences,
            device,
            rates,
            accept_device_result: true,
        });
        self.quit_requested = true;
        self.quit_save_failed = false;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let wait = this
                .update(cx, |m, cx| m.advance_quit(generation, cx))
                .unwrap_or(false);
            if !wait {
                break;
            }
            executor.timer(Duration::from_millis(10)).await;
        })
        .detach();
        cx.notify();
    }

    fn advance_quit(&mut self, generation: u64, cx: &mut Context<Self>) -> bool {
        let Some(request) = self
            .quit
            .as_ref()
            .filter(|q| q.generation == generation)
            .cloned()
        else {
            return false;
        };
        let inspection = request.run.as_ref().filter(|run| run.inspect());
        let inspection_finished = inspection.and_then(|run| run.inspection_finished_at());
        let device_finished = request.device.as_ref().and_then(DeviceTicket::completed_at);
        let device_pending = request.device.as_ref().is_some_and(|ticket| {
            self.device_operation
                .as_ref()
                .is_some_and(|op| op.ticket.id == ticket.id)
        });
        let awaiting_completion = (device_pending && device_finished.is_none())
            || (inspection.is_some() && inspection_finished.is_none());
        let late = device_finished
            .into_iter()
            .chain(inspection_finished)
            .any(|completed| completed > request.deadline);
        if late || (awaiting_completion && Instant::now() >= request.deadline) {
            self.quit_failed(self.text("デバイスの応答待ちがタイムアウトしました。"), cx);
            return false;
        }
        if device_pending || awaiting_completion {
            return true;
        }
        let validated = if let Some(run) = &request.run {
            compare_transport(&request.options, &run.transport, request.preferences)
        } else if let Some(rates) = &request.rates {
            rates.validate(&request.options, request.preferences)
        } else {
            Ok(())
        };
        if let Err(error) = validated {
            self.quit_failed(error, cx);
            return false;
        }
        // Ended runs leave a stale DSP rate in Session::observe while the run
        // handle is already None; validate the next-start candidate rate then.
        let rate = request
            .run
            .as_ref()
            .and(request.rate)
            .unwrap_or(request.options.sample_rate);
        let settings = DspSettings::from(&request.options);
        let validation = cx.background_executor().spawn(async move {
            DspChain::with_sample_rate(settings, rate)
                .map(|_| ())
                .map_err(|error| error.to_string())
        });
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let result = validation.await;
            let proceed = this
                .update(cx, |m, cx| {
                    if !m.quit.as_ref().is_some_and(|q| q.generation == generation) {
                        return false;
                    }
                    if let Err(error) = result {
                        m.quit_failed(error, cx);
                        return false;
                    }
                    m.quit.as_mut().unwrap().accept_device_result = false;
                    m.stop(cx);
                    true
                })
                .unwrap_or(false);
            if !proceed {
                return;
            }
            loop {
                let Ok((pending, current)) = this.update(cx, |m, _| {
                    (
                        m.disk_pending,
                        m.quit.as_ref().is_some_and(|q| q.generation == generation),
                    )
                }) else {
                    return;
                };
                if !current {
                    return;
                }
                if !pending {
                    break;
                }
                executor.timer(Duration::from_millis(10)).await;
            }
            let Ok(Some((path, write))) = this.update(cx, |m, cx| {
                if !m.quit.as_ref().is_some_and(|q| q.generation == generation) {
                    return None;
                }
                m.quit_writing = true;
                cx.notify();
                Some((
                    m.path.clone(),
                    m.write_needed(&request.options, request.preferences),
                ))
            }) else {
                return;
            };
            let result = executor
                .spawn(async move {
                    let plan = SavePlan {
                        options: request.options,
                        preferences: request.preferences,
                        reservation: None,
                        validate_rate: None,
                        device_operation: None,
                        verified_backend: None,
                    };
                    plan.execute(path, write)
                })
                .await;
            _ = this.update(cx, |m, cx| match result {
                Ok(written) => {
                    m.saved_on_disk(written);
                    m.shutdown(cx);
                }
                Err(error) => m.quit_failed(error, cx),
            });
        })
        .detach();
        false
    }

    fn quit_failed(&mut self, error: String, cx: &mut Context<Self>) {
        self.quit = None;
        self.quit_requested = false;
        self.quit_writing = false;
        self.quit_save_failed = true;
        self.report(&error, cx);
        if let Some(handle) = self.settings {
            cx.defer(move |cx| {
                _ = handle.update(cx, |_, window, _| window.activate_window());
            });
        }
    }

    pub fn discard_and_quit(&mut self, cx: &mut Context<Self>) {
        if self.closing || self.quit_writing || (self.quit_requested && self.quit.is_none()) {
            return;
        }
        self.quit_generation = self
            .quit_generation
            .checked_add(1)
            .expect("Quit generation exhausted");
        if let Some(op) = &mut self.device_operation {
            op.quit_generation.get_or_insert(self.quit_generation);
        }
        self.quit = None;
        self.quit_requested = true;
        self.stop(cx);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let wait = this
                .update(cx, |m, cx| {
                    if m.disk_pending {
                        true
                    } else {
                        m.shutdown(cx);
                        false
                    }
                })
                .unwrap_or(false);
            if !wait {
                break;
            }
            executor.timer(Duration::from_millis(10)).await;
        })
        .detach();
        cx.notify();
    }

    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        if self.closing {
            return;
        }
        self.stop(cx);
        self.closing = true;
        self.generation.advance();
        let deadline = Instant::now() + Duration::from_secs(2);
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let pending = this
                .update(cx, |m, _| {
                    let mut session = m.session.lock().expect("session control lock");
                    let pending =
                        session.poll() || m.busy || crate::live_dsp::native_resources_retained();
                    if pending && Instant::now() >= deadline {
                        session.detach_worker();
                    }
                    pending
                })
                .unwrap_or(false);
            if !pending || Instant::now() >= deadline {
                cx.update(|cx| cx.quit());
                break;
            }
            executor.timer(Duration::from_millis(10)).await;
        })
        .detach();
        cx.notify();
    }
}

pub fn phase_label(phase: &str) -> &'static str {
    match phase {
        "opening" => "開始中",
        "running" => "動作中",
        "stopping" => "停止中",
        "stopped" => "停止済み",
        "inspected" => "診断完了",
        "error" => "エラー",
        _ => "準備完了",
    }
}

#[derive(Clone, Debug)]
pub struct DeviceChoices {
    pub inputs: Vec<String>,
    pub outputs: Vec<String>,
    pub resolved: backend::BackendKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DeviceWarning {
    Unavailable,
    Missing,
}

impl DeviceWarning {
    pub fn message(self) -> &'static str {
        match self {
            Self::Unavailable => {
                "利用できる音声デバイスが見つかりません。接続と設定を確認してください。"
            }
            Self::Missing => {
                "設定された音声デバイスが見つかりません。接続とデバイス選択を確認してください。"
            }
        }
    }
}

/// True when `name` resolves the same way the audio backend selects a device.
///
/// CPAL accepts the list label, the bare device name, or the device id, and
/// requires a unique match. ASIO matches driver names without regard to ASCII case.
pub fn device_listed(name: &str, devices: &[String], kind: backend::BackendKind) -> bool {
    if name.is_empty() {
        return true;
    }
    match kind {
        backend::BackendKind::Asio => devices
            .iter()
            .filter(|device| !device.is_empty())
            .any(|device| device.eq_ignore_ascii_case(name)),
        backend::BackendKind::Cpal | backend::BackendKind::Auto => {
            devices
                .iter()
                .filter(|label| !label.is_empty() && cpal_device_matches(name, label))
                .count()
                == 1
        }
    }
}

fn cpal_device_matches(name: &str, label: &str) -> bool {
    if name == label {
        return true;
    }
    split_cpal_label(label).is_some_and(|(device_name, id)| name == device_name || name == id)
}

fn split_cpal_label(label: &str) -> Option<(&str, &str)> {
    let end = label.rfind(']')?;
    if end + 1 != label.len() {
        return None;
    }
    let start = label[..end].rfind(" [")?;
    Some((&label[..start], &label[start + 2..end]))
}

fn saved_device_warning(
    options: &Options,
    choices: Option<&DeviceChoices>,
) -> Option<DeviceWarning> {
    let Some(choices) = choices else {
        return Some(DeviceWarning::Unavailable);
    };
    let missing = |name: &str, devices: &[String]| {
        !name.is_empty() && !device_listed(name, devices, choices.resolved)
    };
    (missing(&options.device, &choices.inputs)
        || (choices.resolved == backend::BackendKind::Cpal
            && (missing(&options.output_device, &choices.outputs)
                || missing(&options.preview_device, &choices.outputs))))
    .then_some(DeviceWarning::Missing)
}

pub fn device_choices(kind: backend::BackendKind) -> Result<DeviceChoices, String> {
    let kind = backend::resolve(kind);
    #[cfg(all(windows, feature = "asio"))]
    let _apartment = if kind == backend::BackendKind::Asio {
        Some(crate::session::ComApartment::initialize().map_err(|e| e.to_string())?)
    } else {
        None
    };
    let selected = backend::select(kind, "").map_err(|e| e.to_string())?;
    Ok(DeviceChoices {
        inputs: selected.device_names().map_err(|e| e.to_string())?,
        outputs: selected.output_device_names().map_err(|e| e.to_string())?,
        resolved: kind,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        device_listed, saved_device_warning, split_cpal_label, DeviceChoices, DeviceWarning,
    };
    use crate::{backend::BackendKind, cli::Options};

    #[cfg(feature = "desktop-tests")]
    fn operation_test_model(
        cx: &mut gpui_kit::TestAppContext,
        options: Options,
    ) -> gpui_kit::Entity<super::AppModel> {
        use gpui_kit::AppContext;
        cx.update(|cx| {
            cx.new(|cx| {
                super::AppModel::new(
                    options,
                    None,
                    Default::default(),
                    super::Preferences::system(),
                    cx,
                )
            })
        })
    }

    #[cfg(feature = "desktop-tests")]
    fn discovered(options: &Options, sample_rate: u32) -> super::DiscoveredRates {
        super::DiscoveredRates {
            backend: options.backend,
            input: options.device.clone(),
            output: options.output_device.clone(),
            resolved: crate::backend::BackendKind::Asio,
            rates: crate::backend::DeviceSampleRates {
                channels: Vec::new(),
                input: vec![sample_rate],
                output: vec![sample_rate],
                common: vec![sample_rate],
            },
        }
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn quit_validates_candidate_rate_when_ended_run_leaves_stale_rate(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::pitch::PitchAlgorithm;
        use gpui_kit::AppContext;

        let directory = std::env::temp_dir().join(format!(
            "mofu-quit-stale-rate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let settings_path = directory.join("settings.ini");
        let prefs = super::Preferences::system();
        let model = cx.update(|cx| {
            cx.new(|cx| {
                super::AppModel::new(
                    Options::default(),
                    Some(super::PersistedSnapshot::new(Options::default(), prefs)),
                    settings_path,
                    prefs,
                    cx,
                )
            })
        });
        model.update(cx, |m, cx| {
            let mut options = Options {
                sample_rate: 48_000,
                ..Options::default()
            };
            options.pitch.algorithm = PitchAlgorithm::StftAsym;
            m.request_quit(cx);
            let generation = m.quit_epoch();
            let quit = m.quit.as_mut().unwrap();
            quit.run = None;
            quit.rate = Some(44_100);
            quit.options = options;
            assert!(!m.advance_quit(generation, cx));
        });
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.closing
            && m.error.is_empty()
            && !m.quit_save_failed));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn quit_uses_timely_worker_results_only_for_the_fixed_candidate(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::{Duration, Instant};
        let options = Options {
            backend: crate::backend::BackendKind::Asio,
            device: "fake".into(),
            ..Options::default()
        };
        let model = operation_test_model(cx, options.clone());
        model.update(cx, |m, cx| {
            let ticket = m.begin_device_operation();
            let matching_rates = discovered(&options, 44_100);
            m.request_quit(cx);
            let generation = m.quit_epoch();
            let deadline = Instant::now() - Duration::from_millis(1);
            m.quit.as_mut().unwrap().deadline = deadline;
            *ticket.completed.lock().unwrap() = Some(deadline - Duration::from_millis(1));
            // Resume after the deadline even though the actual worker finished before it.
            assert!(!m.finish_device_operation(&ticket, Some(matching_rates)));
            assert!(m.quit.as_ref().unwrap().rates.is_some());
            assert!(m.device_warning.is_none());
            assert!(!m.advance_quit(generation, cx));
            assert!(!m.closing && m.quit_save_failed && !m.quit_requested);
            assert!(m
                .error
                .contains(&m.text("選択中のサンプルレートには対応していません。")));
        });
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn quit_times_out_on_save_device_query_and_retry_discards_old_generation_results(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::{Duration, Instant};
        let model = operation_test_model(cx, Options::default());
        model.update(cx, |m, cx| {
            let changed = Options {
                device: "alternate".into(),
                ..Options::default()
            };
            let plan = m.normal_save(changed, None).unwrap();
            let ticket = plan.device_operation.unwrap();
            assert!(m.busy && m.saving && !m.disk_pending);
            m.request_quit(cx);
            let first = m.quit_epoch();
            let original_deadline = Instant::now() - Duration::from_millis(1);
            m.quit.as_mut().unwrap().deadline = original_deadline;
            assert!(!m.advance_quit(first, cx));
            assert!(m.busy && !m.closing && !m.quit_requested && !m.disk_pending);
            assert!(m.device_operation_locked());

            m.request_quit(cx);
            let retry = m.quit_epoch();
            assert!(retry > first);
            assert!(m.advance_quit(retry, cx));
            *ticket.completed.lock().unwrap() = Some(original_deadline + Duration::from_millis(1));
            assert!(!m.finish_device_operation(&ticket, Some(discovered(&m.saved, 44_100))));
            assert!(m.quit.as_ref().unwrap().rates.is_none());
            assert!(!m.busy);
            // Abort this test request before it creates an INI file.
            m.quit_failed("test finished".into(), cx);
        });
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn discard_quit_does_not_wait_in_the_disk_phase_for_a_save_device_query(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let model = operation_test_model(cx, Options::default());
        let ticket = model.update(cx, |m, cx| {
            let plan = m
                .normal_save(
                    Options {
                        device: "alternate".into(),
                        ..Options::default()
                    },
                    None,
                )
                .unwrap();
            assert!(m.busy && !m.disk_pending);
            m.discard_and_quit(cx);
            plan.device_operation.unwrap()
        });
        cx.run_until_parked();
        model.update(cx, |m, _| {
            assert!(m.closing && m.busy);
            ticket.complete();
            assert!(!m.finish_device_operation(&ticket, None));
            assert!(!m.busy);
        });
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn saving_an_inspected_alternate_device_replaces_the_old_missing_warning(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use crate::backend::BackendKind;
        let model = operation_test_model(
            cx,
            Options {
                backend: BackendKind::Cpal,
                device: "old".into(),
                ..Options::default()
            },
        );
        model.update(cx, |m, cx| {
            m.device_warning = Some(super::DeviceWarning::Missing);
            assert!(!m.can_start(cx));
            let alternate = Options {
                device: "new".into(),
                ..m.saved.clone()
            };
            let mut plan = m.normal_save(alternate, None).unwrap();
            let ticket = plan.device_operation.take().unwrap();
            ticket.complete();
            assert!(m.finish_device_operation(&ticket, None));
            plan.verified_backend = Some(BackendKind::Cpal);
            let written = plan.execute(m.path.clone(), false).unwrap();
            m.saved_on_disk(written);
            m.saving = false;
            assert!(m.can_start(cx));
            assert_eq!(m.saved.device, "new");
        });
    }

    #[test]
    fn persisted_settings_classify_every_option_field() {
        use crate::{audio::DspSettings, live_dsp::TransportSnapshot};
        let options = Options::default();
        let Options {
            // Transport
            backend,
            device,
            output_device,
            preview_device,
            input_channel,
            output_channels,
            sample_rate,
            frames,
            // DSP
            input_eq,
            pre_conversion_eq,
            eq,
            voice_enabled,
            pitch,
            limiter,
            gate,
            gate_threshold,
            gate_attack_ms,
            gate_release_ms,
            dereverb,
            deesser,
            deesser_parameters,
            compressor,
            rumble_filter,
            level,
            reverb,
            // Display and editing
            input_eq_mode,
            pre_conversion_eq_mode,
            eq_mode,
            pitch_unit,
            deesser_pro,
            // CLI
            inspect,
            list,
            help,
            seconds,
        } = &options;

        let transport = TransportSnapshot::from(&options);
        assert_eq!(transport.backend, *backend);
        assert_eq!(
            (
                &transport.device,
                &transport.output_device,
                &transport.preview_device
            ),
            (device, output_device, preview_device)
        );
        assert_eq!(
            (transport.input_channel, &transport.output_channels),
            (*input_channel, output_channels)
        );
        assert_eq!(
            (transport.sample_rate, transport.frames),
            (*sample_rate, *frames)
        );

        let dsp = DspSettings::from(&options);
        assert_eq!(
            (&dsp.input_eq, &dsp.pre_conversion_eq, &dsp.eq),
            (input_eq, pre_conversion_eq, eq)
        );
        assert_eq!(
            (dsp.voice_enabled, dsp.pitch, dsp.limiter),
            (*voice_enabled, *pitch, *limiter)
        );
        assert_eq!(
            (
                dsp.gate.enabled,
                dsp.gate.threshold,
                dsp.gate.attack_ms,
                dsp.gate.release_ms
            ),
            (*gate, *gate_threshold, *gate_attack_ms, *gate_release_ms)
        );
        assert_eq!(
            (
                dsp.dereverb,
                dsp.deesser,
                dsp.deesser_parameters,
                dsp.compressor
            ),
            (*dereverb, *deesser, *deesser_parameters, *compressor)
        );
        assert_eq!(
            (dsp.rumble_filter, dsp.level, dsp.reverb),
            (*rumble_filter, *level, *reverb)
        );

        let preferences = super::Preferences::system();
        let baseline = super::PersistedSnapshot::new(options.clone(), preferences);
        let mut cli = options.clone();
        (cli.inspect, cli.list, cli.help, cli.seconds) =
            (!inspect, !list, !help, seconds.or(Some(1)));
        assert!(baseline.matches(&cli, preferences));
        let mut display = options.clone();
        display.input_eq_mode = format!("{input_eq_mode} changed");
        display.pre_conversion_eq_mode = format!("{pre_conversion_eq_mode} changed");
        display.eq_mode = format!("{eq_mode} changed");
        display.pitch_unit = format!("{pitch_unit} changed");
        display.deesser_pro = !deesser_pro;
        assert!(!baseline.matches(&display, preferences));
        assert_eq!(DspSettings::from(&display), dsp);
        display.eq.output_db -= 1.0;
        assert_ne!(DspSettings::from(&display), dsp);

        let mut channels = options;
        channels.output_channels = vec![1, 2];
        let snapshot = super::PersistedSnapshot::new(channels.clone(), preferences);
        channels.output_channels.reverse();
        assert!(snapshot.matches(&channels, preferences));
    }

    #[test]
    fn saved_device_warning_checks_each_cpal_route_and_distinguishes_enumeration_failure() {
        let choices = DeviceChoices {
            inputs: vec!["mic [in-1]".into()],
            outputs: vec!["speaker [out-1]".into(), "headphones [out-2]".into()],
            resolved: BackendKind::Cpal,
        };
        let options = Options {
            device: "mic [in-1]".into(),
            output_device: "speaker [out-1]".into(),
            preview_device: "headphones [out-2]".into(),
            ..Default::default()
        };
        assert_eq!(saved_device_warning(&options, Some(&choices)), None);
        assert_eq!(
            saved_device_warning(&Options::default(), Some(&choices)),
            None
        );
        for missing in [
            Options {
                device: "missing".into(),
                ..options.clone()
            },
            Options {
                output_device: "missing".into(),
                ..options.clone()
            },
            Options {
                preview_device: "missing".into(),
                ..options.clone()
            },
        ] {
            assert_eq!(
                saved_device_warning(&missing, Some(&choices)),
                Some(DeviceWarning::Missing)
            );
        }
        assert_eq!(
            saved_device_warning(&options, None),
            Some(DeviceWarning::Unavailable)
        );
        for (device, output, preview) in [
            ("mic", "speaker [out-1]", "headphones [out-2]"),
            ("in-1", "out-1", "out-2"),
            ("mic [in-1]", "speaker", "headphones"),
        ] {
            let aliases = Options {
                device: device.into(),
                output_device: output.into(),
                preview_device: preview.into(),
                ..Default::default()
            };
            assert_eq!(
                saved_device_warning(&aliases, Some(&choices)),
                None,
                "device={device} output={output} preview={preview}"
            );
        }
    }

    #[test]
    fn device_listed_matches_cpal_aliases_and_asio_case() {
        let labels = vec![
            "Built-in Mic [mic-1]".into(),
            "USB Mic [mic-2]".into(),
            "Shared Name [a]".into(),
            "Shared Name [b]".into(),
        ];
        assert!(device_listed(
            "Built-in Mic [mic-1]",
            &labels,
            BackendKind::Cpal
        ));
        assert!(device_listed("Built-in Mic", &labels, BackendKind::Cpal));
        assert!(device_listed("mic-1", &labels, BackendKind::Cpal));
        assert!(!device_listed("Shared Name", &labels, BackendKind::Cpal));
        assert!(!device_listed("missing", &labels, BackendKind::Cpal));
        assert_eq!(
            split_cpal_label("Built-in Mic [mic-1]"),
            Some(("Built-in Mic", "mic-1"))
        );

        let drivers = vec!["ASIO4ALL v2".into(), "Realtek ASIO".into()];
        assert!(device_listed("asio4all v2", &drivers, BackendKind::Asio));
        assert!(device_listed("Realtek ASIO", &drivers, BackendKind::Asio));
        assert!(!device_listed("missing", &drivers, BackendKind::Asio));
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn discovery_recovers_start_only_for_saved_backend(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext;

        let model = cx.update(|cx| {
            cx.new(|cx| {
                let options = Options {
                    backend: BackendKind::Cpal,
                    device: "mic".into(),
                    ..Default::default()
                };
                super::AppModel::new(
                    options.clone(),
                    None,
                    Default::default(),
                    super::Preferences::system(),
                    cx,
                )
            })
        });
        let choices = DeviceChoices {
            inputs: vec!["mic".into()],
            outputs: vec![],
            resolved: BackendKind::Cpal,
        };
        model.update(cx, |model, cx| {
            let older_check = model.device_check.advance();
            model.device_warning = Some(DeviceWarning::Unavailable);
            assert!(!model.can_start(cx));
            model.update_saved_device_warning(BackendKind::Auto, Some(&choices));
            assert!(!model.can_start(cx));
            assert!(model.device_check.accepts(older_check));
            model.update_saved_device_warning(BackendKind::Cpal, Some(&choices));
            assert!(model.can_start(cx));
            assert!(!model.device_check.accepts(older_check));
            model.saved.device = "missing".into();
            model.update_saved_device_warning(BackendKind::Cpal, Some(&choices));
            assert_eq!(model.device_warning, Some(DeviceWarning::Missing));
            assert!(!model.can_start(cx));
            model.saved.device = "mic".into();
            model.update_saved_device_warning(BackendKind::Cpal, None);
            assert!(!model.can_start(cx));
            assert_eq!(model.device_warning, Some(DeviceWarning::Unavailable));
        });
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn persist_and_quit_skips_unmodified_writes_and_allows_retry_after_save_failure(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::AppContext;

        let blocker = std::env::temp_dir().join(format!(
            "mofu-quit-readonly-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&blocker, "not a directory").unwrap();
        let settings_path = blocker.join("settings.ini");

        let prefs = super::Preferences {
            language: crate::gui::preferences::Language::En,
            section: super::Section::Voice,
        };
        let unmodified = cx.update(|cx| {
            cx.new(|cx| {
                super::AppModel::new(
                    Options::default(),
                    Some(super::PersistedSnapshot::new(Options::default(), prefs)),
                    settings_path.clone(),
                    prefs,
                    cx,
                )
            })
        });
        unmodified.update(cx, |m, cx| m.request_quit(cx));
        cx.run_until_parked();
        assert!(unmodified.read_with(cx, |m, _| m.closing && m.error.is_empty()));

        let modified = cx.update(|cx| {
            cx.new(|cx| super::AppModel::new(Options::default(), None, settings_path, prefs, cx))
        });
        modified.update(cx, |m, cx| {
            m.preferences.language = crate::gui::preferences::Language::Ja;
            m.request_quit(cx);
        });
        cx.run_until_parked();
        assert!(modified.read_with(cx, |m, _| !m.closing
            && !m.quit_requested
            && m.quit_save_failed
            && !m.error.is_empty()));

        modified.update(cx, |m, cx| m.request_quit(cx));
        cx.run_until_parked();
        assert!(modified.read_with(cx, |m, _| !m.closing && m.quit_save_failed));
        modified.update(cx, |m, cx| m.discard_and_quit(cx));
        cx.run_until_parked();
        assert!(modified.read_with(cx, |m, _| m.closing));

        std::fs::remove_file(blocker).unwrap();
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn persist_and_quit_writes_launch_overrides(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext;

        let directory = std::env::temp_dir().join(format!(
            "mofu-quit-launch-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).unwrap();
        let settings_path = directory.join("settings.ini");
        let disk = Options::default();
        let mut launched = disk.clone();
        launched.pitch.semitones = 7.5;

        let model = cx.update(|cx| {
            cx.new(|cx| {
                super::AppModel::new(
                    launched,
                    Some(super::PersistedSnapshot::new(
                        disk,
                        super::Preferences {
                            language: crate::gui::preferences::Language::En,
                            section: super::Section::Voice,
                        },
                    )),
                    settings_path.clone(),
                    super::Preferences {
                        language: crate::gui::preferences::Language::En,
                        section: super::Section::Voice,
                    },
                    cx,
                )
            })
        });
        model.update(cx, |m, cx| m.request_quit(cx));
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.closing && m.error.is_empty()));
        let saved = crate::gui_settings::load(&settings_path).unwrap();
        assert_eq!(saved.options.pitch.semitones, 7.5);
        let _ = std::fs::remove_dir_all(directory);
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn closing_cancels_deferred_window_open_and_avoids_session_lock_in_set_logging(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::AppContext;

        let model = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::gui::theme::init(cx);
            cx.new(|cx| {
                super::AppModel::new(
                    Options::default(),
                    None,
                    Default::default(),
                    super::Preferences::system(),
                    cx,
                )
            })
        });
        model.update(cx, |m, cx| {
            m.open_log(cx);
            m.closing = true;
        });
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.log_window.is_none() && !m.opening_log));

        model.update(cx, |m, cx| {
            m.closing = false;
            m.open_settings(None, cx);
            m.open_log(cx);
            m.open_spectrum(cx);
            m.quit_requested = true;
        });
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.settings.is_none()
            && !m.opening_settings
            && m.log_window.is_none()
            && !m.opening_log
            && m.spectrum_window.is_none()
            && !m.opening_spectrum));

        model.update(cx, |m, _| m.closing = true);
        let session = model.read_with(cx, |m, _| m.session.clone());
        let _held = session.lock().unwrap();
        model.update(cx, |m, cx| m.set_logging(true, cx));
        assert!(model.read_with(cx, |m, _| !m.logging));
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn quit_requested_locks_start_and_controls(cx: &mut gpui_kit::TestAppContext) {
        use gpui_kit::AppContext;

        let model = cx.update(|cx| {
            cx.new(|cx| {
                let options = Options {
                    backend: BackendKind::Cpal,
                    ..Default::default()
                };
                super::AppModel::new(
                    options.clone(),
                    None,
                    Default::default(),
                    super::Preferences::system(),
                    cx,
                )
            })
        });
        model.update(cx, |m, cx| {
            assert!(m.can_start(cx));
            assert!(!m.transport_locked());
            m.quit_requested = true;
            assert!(m.shutting_down());
            assert!(m.transport_locked());
            assert!(!m.can_start(cx));
        });
    }
}
