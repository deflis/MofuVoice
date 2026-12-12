use super::CloseTarget;
use crate::gui::{
    draft::{DraftError, ErrorField, Generation, SettingsDraft},
    model::{self, AppModel, AudioStartGate, DiscoveredRates, SettingsHostSnapshot},
    preferences::{Language, Preferences, Section},
};
use crate::{
    backend::{self, BackendKind},
    cli::Options,
};
use gpui_kit::*;
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ObservedModel {
    pub language: Language,
    pub section: Section,
    pub active: bool,
    pub busy: bool,
    pub saving: bool,
    pub closing: bool,
    pub quit_requested: bool,
    pub quit_save_failed: bool,
    pub quit_epoch: u64,
    pub auto_backend: BackendKind,
}

impl ObservedModel {
    pub fn capture(model: &AppModel) -> Self {
        Self {
            language: model.preferences.language,
            section: model.preferences.section,
            active: model.active,
            busy: model.busy,
            saving: model.saving,
            closing: model.closing,
            quit_requested: model.quit_requested,
            quit_save_failed: model.quit_save_failed,
            quit_epoch: model.quit_epoch(),
            auto_backend: model.resolve_backend(BackendKind::Auto),
        }
    }

    pub fn locked(&self) -> bool {
        self.active || self.busy || self.saving || self.closing || self.quit_requested
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    Save,
    Discover,
}

/// Discovery payload for the View to sync device selects after SettingsModel finishes.
pub(super) type DiscoveryResult = Result<
    (
        model::DeviceChoices,
        Result<Option<backend::DeviceSampleRates>, String>,
    ),
    String,
>;

pub struct SettingsModel {
    pub(super) model: Entity<AppModel>,
    pub(super) base: Options,
    pub(super) draft: SettingsDraft,
    pub(super) expanded_details: BTreeSet<Section>,
    pub(super) handle: AnyWindowHandle,
    pub(super) generation: Generation,
    pub(super) operation: Option<Operation>,
    pub(super) discovery_deferred: Option<u64>,
    /// Incremented when a discovery result is ready for select widget sync.
    pub(super) discovery_seq: u64,
    pub(super) pending_discovery: Option<DiscoveryResult>,
    pub(super) discard_target: CloseTarget,
    pub(super) close: CloseTarget,
    pub(super) error: Option<DraftError>,
    pub(super) device_error: String,
    pub(super) notice: String,
    pub(super) rates: Option<backend::DeviceSampleRates>,
    pub(super) rate_source: Option<DiscoveredRates>,
    pub(super) observed: ObservedModel,
    _observe: Subscription,
}

impl SettingsModel {
    pub fn new(
        model: Entity<AppModel>,
        options: Options,
        handle: AnyWindowHandle,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = SettingsDraft::from_options(&options);
        let observe = cx.observe(&model, move |this, model, cx| {
            let snapshot = ObservedModel::capture(model.read(cx));
            let quit_failed = snapshot.quit_save_failed && !this.observed.quit_save_failed;
            let model_changed = this.observed != snapshot;
            let resume_close = this.close != CloseTarget::None
                && !this.pending()
                && !snapshot.busy
                && !snapshot.closing;
            if this
                .discovery_deferred
                .is_some_and(|epoch| epoch != snapshot.quit_epoch)
            {
                this.discovery_deferred = None;
            }
            let resume_discover =
                this.discovery_deferred == Some(snapshot.quit_epoch) && !snapshot.locked();
            if !model_changed && !resume_close && !resume_discover && !quit_failed {
                return;
            }
            this.observed = snapshot;
            if quit_failed {
                let error = this.model.read(cx).error.clone();
                this.report_quit_error(error, cx);
            }
            cx.notify();
            if this.close != CloseTarget::None
                && !this.pending()
                && !this.model.read(cx).busy
                && !this.model.read(cx).closing
            {
                this.save(this.close, cx);
            } else if this.discovery_deferred == Some(this.model.read(cx).quit_epoch())
                && !this.model.read(cx).transport_locked()
            {
                this.discover(cx);
            }
        });
        let observed = ObservedModel::capture(model.read(cx));
        Self {
            model,
            base: options,
            draft,
            expanded_details: BTreeSet::new(),
            handle,
            generation: Generation::default(),
            operation: None,
            discovery_deferred: None,
            discovery_seq: 0,
            pending_discovery: None,
            discard_target: CloseTarget::None,
            close: CloseTarget::None,
            error: None,
            device_error: String::new(),
            notice: String::new(),
            rates: None,
            rate_source: None,
            observed,
            _observe: observe,
        }
    }

    pub fn pending(&self) -> bool {
        self.operation.is_some()
    }

    pub(super) fn options(&self) -> Result<Options, DraftError> {
        let options = self.draft.to_options()?;
        self.validate_discovered_rates(&options)?;
        Ok(options)
    }

    pub fn audio_start_block_reason(&self, saved: &Options) -> Option<&'static str> {
        match self.options() {
            Ok(options) if options != *saved => {
                Some("未保存の変更があります。設定を保存してから音声を開始してください。")
            }
            Ok(_) => None,
            Err(error) if error.field == Some(ErrorField::SampleRate) => {
                Some("選択中のサンプルレートには対応していません。")
            }
            Err(_) => Some("未保存の変更があります。設定を保存してから音声を開始してください。"),
        }
    }

    #[allow(dead_code)]
    pub fn blocks_audio_start(&self, saved: &Options) -> bool {
        self.audio_start_block_reason(saved).is_some()
    }

    pub(super) fn validate_discovered_rates(&self, options: &Options) -> Result<(), DraftError> {
        let Some(rates) = &self.rates else {
            return Ok(());
        };
        let resolved = match self.draft.backend {
            BackendKind::Auto => self.observed.auto_backend,
            explicit => explicit,
        };
        if resolved == BackendKind::Asio && !rates.common.contains(&options.sample_rate) {
            return Err(DraftError::for_field(
                ErrorField::SampleRate,
                "選択中のサンプルレートには対応していません。",
            ));
        }
        Ok(())
    }

    pub fn quit_candidate(&self, preferences: Preferences) -> Result<Options, String> {
        self.draft
            .to_options()
            .map_err(|error| error.format(&preferences, self.draft.pitch_unit))
    }

    #[allow(dead_code)]
    pub(in crate::gui) fn quit_rates(&self) -> Option<DiscoveredRates> {
        self.rate_source.clone()
    }

    pub fn publish_host(&mut self, cx: &mut Context<Self>) {
        let preferences = self.model.read(cx).preferences;
        let saved = self.model.read(cx).saved.clone();
        let message = self.audio_start_block_reason(&saved);
        let snapshot = SettingsHostSnapshot {
            gate: AudioStartGate {
                blocks: message.is_some(),
                message,
            },
            quit_options: self.quit_candidate(preferences),
            rates: self.rate_source.clone(),
        };
        self.model
            .update(cx, |m, cx| m.publish_settings_host(snapshot, cx));
    }

    pub(super) fn clear_feedback(&mut self) {
        self.error = None;
        self.notice.clear();
        self.discard_target = CloseTarget::None;
    }

    pub(super) fn error_text(&self, cx: &App) -> String {
        self.error
            .as_ref()
            .map(|error| error.format(&self.model.read(cx).preferences, self.draft.pitch_unit))
            .unwrap_or_default()
    }

    pub(super) fn resolved_backend(&self) -> BackendKind {
        match self.draft.backend {
            BackendKind::Auto => self.observed.auto_backend,
            explicit => explicit,
        }
    }

    pub fn close_requested(&mut self, cx: &mut Context<Self>) {
        self.save(CloseTarget::Settings, cx);
    }

    pub fn finish_close(
        &mut self,
        target: CloseTarget,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.close = CloseTarget::None;
        match target {
            CloseTarget::None => {}
            CloseTarget::Application => {
                self.model.update(cx, |m, cx| m.discard_and_quit(cx));
            }
            CloseTarget::Settings => {
                self.generation.advance();
                self.model.update(cx, |m, cx| {
                    m.clear_settings_host(cx);
                });
                if let Some(window) = window {
                    window.remove_window();
                } else {
                    let handle = self.handle;
                    cx.defer(move |cx| {
                        _ = handle.update(cx, |_, window, _| window.remove_window());
                    });
                }
            }
        }
    }

    pub fn discard_and_close(&mut self, cx: &mut Context<Self>) {
        if self.pending() || self.model.read(cx).shutting_down() {
            return;
        }
        self.finish_close(self.discard_target, None, cx);
        cx.notify();
    }

    pub fn report_quit_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.save_failed(DraftError::plain(error), CloseTarget::Application, cx);
    }

    pub(super) fn save_failed(
        &mut self,
        error: DraftError,
        target: CloseTarget,
        cx: &mut Context<Self>,
    ) {
        self.error = Some(error);
        self.discard_target = target;
        self.close = CloseTarget::None;
        cx.notify();
    }

    pub fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        let changed = self.model.update(cx, |m, cx| {
            if m.dsp_locked() || m.preferences.section == section {
                return false;
            }
            m.preferences.section = section;
            m.quit_save_failed = false;
            cx.notify();
            true
        });
        if changed {
            self.discard_target = CloseTarget::None;
            cx.notify();
        }
    }

    pub fn save(&mut self, target: CloseTarget, cx: &mut Context<Self>) {
        if target == CloseTarget::Application {
            let model = self.model.clone();
            cx.defer(move |cx| model.update(cx, |m, cx| m.request_quit(cx)));
            return;
        }
        if self.model.read(cx).shutting_down() {
            return;
        }
        if self.operation == Some(Operation::Save) {
            if target == CloseTarget::Settings {
                self.close = target;
            } else {
                self.notice = self.model.read(cx).text("設定を保存しています…");
                cx.notify();
            }
            return;
        }
        let options = match self.draft.to_options() {
            Ok(options) => options,
            Err(error) => {
                self.save_failed(error, target, cx);
                return;
            }
        };
        if target == CloseTarget::Settings && self.model.read(cx).close_matches(&options) {
            self.finish_close(target, None, cx);
            return;
        }
        if self.pending() || self.model.read(cx).busy {
            self.save_failed(
                DraftError::plain("デバイスの確認が終わってから保存してください。"),
                target,
                cx,
            );
            return;
        }
        let plan = self.model.update(cx, |m, cx| {
            let result = m.normal_save(options, self.rate_source.as_ref());
            cx.notify();
            result
        });
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                self.save_failed(error, target, cx);
                return;
            }
        };
        self.close = target;
        self.error = None;
        self.discard_target = CloseTarget::None;
        self.notice.clear();
        self.operation = Some(Operation::Save);
        let model = self.model.clone();
        let path = model.read(cx).path.clone();
        let write = model
            .read(cx)
            .write_needed(&plan.options, model.read(cx).preferences);
        let generation = self.generation.advance();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let mut plan = plan;
            let validation = if let Some(ticket) = plan.device_operation.take() {
                let worker_ticket = ticket.clone();
                let (checked_plan, validation) = executor
                    .spawn(async move {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            plan.validate_device()
                        }))
                        .unwrap_or_else(|_| Err("デバイスの確認が中断されました。".into()));
                        worker_ticket.complete();
                        (plan, result)
                    })
                    .await;
                plan = checked_plan;
                let continue_save = model.update(cx, |m, cx| {
                    let ordinary = m.finish_device_operation(&ticket, None);
                    m.disk_pending = ordinary && validation.is_ok();
                    if !ordinary {
                        m.saving = false;
                    }
                    cx.notify();
                    ordinary
                });
                if !continue_save {
                    _ = this.update(cx, |m, cx| {
                        if m.generation.accepts(generation) {
                            m.operation = None;
                            m.close = CloseTarget::None;
                            cx.notify();
                        }
                    });
                    return;
                }
                validation
            } else {
                Ok(())
            };
            let disk = match validation {
                Ok(()) => {
                    executor
                        .spawn(async move {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                plan.execute(path, write)
                            }))
                            .unwrap_or_else(|_| Err("設定の保存が中断されました。".into()))
                        })
                        .await
                }
                Err(error) => Err(error),
            };
            let written = match disk {
                Ok(written) => written,
                Err(error) => {
                    model.update(cx, |m, cx| {
                        m.saving = false;
                        m.disk_pending = false;
                        m.report(&error, cx);
                    });
                    _ = this.update(cx, |m, cx| {
                        if m.generation.accepts(generation) {
                            m.operation = None;
                            m.save_failed(DraftError::plain(error), m.close, cx);
                        }
                    });
                    return;
                }
            };
            let (options, published, mut message) = model.update(cx, |m, cx| {
                let result = m.saved_on_disk(written);
                cx.notify();
                result
            });
            _ = this.update(cx, |m, cx| {
                if m.generation.accepts(generation) {
                    m.base = options;
                    m.notice = message.clone();
                    m.publish_host(cx);
                    cx.notify();
                }
            });
            if let Some(published) = published {
                loop {
                    executor.timer(std::time::Duration::from_millis(10)).await;
                    if let Some((result, terminal)) = published.run.apply_result(published.revision)
                    {
                        let updated = model.update(cx, |m, _| {
                            if result.switching {
                                m.text("設定を切り替え中…")
                            } else if result.applied {
                                let mut text = if result.active_samples != result.previous_samples {
                                    let scale = 1000.0 / f64::from(result.rate);
                                    format!(
                                        "{} ({}: {:.2} → {:.2} ms)",
                                        m.text("設定を反映しました。"),
                                        m.text("DSP遅延"),
                                        result.previous_samples as f64 * scale,
                                        result.active_samples as f64 * scale
                                    )
                                } else {
                                    m.text("設定を反映しました。")
                                };
                                if let Some(reason) = &result.reason {
                                    text.push_str(&format!(" {}", m.text(reason)));
                                }
                                text
                            } else {
                                let mut text =
                                    m.text("設定を保存しました（次回の開始時から反映されます）。");
                                if let Some(reason) = &result.reason {
                                    text.push_str(&format!(" {}", m.text(reason)));
                                }
                                text
                            }
                        });
                        if updated != message {
                            message = updated;
                            model.update(cx, |m, cx| {
                                m.apply_notice = message.clone();
                                cx.notify();
                            });
                            _ = this.update(cx, |m, cx| {
                                if m.generation.accepts(generation) {
                                    m.notice = message.clone();
                                    cx.notify();
                                }
                            });
                        }
                        if terminal {
                            break;
                        }
                    }
                }
            }
            model.update(cx, |m, cx| {
                m.saving = false;
                cx.notify();
            });
            _ = this.update(cx, |m, cx| {
                if m.generation.accepts(generation) {
                    m.operation = None;
                    m.finish_close(m.close, None, cx);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn discover(&mut self, cx: &mut Context<Self>) {
        if self.model.read(cx).shutting_down() || self.pending() {
            return;
        }
        self.discovery_deferred = self.model.update(cx, |m, _| {
            m.device_operation_locked().then(|| m.quit_epoch())
        });
        if self.discovery_deferred.is_some() {
            cx.notify();
            return;
        }
        let kind = self.draft.backend;
        self.operation = Some(Operation::Discover);
        self.rates = None;
        self.rate_source = None;
        self.device_error.clear();
        let ticket = self.model.update(cx, |m, cx| {
            let ticket = m.begin_device_operation();
            cx.notify();
            ticket
        });
        let worker_ticket = ticket.clone();
        let device = self.draft.device.clone();
        let output = self.draft.output_device.clone();
        let discovered_input = device.clone();
        let discovered_output = output.clone();
        let generation = self.generation.advance();
        let task = cx.background_executor().spawn(async move {
            let discover = || {
                let choices = model::device_choices(kind)?;
                let rates = (|| {
                    if choices.resolved == BackendKind::Asio && device.is_empty() {
                        return Ok(None);
                    }
                    #[cfg(all(windows, feature = "asio"))]
                    let _apartment = if choices.resolved == BackendKind::Asio {
                        Some(
                            crate::session::ComApartment::initialize()
                                .map_err(|e| e.to_string())?,
                        )
                    } else {
                        None
                    };
                    let run = crate::live_dsp::RunControl::new(&Options {
                        inspect: true,
                        backend: kind,
                        device: device.clone(),
                        output_device: output.clone(),
                        ..Options::default()
                    })?;
                    let result = backend::select(choices.resolved, &output)
                        .and_then(|s| s.supported_sample_rates(&device, &run))
                        .map(Some)
                        .map_err(|e| e.to_string());
                    #[cfg(all(windows, feature = "asio"))]
                    if run.native_retained() {
                        std::mem::forget(_apartment);
                    }
                    result
                })();
                Ok::<_, String>((choices, rates))
            };
            let result = std::panic::catch_unwind(discover)
                .unwrap_or_else(|_| Err("デバイスの検出が中断されました。".into()));
            worker_ticket.complete();
            result
        });
        let model = self.model.clone();
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let rates = result.as_ref().ok().and_then(|(choices, rates)| {
                Some(DiscoveredRates {
                    backend: kind,
                    input: discovered_input,
                    output: discovered_output,
                    resolved: choices.resolved,
                    rates: rates.as_ref().ok()?.as_ref()?.clone(),
                })
            });
            let apply = model.update(cx, |m, cx| {
                let apply = m.finish_device_operation(&ticket, rates.clone());
                if apply {
                    m.update_saved_device_warning(
                        kind,
                        result.as_ref().ok().map(|(choices, _)| choices),
                    );
                }
                cx.notify();
                apply
            });
            let resume_save = this
                .update(cx, |m, cx| {
                    if !m.generation.accepts(generation) {
                        return None;
                    }
                    m.operation = None;
                    if apply {
                        m.rate_source = rates;
                        m.apply_discovery_state(&result);
                        m.pending_discovery = Some(result);
                        m.discovery_seq = m.discovery_seq.wrapping_add(1);
                        m.publish_host(cx);
                    }
                    let target = m.close;
                    cx.notify();
                    apply.then_some(target).filter(|t| *t != CloseTarget::None)
                })
                .ok()
                .flatten();
            if let Some(target) = resume_save {
                _ = this.update(cx, |m, cx| m.save(target, cx));
            }
        })
        .detach();
        cx.notify();
    }

    pub(super) fn apply_discovery_state(&mut self, result: &DiscoveryResult) {
        self.device_error.clear();
        match result {
            Ok((choices, rates)) => {
                if self.draft.backend == BackendKind::Auto {
                    self.observed.auto_backend = choices.resolved;
                }
                match rates {
                    Ok(rates) => self.rates = rates.clone(),
                    Err(e) => {
                        if self.device_error.is_empty() {
                            self.device_error = e.clone();
                        }
                    }
                }
            }
            Err(e) => self.device_error = e.clone(),
        }
    }
}
