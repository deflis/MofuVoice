use super::*;
use crate::gui::preferences::{Language, Section};

fn preferences() -> Preferences {
    Preferences {
        language: Language::En,
        section: Section::Overview,
    }
}
fn enabled_options() -> Options {
    let mut o = Options::default();
    o.input_eq.enabled = true;
    o.pre_conversion_eq.enabled = true;
    o.eq.enabled = true;
    o.limiter.enabled = true;
    o.gate = true;
    o.dereverb.enabled = true;
    o.deesser = true;
    o.compressor.enabled = true;
    o.level.enabled = true;
    o.level.compressor_enabled = true;
    o.reverb.enabled = true;
    o
}

fn assert_finite_graphs(preview: &Preview, label: &str) {
    assert!(!preview.graphs.is_empty(), "{label}");
    assert!(!preview.values.is_empty(), "{label}");
    for graph in &preview.graphs {
        assert!(!graph.description.is_empty(), "{label}");
        for (x, y) in graph.paths.iter().flatten() {
            assert!(x.is_finite() && y.is_finite(), "{label}");
        }
        for (x, y) in graph.references.iter().flatten() {
            assert!(x.is_finite() && y.is_finite(), "{label}");
        }
        for (x, y) in &graph.markers {
            assert!(x.is_finite() && y.is_finite(), "{label}");
        }
    }
}

#[test]
fn every_enabled_stage_has_a_diagram_and_configured_values() {
    let o = enabled_options();
    for stage in crate::audio::FILTER_STAGES {
        let preview = build(stage, &o, &preferences());
        assert_finite_graphs(&preview, stage.id());
    }
    let disabled = Options {
        voice_enabled: false,
        ..Options::default()
    };
    for stage in crate::audio::FILTER_STAGES {
        assert_eq!(build(stage, &disabled, &preferences()), Preview::default());
    }
}

#[test]
fn build_section_covers_chain_enabled_and_disabled() {
    let enabled = enabled_options();
    let disabled = Options {
        voice_enabled: false,
        ..Options::default()
    };
    for section in Section::CHAIN {
        let on = build_section(section, &enabled, &preferences());
        assert_finite_graphs(&on, section.id());
        assert!(
            on.graphs.iter().all(|graph| !graph.dimmed),
            "{} should be bright when enabled",
            section.id()
        );

        let off = build_section(section, &disabled, &preferences());
        assert_finite_graphs(&off, section.id());
        assert!(
            off.graphs.iter().all(|graph| graph.dimmed),
            "{} should be dimmed when disabled",
            section.id()
        );
    }
}

#[test]
fn input_eq_rumble_only_stays_bright() {
    let mut o = Options::default();
    o.input_eq.enabled = false;
    o.rumble_filter = true;
    let preview = build_section(Section::InputEq, &o, &preferences());
    assert_finite_graphs(&preview, "inputEq rumble-only");
    assert!(preview.graphs.iter().all(|graph| !graph.dimmed));
}

#[test]
fn edits_change_the_corresponding_diagram_and_summary() {
    type Edit = fn(&mut Options);
    let cases: [(FilterStage, Edit); 8] = [
        (FilterStage::NoiseGate, |o| o.gate_attack_ms = 70.),
        (FilterStage::Deesser, |o| {
            o.deesser_parameters.frequency_hz = 8000.
        }),
        (FilterStage::Voice, |o| o.pitch.semitones = 7.),
        (FilterStage::Compressor, |o| o.compressor.ratio = 8.),
        (FilterStage::Limiter, |o| o.limiter.ceiling_db = -9.),
        (FilterStage::Dereverb, |o| o.dereverb.amount = 0.9),
        (FilterStage::Level, |o| o.level.threshold_db = -24.),
        (FilterStage::Reverb, |o| o.reverb.decay_ms = 6000.),
    ];
    for (stage, edit) in cases {
        let mut o = enabled_options();
        let before = build(stage, &o, &preferences());
        edit(&mut o);
        let after = build(stage, &o, &preferences());
        assert_ne!(before.graphs, after.graphs, "{}", stage.id());
        assert_ne!(before.values, after.values, "{}", stage.id());
    }
}

#[test]
fn section_parameter_edits_change_graphs() {
    type Edit = fn(&mut Options);
    let cases: [(Section, Edit); 10] = [
        (Section::Deesser, |o| o.deesser_parameters.range_db = 9.),
        (Section::NoiseGate, |o| {
            o.gate_threshold = GateThreshold::Db(-40.)
        }),
        (Section::NoiseGate, |o| o.gate_attack_ms = 40.),
        (Section::NoiseGate, |o| o.gate_release_ms = 400.),
        (Section::Dereverb, |o| o.dereverb.amount = 0.85),
        (Section::Dereverb, |o| o.dereverb.decay_ms = 900.),
        (Section::AutoLevel, |o| o.level.target_db = -16.),
        (Section::AutoLevel, |o| o.level.max_gain_db = 18.),
        (Section::AutoLevel, |o| o.level.floor_db = -55.),
        (Section::PostCompressor, |o| o.level.threshold_db = -18.),
    ];
    for (section, edit) in cases {
        let mut o = enabled_options();
        let before = build_section(section, &o, &preferences());
        edit(&mut o);
        let after = build_section(section, &o, &preferences());
        assert_ne!(
            before.graphs,
            after.graphs,
            "{} graph should change",
            section.id()
        );
    }
}

#[test]
fn compressor_and_limiter_previews_match_configured_static_responses() {
    let p = preferences();
    let hard = transfer(-12., 3., false, None, &p, "hard");
    let soft = transfer(-12., 3., true, None, &p, "soft");
    let output = |point: (f64, f64)| (86. - point.1) / 64. * 60. - 60.;
    assert!((output(hard.paths[0][120]) + 8.).abs() < 1e-10);
    assert!((output(soft.paths[0][96]) + 12.5).abs() < 1e-10);
    let limiter = transfer(-3., f64::INFINITY, false, None, &p, "limit");
    assert!((output(limiter.paths[0][120]) + 3.).abs() < 1e-10);
    assert_eq!(
        hard.markers,
        vec![(36. + (-12. + 60.) / 60. * 272., output_y(-12.))]
    );
    let unguarded = transfer(0., 2., false, None, &p, "unguarded");
    assert!(output(unguarded.paths[0][120]).abs() < 1e-10);
    let guarded = transfer(0., 2., false, Some(-1.), &p, "guard");
    assert!((output(guarded.paths[0][120]) + 1.).abs() < 1e-10);
}

fn output_y(db: f64) -> f64 {
    86. - (db + 60.) / 60. * 64.
}

#[test]
fn automatic_level_and_post_compressor_are_independent() {
    let mut o = enabled_options();
    o.level.compressor_enabled = false;
    let auto = build(FilterStage::Level, &o, &preferences());
    assert_eq!(auto.graphs.len(), 1);
    assert!(auto.values.iter().any(|s| s.contains("-20")));
    assert!(auto.values.iter().any(|s| s.contains("peak guard")));
    o.level.enabled = false;
    o.level.compressor_enabled = true;
    let compressor = build(FilterStage::Level, &o, &preferences());
    assert_eq!(compressor.graphs.len(), 1);
    assert!(!compressor.values.iter().any(|s| s.contains("-20")));
    assert!(compressor.values.iter().any(|s| s.contains("peak guard")));
    o.level.enabled = true;
    let both = build(FilterStage::Level, &o, &preferences());
    assert_eq!(both.graphs.len(), 2);
    assert_eq!(
        both.values
            .iter()
            .filter(|s| s.contains("peak guard"))
            .count(),
        1
    );
}

#[test]
fn restored_previews_have_english_labels_and_explanations() {
    let o = enabled_options();
    for stage in crate::audio::FILTER_STAGES {
        let preview = build(stage, &o, &preferences());
        assert_english_preview(preview, stage.id());
    }
    for section in Section::CHAIN {
        let preview = build_section(section, &o, &preferences());
        assert_english_preview(preview, section.id());
    }
}

fn assert_english_preview(preview: Preview, label: &str) {
    let mut text = preview.values;
    for graph in preview.graphs {
        text.extend([graph.description, graph.x_label, graph.y_label]);
    }
    for value in text {
        assert!(
            !value.chars().any(|c| ('\u{3040}'..='\u{30ff}').contains(&c)
                || ('\u{4e00}'..='\u{9fff}').contains(&c)),
            "{label}: {value}"
        );
        assert!(!value.contains("  "), "{label}: {value}");
    }
}

#[test]
fn gate_attack_and_release_change_over_the_full_range() {
    let mut o = enabled_options();
    for [low, high] in [[0.1, 0.2], [0.2, 0.8], [100., 1500.], [1000., 2000.]] {
        o.gate_attack_ms = low;
        o.gate_release_ms = low;
        let low = build_noise_gate(&o, &preferences());
        o.gate_attack_ms = high;
        let slow_attack = build_noise_gate(&o, &preferences());
        o.gate_release_ms = high;
        let slow_both = build_noise_gate(&o, &preferences());
        let low = &low.graphs[0].paths[0];
        let attack = &slow_attack.graphs[0].paths[0];
        let both = &slow_both.graphs[0].paths[0];
        assert!(low[2].0 < attack[2].0);
        assert_eq!(attack[3], both[3]);
        assert!(attack[4].0 < both[4].0 && both[4].0 < both[5].0);
    }
}

#[test]
fn auto_level_curve_shows_attenuation_and_exact_gain_transitions() {
    let mut o = enabled_options();
    o.level.target_db = -20.;
    let chart = build_auto_level(&o, &preferences());
    let graph = &chart.graphs[0];
    let x = |db: f64| 36. + (db + 90.) / 90. * 272.;
    let db = |y: f64| (86. - y) / 64. * 90. - 90.;
    let output = |input: f64| {
        let input = x(input);
        let edge = graph.paths[0]
            .windows(2)
            .find(|pair| pair[0].0 < input && input <= pair[1].0)
            .unwrap();
        let [(x0, y0), (x1, y1)] = [edge[0], edge[1]];
        db(y0 + (y1 - y0) * (input - x0) / (x1 - x0))
    };
    assert!((output(-10.) + 20.).abs() < 1e-9);
    assert!((output(-1.) + 19.).abs() < 1e-9);
    for (&(mx, my), (input, expected)) in graph.markers.iter().zip([
        (o.level.floor_db, o.level.floor_db + o.level.max_gain_db),
        (-29., -20.),
        (-2., -20.),
    ]) {
        assert_eq!(mx, x(input));
        assert!((db(my) - expected).abs() < 1e-9);
        assert!(graph.paths[0].contains(&(mx, my)));
    }
    assert_eq!(graph.markers.len(), 3);
}

#[test]
fn voice_preview_links_formants_to_pitch_when_correction_is_disabled() {
    let mut o = enabled_options();
    o.pitch.algorithm = PitchAlgorithm::StftAsym;
    o.pitch.semitones = 6.;
    o.pitch.formant_shift = -3.;
    let corrected = build_voice(&o, &preferences());
    assert_ne!(
        corrected.graphs[0].markers[0].0,
        corrected.graphs[0].markers[1].0
    );
    o.pitch.stft_formant_strength = 0.;
    let bypass = build_voice(&o, &preferences());
    assert_eq!(bypass.graphs[0].markers[0].0, bypass.graphs[0].markers[1].0);
    assert!(bypass.values[0].contains("Formant -3"));
    assert!(bypass.values[0].contains("actual formant follows pitch"));
    assert!(bypass.values[1].contains("Enabled (0 strength)"));
    assert_english_preview(bypass, "STFT without formant correction");
    o.pitch.stft_formant_strength = 1.;
    o.pitch.preserve_formants = false;
    let bypass = build_voice(&o, &preferences());
    assert_eq!(bypass.graphs[0].markers[0].0, bypass.graphs[0].markers[1].0);
}

#[test]
fn voice_delay_trace_updates_with_algorithm_and_windows_even_in_neutral_bypass() {
    let mut o = enabled_options();
    o.pitch.algorithm = PitchAlgorithm::PhaseLocked;
    o.pitch.windows.synthesis = 256;
    let short = build_voice(&o, &preferences());
    assert_eq!(short.graphs[0].paths[2][1].0, 36.);
    assert!(short.graphs[0].markers[3].0 > 36.);

    o.pitch.windows.synthesis = 1024;
    let long = build_voice(&o, &preferences());
    assert!(long.graphs[0].markers[3].0 > short.graphs[0].markers[3].0);
    assert_ne!(short.graphs, long.graphs);

    o.pitch.semitones = 3.;
    let wet = build_voice(&o, &preferences());
    assert_eq!(wet.graphs[0].paths[2][1].0, long.graphs[0].markers[3].0);
    o.pitch.algorithm = PitchAlgorithm::StftAsym;
    let stft = build_voice(&o, &preferences());
    assert_ne!(wet.graphs[0].paths[2], stft.graphs[0].paths[2]);
    assert_ne!(wet.graphs, stft.graphs);
}

#[test]
fn disabled_voice_preview_keeps_showing_configured_delay_changes() {
    let mut o = enabled_options();
    o.voice_enabled = false;
    o.pitch.algorithm = PitchAlgorithm::PhaseLocked;
    o.pitch.windows.synthesis = 256;
    let preview = |options: &Options| build_section(Section::Voice, options, &preferences());
    let short = preview(&o);

    o.pitch.windows.synthesis = 1024;
    let long = preview(&o);

    o.pitch.algorithm = PitchAlgorithm::StftAsym;
    let stft = preview(&o);

    for p in [&short, &long, &stft] {
        let graph = &p.graphs[0];
        assert!(graph.dimmed);
        assert_eq!(graph.paths[2][1], graph.markers[2]);
        assert_eq!(graph.markers[2].0, 36.);
        assert!(graph.markers[3].0 > 36.);
        assert!(p.values[2].contains("0.00 ms (when active"));
    }
    assert!(short.graphs[0].markers[3].0 < long.graphs[0].markers[3].0);
    assert_ne!(long.graphs[0].markers[3], stft.graphs[0].markers[3]);
    assert!(stft.values[2].contains("10.67 ms"));
}
