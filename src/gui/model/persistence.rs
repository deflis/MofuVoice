//! Settings persistence and live DSP publish planning.
use super::{
    compare_transport, phase_label, AppModel, DiscoveredRates, PersistedSnapshot, SavePlan,
    SaveWritten,
};
use crate::gui::draft::{DraftError, ErrorField};
use crate::gui::preferences::Preferences;
use crate::{
    audio::DspSettings,
    backend,
    cli::Options,
    live_dsp::{PublishedDsp, TransportSnapshot},
};
use gpui_kit::*;

impl AppModel {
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
    pub(crate) fn normal_save(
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
    pub(crate) fn saved_on_disk(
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
}
