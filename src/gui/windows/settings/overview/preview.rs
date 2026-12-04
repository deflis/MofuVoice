use crate::{
    audio::FilterStage,
    cli::Options,
    eq::EqSettings,
    gate::GateThreshold,
    gui::{
        plots::{self, Diagram},
        preferences::{Preferences, Section},
    },
    pitch::PitchAlgorithm,
};

#[derive(Default, Debug, PartialEq)]
pub struct Preview {
    pub graphs: Vec<Diagram>,
    pub values: Vec<String>,
}
fn num(value: f64) -> String {
    let s = format!("{value:.2}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}
fn timing(p: &Preferences, attack: f64, release: f64) -> String {
    format!(
        "{} {} ms · {} {} ms",
        p.text("アタック"),
        num(attack),
        p.text("リリース"),
        num(release)
    )
}
fn log_map(value: f64, in_min: f64, in_max: f64, out_min: f64, out_max: f64) -> f64 {
    let value = value.clamp(in_min, in_max);
    let t = (value.ln() - in_min.ln()) / (in_max.ln() - in_min.ln());
    out_min + t * (out_max - out_min)
}
pub fn enabled(stage: FilterStage, o: &Options) -> bool {
    match stage {
        FilterStage::InputEq => o.input_eq.enabled || o.rumble_filter,
        FilterStage::Limiter => o.limiter.enabled,
        FilterStage::NoiseGate => o.gate,
        FilterStage::Dereverb => o.dereverb.enabled,
        FilterStage::Deesser => o.deesser,
        FilterStage::Compressor => o.compressor.enabled,
        FilterStage::PreConversionEq => o.pre_conversion_eq.enabled,
        FilterStage::Voice => o.voice_enabled,
        FilterStage::PostConversionEq => o.eq.enabled,
        FilterStage::Level => o.level.enabled || o.level.compressor_enabled,
        FilterStage::Reverb => o.reverb.enabled,
    }
}
fn section_enabled(section: Section, o: &Options) -> bool {
    match section {
        Section::Overview | Section::Devices => true,
        Section::InputEq => o.input_eq.enabled || o.rumble_filter,
        Section::Limiter => o.limiter.enabled,
        Section::NoiseGate => o.gate,
        Section::Dereverb => o.dereverb.enabled,
        Section::Deesser => o.deesser,
        Section::Compressor => o.compressor.enabled,
        Section::PreConversionEq => o.pre_conversion_eq.enabled,
        Section::Voice => o.voice_enabled,
        Section::PostConversionEq => o.eq.enabled,
        Section::AutoLevel => o.level.enabled,
        Section::PostCompressor => o.level.compressor_enabled,
        Section::Reverb => o.reverb.enabled,
    }
}
fn transfer(
    threshold: f64,
    ratio: f64,
    soft: bool,
    peak_guard: Option<f64>,
    p: &Preferences,
    description: &str,
) -> Diagram {
    let x = |db: f64| 36. + (db + 60.) / 60. * 272.;
    let y = |db: f64| 86. - (db + 60.) / 60. * 64.;
    let mut graph = Diagram::new(
        p.text(description),
        p.text("入力 −60 → 0 dBFS"),
        p.text("出力 dBFS"),
    );
    graph.references.push(vec![(36., 86.), (308., 22.)]);
    graph.paths.push(
        (0..=120)
            .map(|i| {
                let input = -60. + i as f64 / 2.;
                let over = input - threshold;
                let reduction = if soft && (-3. ..3.).contains(&over) {
                    (1. - 1. / ratio) * (over + 3.).powi(2) / 12.
                } else {
                    (1. - 1. / ratio) * over.max(0.)
                };
                let mut output = input - reduction;
                if let Some(guard) = peak_guard {
                    output = output.min(guard);
                }
                (x(input), y(output))
            })
            .collect(),
    );
    graph.markers.push((x(threshold), y(threshold)));
    graph
}

fn eq_values(
    eq: &EqSettings,
    rumble: bool,
    sample_rate: u32,
    include_eq: bool,
    p: &Preferences,
) -> Vec<String> {
    let t = |s: &str| p.text(s);
    let mut values = Vec::new();
    if rumble {
        values.push(t("低域カット: 80 Hz HPF"));
    }
    if include_eq {
        values.push(
            eq.bands
                .iter()
                .map(|b| {
                    format!(
                        "{} Hz: {} dB / Q {}",
                        num(b.frequency),
                        num(b.gain_db),
                        num(b.q)
                    )
                })
                .collect::<Vec<_>>()
                .join(" · "),
        );
        values.push(format!(
            "{} {} dB · {} {} dB · {} Hz",
            t("出力トリム"),
            num(eq.output_db),
            t("自動ヘッドルーム"),
            num(eq.bands.iter().map(|b| b.gain_db.max(0.)).sum()),
            sample_rate
        ));
        values.push(t(
            "ブースト量に応じた自動ヘッドルームと出力トリムを含みます。",
        ));
    }
    values
}

fn build_eq(section: Section, o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let (eq, rumble) = match section {
        Section::InputEq => (&o.input_eq, o.rumble_filter),
        Section::PreConversionEq => (&o.pre_conversion_eq, false),
        Section::PostConversionEq => (&o.eq, false),
        _ => unreachable!("EQ preview is only for EQ sections"),
    };
    let preview_eq = match section {
        Section::InputEq if !eq.enabled && rumble => eq.clone(),
        Section::InputEq | Section::PreConversionEq | Section::PostConversionEq if !eq.enabled => {
            let mut preview_eq = eq.clone();
            preview_eq.enabled = true;
            preview_eq
        }
        _ => eq.clone(),
    };
    let mut graph = plots::eq_diagram(
        &preview_eq,
        o.sample_rate,
        rumble,
        t(if section == Section::InputEq {
            "有効なHPFとEQを合わせた周波数特性"
        } else {
            "EQの周波数特性"
        }),
    );
    graph.x_label = t("20 Hz → 20 kHz（対数）");
    Preview {
        graphs: vec![graph],
        values: eq_values(eq, rumble, o.sample_rate, preview_eq.enabled, p),
    }
}

fn build_noise_gate(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let attack_w = log_map(o.gate_attack_ms, 0.1, 2000., 8., 75.);
    let release_w = log_map(o.gate_release_ms, 0.1, 2000., 10., 115.);
    let open_x = 56.;
    let held_x = open_x + attack_w;
    let close_start = held_x + 34.;
    let closed_x = close_start + release_w;
    let mut graph = Diagram::new(
        t("声の始まりと終わりに対する開閉タイミングのイメージ"),
        t("時間"),
        t("開閉"),
    );
    match o.gate_threshold {
        GateThreshold::Db(db) => {
            let y = 86. - (db + 90.) / 90. * 64.;
            graph.references.push(vec![(36., y), (308., y)]);
        }
        GateThreshold::Auto => {
            graph.areas.push([36., 70., 272., 16.]);
        }
    }
    graph.paths.push(vec![
        (36., 86.),
        (open_x, 86.),
        (held_x, 24.),
        (close_start, 24.),
        (closed_x, 86.),
        (308., 86.),
    ]);
    Preview {
        graphs: vec![graph],
        values: vec![
            match o.gate_threshold {
                GateThreshold::Auto => t("しきい値: 自動（背景ノイズに追従）"),
                GateThreshold::Db(db) => format!("{}: {} dBFS", t("しきい値"), num(db)),
            },
            timing(p, o.gate_attack_ms, o.gate_release_ms),
        ],
    }
}

fn build_deesser(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.deesser_parameters;
    let x = |hz: f64| 36. + (hz / 1000.).log10() / 20f64.log10() * 272.;
    let y = |db: f64| 22. + (-db) / 12. * 64.;
    let freq = s.frequency_hz.clamp(1000., 20_000.);
    let range = s.range_db.clamp(0., 12.);
    let mut graph = Diagram::new(
        t("歯擦音帯域の減衰カーブ"),
        t("1 → 20 kHz（対数）"),
        t("0 → −12 dB"),
    );
    graph.references.push(vec![(36., y(0.)), (308., y(0.))]);
    graph
        .areas
        .push([x(freq), y(0.), 308. - x(freq), y(-range) - y(0.)]);
    graph.paths.push(
        (0..=120)
            .map(|i| {
                let hz = 1000. * 20f64.powf(i as f64 / 120.);
                let ratio = (hz / freq).log10();
                let attenuation = if hz <= freq {
                    0.
                } else {
                    -range * (1. - (-ratio * 4.).exp())
                };
                (x(hz), y(attenuation))
            })
            .collect(),
    );
    graph.markers.push((x(freq), y(0.)));
    Preview {
        graphs: vec![graph],
        values: vec![
            format!(
                "{} {} dB · {} {} Hz · {} {} dBFS",
                t("最大減衰"),
                num(s.range_db),
                t("分割周波数"),
                num(s.frequency_hz),
                t("しきい値"),
                num(s.threshold_db)
            ),
            timing(p, s.attack_ms, s.release_ms),
            t("声の変換前にサ行などの鋭い高域だけを抑えます。"),
        ],
    }
}

fn build_voice(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let x = |shift: f64| 36. + (shift + 12.) / 24. * 272.;
    let s = o.pitch;
    let zero_strength = s.algorithm == PitchAlgorithm::StftAsym && s.stft_formant_strength == 0.;
    let pitch_linked = !s.preserve_formants || zero_strength;
    let formant = if pitch_linked {
        s.semitones
    } else {
        s.formant_shift
    };
    let ms = |samples| samples as f64 * 1000. / o.sample_rate as f64;
    let active_ms = ms(s.active_latency(o.voice_enabled));
    let configured_ms = ms(s.latency());
    let delay_max = 250_f64.max((configured_ms / 50.).ceil() * 50.);
    let delay_x = |value: f64| 36. + value / delay_max * 272.;
    let mut graph = Diagram::new(
        t("元の声に対するピッチとフォルマントの移動量"),
        format!(
            "{} · {} 0 → {delay_max} ms",
            t("−12 → +12 半音"),
            t("DSP遅延")
        ),
        format!("{} / {} / {}", t("ピッチ"), t("フォルマント"), t("DSP遅延")),
    );
    graph.references.push(vec![(172., 16.), (172., 65.)]);
    graph.references.push(vec![(36., 79.), (308., 79.)]);
    graph.paths = vec![
        vec![(172., 30.), (x(s.semitones), 30.)],
        vec![(172., 54.), (x(formant), 54.)],
        vec![(36., 79.), (delay_x(active_ms), 79.)],
    ];
    graph.markers = vec![
        (x(s.semitones), 30.),
        (x(formant), 54.),
        (delay_x(active_ms), 79.),
    ];
    if active_ms != configured_ms {
        graph.markers.push((delay_x(configured_ms), 79.));
    }
    let formant_summary = format!(
        "{} {} {}",
        t("フォルマント"),
        num(s.formant_shift),
        t("半音")
    );
    let formant_summary = if pitch_linked {
        format!("{formant_summary} ({})", t("設定値・実効はピッチ連動"))
    } else {
        formant_summary
    };
    Preview {
        graphs: vec![graph],
        values: vec![
            format!(
                "{} {} {} ({}%) · {formant_summary}",
                t("ピッチ"),
                num(s.semitones),
                t("半音"),
                num(100. * 2f64.powf(s.semitones / 12.)),
            ),
            format!(
                "{}: {} · {}: {}",
                t("方式"),
                t(crate::gui::preferences::pitch_algorithm_label(
                    s.algorithm,
                    false
                )),
                t("フォルマント独立調整"),
                t(match (s.preserve_formants, zero_strength) {
                    (false, _) => "無効",
                    (true, true) => "有効（補正 0）",
                    (true, false) => "有効",
                })
            ),
            super::super::voice::latency_with_preferences(o, p),
        ],
    }
}

fn build_compressor(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.compressor;
    Preview {
        graphs: vec![transfer(
            s.threshold_db,
            s.ratio,
            false,
            None,
            p,
            "しきい値を超えた音量を抑える入出力特性（ハードニー）",
        )],
        values: vec![
            format!(
                "{} {} dBFS · {} {}:1",
                t("しきい値"),
                num(s.threshold_db),
                t("圧縮比"),
                num(s.ratio)
            ),
            timing(p, s.attack_ms, s.release_ms),
        ],
    }
}

fn build_limiter(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.limiter;
    Preview {
        graphs: vec![transfer(
            s.ceiling_db,
            f64::INFINITY,
            false,
            None,
            p,
            "設定した上限でピークを抑える入出力特性",
        )],
        values: vec![
            format!(
                "{} {} dBFS · {} {} ms",
                t("上限"),
                num(s.ceiling_db),
                t("リリース"),
                num(s.release_ms)
            ),
            t(
                "この段階までのピークを抑えます（後段のEQやリバーブで増えた音量は別途確認してください）。",
            ),
        ],
    }
}

fn build_dereverb(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.dereverb;
    let x = |time: f64| 36. + time / 2000. * 272.;
    let y = |level: f64| 86. - 64. * level;
    let mut graph = Diagram::new(t("残響減衰と低減後の曲線"), t("0 → 2000 ms"), t("残響量"));
    let decay = s.decay_ms.max(1.);
    graph.references.push(
        (0..=80)
            .map(|i| {
                let time = 2000. * i as f64 / 80.;
                let level = 10f64.powf(-3. * time / decay);
                (x(time), y(level))
            })
            .collect(),
    );
    graph.paths.push(
        (0..=80)
            .map(|i| {
                let time = 2000. * i as f64 / 80.;
                let level = 10f64.powf(-3. * time / decay) * (1. - s.amount.clamp(0., 1.));
                (x(time), y(level))
            })
            .collect(),
    );
    Preview {
        graphs: vec![graph],
        values: vec![
            format!(
                "{} {}% · {} {} ms",
                t("低減量"),
                num(s.amount * 100.),
                t("減衰時間"),
                num(s.decay_ms)
            ),
            t(
                "音の減衰部分を弱めて部屋鳴りを抑えます。強くしすぎると語尾や小声も削れることがあります。",
            ),
        ],
    }
}

fn build_auto_level(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.level;
    let x = |db: f64| 36. + (db + 90.) / 90. * 272.;
    let y = |db: f64| 86. - (db + 90.) / 90. * 64.;
    let mut graph = Diagram::new(
        t("入力レベルに対する自動音量調整の入出力特性"),
        t("入力 −90 → 0 dBFS"),
        t("出力 dBFS"),
    );
    graph.references.push(vec![(36., 86.), (308., 22.)]);
    graph
        .references
        .push(vec![(x(s.floor_db), 12.), (x(s.floor_db), 86.)]);
    graph
        .references
        .push(vec![(36., y(s.target_db)), (308., y(s.target_db))]);
    let output = |input: f64| {
        let gain = (s.target_db - input).clamp(-18., s.max_gain_db);
        (input + gain).min(-1.)
    };
    // The floor can introduce a jump. Keep its bypass and active points at the
    // same input level and include each active branch transition exactly.
    let transitions = [s.target_db - s.max_gain_db, s.target_db + 18.]
        .into_iter()
        .filter(|input| *input > s.floor_db && *input < 0.);
    let active = std::iter::once(s.floor_db)
        .chain(transitions)
        .map(|input| (x(input), y(output(input))));
    graph.markers.extend(active);
    graph.paths.push(
        [(36., 86.), (x(s.floor_db), y(s.floor_db))]
            .into_iter()
            .chain(graph.markers.iter().copied())
            .chain([(308., y(output(0.)))])
            .collect(),
    );
    Preview {
        graphs: vec![graph],
        values: vec![format!(
            "{} {} dBFS · {} {} dB · {} {} dBFS · {} {} ms",
            t("目標音量"),
            num(s.target_db),
            t("最大増幅量"),
            num(s.max_gain_db),
            t("音声検出しきい値"),
            num(s.floor_db),
            t("応答時間"),
            num(s.response_ms)
        )],
    }
}

fn build_post_compressor(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.level;
    Preview {
        graphs: vec![transfer(
            s.threshold_db,
            s.ratio,
            true,
            Some(-1.),
            p,
            "変換後コンプレッサーの入出力特性（6 dBソフトニー）",
        )],
        values: vec![
            format!(
                "{} {} dBFS · {} {}:1",
                t("圧縮しきい値"),
                num(s.threshold_db),
                t("圧縮比"),
                num(s.ratio)
            ),
            timing(p, s.attack_ms, s.release_ms),
        ],
    }
}

fn build_reverb(o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    let s = o.reverb;
    let duration = (s.pre_delay_ms + s.decay_ms).max(1.);
    let x = |time: f64| 36. + time / duration * 272.;
    let mut graph = Diagram::new(
        t("プリディレイと残響の減衰イメージ"),
        format!("0 → {} ms", num(duration)),
        t("残響量"),
    );
    graph
        .references
        .push(vec![(x(s.pre_delay_ms), 22.), (x(s.pre_delay_ms), 86.)]);
    graph.paths.push(
        (0..=80)
            .map(|i| {
                (
                    x(s.pre_delay_ms + s.decay_ms * i as f64 / 80.),
                    86. - 64. * s.mix * 10f64.powf(-3. * i as f64 / 80.),
                )
            })
            .collect(),
    );
    Preview {
        graphs: vec![graph],
        values: vec![
            format!(
                "{} {}% · {} {} ms · {} {} ms",
                t("ミックス"),
                num(s.mix * 100.),
                t("プリディレイ"),
                num(s.pre_delay_ms),
                t("減衰時間"),
                num(s.decay_ms)
            ),
            t("音声に空間の響きを加えます（停止時に残響はリセットされます）。"),
        ],
    }
}

fn content_for_section(section: Section, o: &Options, p: &Preferences) -> Preview {
    match section {
        Section::Overview | Section::Devices => Preview::default(),
        Section::InputEq | Section::PreConversionEq | Section::PostConversionEq => {
            build_eq(section, o, p)
        }
        Section::NoiseGate => build_noise_gate(o, p),
        Section::Deesser => build_deesser(o, p),
        Section::Voice => build_voice(o, p),
        Section::Compressor => build_compressor(o, p),
        Section::Limiter => build_limiter(o, p),
        Section::Dereverb => build_dereverb(o, p),
        Section::AutoLevel => build_auto_level(o, p),
        Section::PostCompressor => build_post_compressor(o, p),
        Section::Reverb => build_reverb(o, p),
    }
}

fn with_dimmed(mut preview: Preview, dimmed: bool) -> Preview {
    if dimmed {
        for graph in &mut preview.graphs {
            graph.dimmed = true;
        }
    }
    preview
}

/// Section-scoped preview used by the settings chrome. Disabled stages still
/// show configured curves, marked dimmed except for Input EQ HPF-only mode.
pub(in crate::gui::windows::settings) fn build_section(
    section: Section,
    o: &Options,
    p: &Preferences,
) -> Preview {
    match section {
        Section::Overview | Section::Devices => Preview::default(),
        section => {
            let dimmed = match section {
                Section::InputEq if !o.input_eq.enabled && o.rumble_filter => false,
                _ => !section_enabled(section, o),
            };
            with_dimmed(content_for_section(section, o, p), dimmed)
        }
    }
}

/// Previews are configured responses or explicitly labelled schematics, never live DSP measurements.
pub fn build(stage: FilterStage, o: &Options, p: &Preferences) -> Preview {
    let t = |s: &str| p.text(s);
    if !enabled(stage, o) {
        return Preview::default();
    }
    match stage {
        FilterStage::Level => {
            let s = o.level;
            let mut out = Preview::default();
            if s.enabled {
                let auto = build_auto_level(o, p);
                out.graphs.extend(auto.graphs);
                out.values.extend(auto.values);
            }
            if s.compressor_enabled {
                let compressor = build_post_compressor(o, p);
                out.graphs.extend(compressor.graphs);
                out.values.extend(compressor.values);
            }
            out.values.push(t(
                "各グラフは処理を個別に示し、−1 dBFS のピークガードを含みます。",
            ));
            out
        }
        FilterStage::InputEq => build_eq(Section::InputEq, o, p),
        FilterStage::PreConversionEq => build_eq(Section::PreConversionEq, o, p),
        FilterStage::PostConversionEq => build_eq(Section::PostConversionEq, o, p),
        FilterStage::NoiseGate => build_noise_gate(o, p),
        FilterStage::Deesser => build_deesser(o, p),
        FilterStage::Voice => build_voice(o, p),
        FilterStage::Compressor => build_compressor(o, p),
        FilterStage::Limiter => build_limiter(o, p),
        FilterStage::Dereverb => build_dereverb(o, p),
        FilterStage::Reverb => build_reverb(o, p),
    }
}

#[cfg(test)]
mod tests;
