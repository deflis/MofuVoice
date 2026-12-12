use super::SettingsView;
use crate::gui::draft::NumberField;
use gpui_kit::App;

impl SettingsView {
    pub(super) fn deesser_custom(&self, cx: &App) -> bool {
        [
            (NumberField::DeesserFrequencyHz, 5000.),
            (NumberField::DeesserThresholdDb, -24.),
            (NumberField::DeesserAttackMs, 0.5),
            (NumberField::DeesserReleaseMs, 60.),
        ]
        .into_iter()
        .any(|(field, default)| {
            self.draft(cx).number_text(field).parse::<f64>().ok() != Some(default)
        })
    }
}
