use crate::{audio::FilterStage, gui_settings::UiPreferences};
use std::{collections::BTreeMap, sync::OnceLock};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    Ja,
    En,
}

impl Language {
    pub fn code(self) -> &'static str {
        match self {
            Self::Ja => "ja",
            Self::En => "en",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ja" => Some(Self::Ja),
            "en" => Some(Self::En),
            _ => None,
        }
    }

    pub fn toggle(self) -> Self {
        match self {
            Self::Ja => Self::En,
            Self::En => Self::Ja,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Section {
    Overview,
    Devices,
    InputEq,
    Limiter,
    NoiseGate,
    Dereverb,
    Deesser,
    Compressor,
    PreConversionEq,
    Voice,
    PostConversionEq,
    AutoLevel,
    PostCompressor,
    Reverb,
}

impl Section {
    pub const CHAIN: [Self; 12] = [
        Self::InputEq,
        Self::Limiter,
        Self::NoiseGate,
        Self::Dereverb,
        Self::Deesser,
        Self::Compressor,
        Self::PreConversionEq,
        Self::Voice,
        Self::PostConversionEq,
        Self::AutoLevel,
        Self::PostCompressor,
        Self::Reverb,
    ];

    pub const ALL: [Self; 14] = [
        Self::Overview,
        Self::Devices,
        Self::InputEq,
        Self::Limiter,
        Self::NoiseGate,
        Self::Dereverb,
        Self::Deesser,
        Self::Compressor,
        Self::PreConversionEq,
        Self::Voice,
        Self::PostConversionEq,
        Self::AutoLevel,
        Self::PostCompressor,
        Self::Reverb,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Devices => "devices",
            Self::InputEq => "inputEq",
            Self::Limiter => "limiter",
            Self::NoiseGate => "noiseGate",
            Self::Dereverb => "dereverb",
            Self::Deesser => "deesser",
            Self::Compressor => "compressor",
            Self::PreConversionEq => "preConversionEq",
            Self::Voice => "voice",
            Self::PostConversionEq => "postConversionEq",
            Self::AutoLevel => "autoLevel",
            Self::PostCompressor => "postCompressor",
            Self::Reverb => "reverb",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Overview => "フィルタ構成",
            Self::Devices => "音声デバイス",
            Self::InputEq => "入力EQ",
            Self::Limiter => "ピーク保護",
            Self::NoiseGate => "ノイズゲート",
            Self::Dereverb => "反響低減",
            Self::Deesser => "ディエッサー",
            Self::Compressor => "コンプレッサー",
            Self::PreConversionEq => "変換前EQ",
            Self::Voice => "声の変換",
            Self::PostConversionEq => "変換後EQ",
            Self::AutoLevel => "自動音量調整",
            Self::PostCompressor => "変換後コンプレッサー",
            Self::Reverb => "リバーブ",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|section| section.id() == value)
    }

    pub fn from_stage(stage: FilterStage) -> Self {
        match stage {
            FilterStage::InputEq => Self::InputEq,
            FilterStage::Limiter => Self::Limiter,
            FilterStage::NoiseGate => Self::NoiseGate,
            FilterStage::Dereverb => Self::Dereverb,
            FilterStage::Deesser => Self::Deesser,
            FilterStage::Compressor => Self::Compressor,
            FilterStage::PreConversionEq => Self::PreConversionEq,
            FilterStage::Voice => Self::Voice,
            FilterStage::PostConversionEq => Self::PostConversionEq,
            FilterStage::Level => Self::AutoLevel,
            FilterStage::Reverb => Self::Reverb,
        }
    }

    pub fn filter_stage(self) -> Option<FilterStage> {
        match self {
            Self::InputEq => Some(FilterStage::InputEq),
            Self::Limiter => Some(FilterStage::Limiter),
            Self::NoiseGate => Some(FilterStage::NoiseGate),
            Self::Dereverb => Some(FilterStage::Dereverb),
            Self::Deesser => Some(FilterStage::Deesser),
            Self::Compressor => Some(FilterStage::Compressor),
            Self::PreConversionEq => Some(FilterStage::PreConversionEq),
            Self::Voice => Some(FilterStage::Voice),
            Self::PostConversionEq => Some(FilterStage::PostConversionEq),
            Self::AutoLevel | Self::PostCompressor => Some(FilterStage::Level),
            Self::Reverb => Some(FilterStage::Reverb),
            Self::Overview | Self::Devices => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Preferences {
    pub language: Language,
    pub section: Section,
}

impl Preferences {
    pub fn system() -> Self {
        Self {
            language: sys_locale::get_locales()
                .find_map(|locale| {
                    let base = locale.split(['-', '_']).next()?.to_ascii_lowercase();
                    Language::parse(&base)
                })
                .unwrap_or(Language::En),
            section: Section::Voice,
        }
    }

    pub fn from_saved(ui: UiPreferences) -> Self {
        let mut preferences = Self::system();
        if let Some(language) = ui.language.as_deref().and_then(Language::parse) {
            preferences.language = language;
        }
        if let Some(section) = ui.section.as_deref().and_then(Section::parse) {
            preferences.section = section;
        }
        preferences
    }

    pub fn stored(&self) -> UiPreferences {
        UiPreferences {
            language: Some(self.language.code().into()),
            section: Some(self.section.id().into()),
        }
    }

    pub fn text(&self, key: &str) -> String {
        if let Some((prefix, label)) = key.split_once(" · ") {
            return format!("{prefix} · {}", self.text(label));
        }
        if self.language == Language::Ja {
            return key.into();
        }
        english_map()
            .get(key)
            .cloned()
            .unwrap_or_else(|| key.into())
    }
}

pub fn pitch_algorithm_label(
    algorithm: crate::pitch::PitchAlgorithm,
    default_tag: bool,
) -> &'static str {
    use crate::pitch::PitchAlgorithm;
    match algorithm {
        PitchAlgorithm::PhaseLocked if default_tag => "位相ロック（標準）",
        PitchAlgorithm::PhaseLocked => "位相ロック",
        PitchAlgorithm::PvsolaSync => "スペクトル位相同期",
        PitchAlgorithm::Pvsola => "PVSOLA",
        PitchAlgorithm::TdPsola => "TD-PSOLA＋フェーズボコーダー",
        PitchAlgorithm::TdPsolaResampled => "TD-PSOLA＋リサンプリング",
        PitchAlgorithm::FdPsola => "FD-PSOLA",
        PitchAlgorithm::AwSbLppsola => "AW-SB-LPPSOLA",
        PitchAlgorithm::StftAsym => "非対称STFT",
    }
}

pub fn pitch_algorithm_name_label(name: &str) -> &str {
    crate::pitch::PitchAlgorithm::parse(name)
        .map(|algorithm| pitch_algorithm_label(algorithm, false))
        .unwrap_or(name)
}

fn english_map() -> &'static BTreeMap<String, String> {
    static EN: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    EN.get_or_init(|| {
        serde_json::from_str(include_str!("locales/en.json"))
            .expect("embedded English translations")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_matches_filter_stage_order_and_mapping() {
        assert_eq!(Section::ALL[2..], Section::CHAIN);
        assert_eq!(
            Section::CHAIN.map(Section::filter_stage),
            [
                Some(FilterStage::InputEq),
                Some(FilterStage::Limiter),
                Some(FilterStage::NoiseGate),
                Some(FilterStage::Dereverb),
                Some(FilterStage::Deesser),
                Some(FilterStage::Compressor),
                Some(FilterStage::PreConversionEq),
                Some(FilterStage::Voice),
                Some(FilterStage::PostConversionEq),
                Some(FilterStage::Level),
                Some(FilterStage::Level),
                Some(FilterStage::Reverb),
            ]
        );
        assert_eq!(Section::Overview.filter_stage(), None);
        assert_eq!(Section::Devices.filter_stage(), None);
        assert!(Section::CHAIN.is_sorted());
    }

    #[test]
    fn missing_or_invalid_preferences_default_independently() {
        let defaults = Preferences::system();
        assert_eq!(Preferences::from_saved(UiPreferences::default()), defaults);
        let preferences = Preferences::from_saved(UiPreferences {
            language: Some("unknown".into()),
            section: Some("devices".into()),
        });
        assert_eq!(preferences.language, defaults.language);
        assert_eq!(preferences.section, Section::Devices);
        let preferences = Preferences::from_saved(UiPreferences {
            language: Some("ja".into()),
            section: Some("unknown".into()),
        });
        assert_eq!(preferences.language, Language::Ja);
        assert_eq!(preferences.section, defaults.section);
    }

    #[test]
    fn english_translations_cover_all_typed_ui_labels() {
        use crate::{
            backend::BackendKind,
            gui::{
                draft::{
                    DeviceSlot, EqBandField, EqKind, GateThresholdMode, NumberField, PitchUnit,
                    SelectField, ToggleField,
                },
                model::{phase_label, DeviceWarning},
            },
            pitch::PitchAlgorithm,
        };

        let en = Preferences {
            language: Language::En,
            section: Section::Voice,
        };
        let map = english_map();
        assert!(!map.is_empty());
        for (ja, translated) in map {
            assert!(!ja.is_empty());
            assert!(!translated.trim().is_empty(), "empty translation for {ja}");
            assert!(
                !translated
                    .chars()
                    .any(|c| ('\u{3040}'..='\u{30ff}').contains(&c)
                        || ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "Japanese characters remained in English translation for {ja}: {translated}"
            );
        }

        let mut keys: Vec<String> = Section::ALL.into_iter().map(|s| s.label().into()).collect();
        for phase in [
            "ready",
            "opening",
            "running",
            "stopping",
            "stopped",
            "inspected",
            "error",
        ] {
            keys.push(phase_label(phase).into());
        }
        keys.push(DeviceWarning::Unavailable.message().into());
        keys.push(DeviceWarning::Missing.message().into());
        for algorithm in PitchAlgorithm::ALL {
            for default_tag in [false, true] {
                keys.push(pitch_algorithm_label(algorithm, default_tag).into());
            }
        }
        for unit in PitchUnit::ALL {
            keys.push(unit.label().into());
        }
        for mode in GateThresholdMode::ALL {
            keys.push(mode.label().into());
        }
        for field in EqBandField::ALL {
            keys.push(field.label().into());
        }
        for slot in DeviceSlot::ALL {
            for backend in [BackendKind::Cpal, BackendKind::Asio] {
                keys.push(slot.label(backend).into());
            }
        }
        for toggle in [
            ToggleField::VoiceEnabled,
            ToggleField::PreserveFormants,
            ToggleField::RumbleFilter,
            ToggleField::PostCompressorEnabled,
            ToggleField::EqEnabled(EqKind::Input),
        ] {
            keys.push(toggle.label().into());
        }
        for select in [
            SelectField::Backend,
            SelectField::SampleRate,
            SelectField::PitchUnit,
            SelectField::MathPrecision,
            SelectField::PitchAlgorithm,
            SelectField::StftMode,
            SelectField::PsolaPitchEstimator,
            SelectField::AnalysisWindow,
            SelectField::SynthesisWindow,
            SelectField::PsolaAnalysisWindow,
            SelectField::PsolaSynthesisWindow,
            SelectField::GateThresholdMode,
        ] {
            keys.push(select.label(BackendKind::Cpal).into());
        }
        for unit in PitchUnit::ALL {
            for field in NumberField::FIXED {
                keys.push(field.label(unit));
                if let Some(help) = field.help() {
                    keys.push(help.into());
                }
                if let Some(simple) = field.simple_slider_label(&en) {
                    keys.push(simple);
                }
            }
        }
        for key in keys {
            let translated = en.text(&key);
            assert!(
                !translated
                    .chars()
                    .any(|c| ('\u{3040}'..='\u{30ff}').contains(&c)
                        || ('\u{4e00}'..='\u{9fff}').contains(&c)),
                "untranslated key: {key} -> {translated}"
            );
        }
    }
}
