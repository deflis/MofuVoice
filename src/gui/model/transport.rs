//! Audio transport commands and session control on AppModel.
use super::{AppModel, DeviceWarning};
use crate::backend;
use gpui_kit::*;

/// Closed command set for start/stop/mute and censor tone. Views call [`AppModel::dispatch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportCommand {
    Start { inspect: bool },
    Stop,
    ToggleMute,
    HoldCensorTone(bool),
}

impl AppModel {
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
    pub fn transport_locked(&self) -> bool {
        self.active
            || self.busy
            || self.saving
            || self.shutting_down()
            || crate::live_dsp::native_resources_retained()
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

    pub fn dispatch(&mut self, command: TransportCommand, cx: &mut Context<Self>) {
        match command {
            TransportCommand::Start { inspect } => self.start(inspect, cx),
            TransportCommand::Stop => self.stop(cx),
            TransportCommand::ToggleMute => self.toggle_mute(cx),
            TransportCommand::HoldCensorTone(held) => {
                if !held || !self.shutting_down() {
                    self.session
                        .lock()
                        .expect("session control lock")
                        .set_censor_button(held);
                }
            }
        }
    }
}
