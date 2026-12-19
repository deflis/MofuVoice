//! Window shell, device operations, settings host, and quit flow.
use super::{
    compare_transport, device_choices, saved_device_warning, AppModel, DeviceChoices,
    DeviceOperation, DeviceTicket, DiscoveredRates, QuitRequest, SavePlan, SettingsHostSnapshot,
};
use crate::gui::preferences::Section;
use crate::gui::windows;
use crate::{
    audio::{DspChain, DspSettings},
    backend,
};
use gpui_kit::*;
use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

impl AppModel {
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
    pub fn set_language(
        &mut self,
        language: crate::gui::preferences::Language,
        cx: &mut Context<Self>,
    ) {
        if self.dsp_locked() {
            return;
        }
        self.preferences.language = language;
        self.quit_save_failed = false;
        cx.notify();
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
    pub fn text(&self, key: &str) -> String {
        self.preferences.text(key)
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
    pub(crate) fn begin_device_operation(&mut self) -> DeviceTicket {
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
    pub(crate) fn finish_device_operation(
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
    pub(crate) fn quit_epoch(&self) -> u64 {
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
    pub(super) fn advance_quit(&mut self, generation: u64, cx: &mut Context<Self>) -> bool {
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
    pub(super) fn quit_failed(&mut self, error: String, cx: &mut Context<Self>) {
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
