use crate::{cli::Options, gui::preferences::Preferences, pitch::PitchAlgorithm};

pub(super) fn display_percent(text: &str) -> String {
    match text.parse::<f64>().ok().filter(|n| n.is_finite()) {
        Some(value) => format!("{value:.4}")
            .trim_end_matches('0')
            .trim_end_matches('.')
            .into(),
        None => text.into(),
    }
}

pub(super) fn uses_vocoder(algorithm: PitchAlgorithm, formant: Option<f64>) -> bool {
    matches!(
        algorithm,
        PitchAlgorithm::PhaseLocked | PitchAlgorithm::PvsolaSync
    ) || (matches!(algorithm, PitchAlgorithm::TdPsola | PitchAlgorithm::FdPsola)
        && formant.is_some_and(|shift| shift != 0.))
}

pub(super) fn uses_psola(algorithm: PitchAlgorithm) -> bool {
    matches!(
        algorithm,
        PitchAlgorithm::TdPsola | PitchAlgorithm::TdPsolaResampled | PitchAlgorithm::FdPsola
    )
}

pub(super) fn latency_with_preferences(options: &Options, preferences: &Preferences) -> String {
    let text = |key: &str| preferences.text(key);
    let configured = options.pitch.latency();
    let active = options.pitch.active_latency(options.voice_enabled);
    let ms = |samples: usize| samples as f64 * 1000. / options.sample_rate as f64;
    let note = text("バッファ・機器の遅延は別");
    // Show the configured conversion delay when the wet path is bypassed.
    if active != configured {
        format!(
            "{}: {:.2} ms ({} {:.2} ms · {note})",
            text("DSP遅延"),
            ms(active),
            text("変換時"),
            ms(configured),
        )
    } else {
        format!("{}: {:.2} ms ({note})", text("DSP遅延"), ms(active))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{gui::preferences::Language, pitch::PitchSettings};

    const JA: Preferences = Preferences {
        language: Language::Ja,
        section: crate::gui::preferences::Section::Voice,
    };

    fn options(semitones: f64, formant_shift: f64, algorithm: PitchAlgorithm) -> Options {
        Options {
            voice_enabled: true,
            sample_rate: 48_000,
            pitch: PitchSettings {
                semitones,
                formant_shift,
                algorithm,
                ..PitchSettings::default()
            },
            ..Options::default()
        }
    }

    #[test]
    fn latency_lists_configured_delay_while_pitch_and_formant_are_neutral() {
        let bypass = options(0., 0., PitchAlgorithm::PhaseLocked);
        let configured_ms = bypass.pitch.latency() as f64 * 1000. / bypass.sample_rate as f64;
        assert!(configured_ms > 0.);
        let text = latency_with_preferences(&bypass, &JA);
        assert!(text.contains("0.00 ms (変換時"));
        assert!(text.contains(&format!("{configured_ms:.2} ms · ")));

        let active = options(7., 0., PitchAlgorithm::PhaseLocked);
        let active_text = latency_with_preferences(&active, &JA);
        assert!(!active_text.contains("変換時"));
        assert!(active_text.starts_with(&format!("DSP遅延: {configured_ms:.2} ms ")));
    }

    #[test]
    fn asymmetric_stft_reports_its_fixed_delay() {
        let mut active = options(0., 0., PitchAlgorithm::StftAsym);
        active.pitch.windows.synthesis = 1024;
        assert!(latency_with_preferences(&active, &JA).starts_with("DSP遅延: 10.67 ms "));
    }
}
