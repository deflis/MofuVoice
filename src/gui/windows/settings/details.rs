use super::presentation::FieldStyle;
use super::*;
use gpui_kit::base::TestSupportExt as _;

impl SettingsView {
    pub(super) fn toggle_details(
        &mut self,
        section: Section,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if section == Section::Devices {
            if self.model.update(cx, |m, _| m.device_operation_locked()) {
                return;
            }
        } else if self.model.read(cx).dsp_locked() {
            return;
        }
        if self.expanded_details.remove(&section) {
            window.refresh();
            cx.notify();
            return;
        }
        if !self.draft.section_enabled(section) {
            return;
        }
        self.expanded_details.insert(section);
        let mode_changed = if let Some(kind) = EqKind::from_section(section) {
            let eq = self.draft.eq_mut(kind);
            if eq.mode != UiMode::Pro {
                eq.mode = UiMode::Pro;
                true
            } else {
                false
            }
        } else if section == Section::Deesser && self.draft.deesser_mode != UiMode::Pro {
            self.draft.deesser_mode = UiMode::Pro;
            true
        } else {
            false
        };
        if mode_changed {
            self.discard_target = CloseTarget::None;
            self.notice.clear();
            self.notify_host(cx);
        }
        window.refresh();
        cx.notify();
    }

    pub(super) fn render_details(
        &self,
        section: Section,
        owner: Entity<Self>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let p = crate::gui::theme::palette(cx);
        let mut body = div()
            .id("details-content")
            .border_1()
            .bg(p.surface)
            .border_color(p.border)
            .rounded_md()
            .p_3()
            .flex()
            .flex_col()
            .gap_3();
        let model = self.model.read(cx);
        match section {
            Section::Devices => {
                body = body
                    .child(self.render_select(SelectField::Backend, cx))
                    .child(self.render_number(NumberField::Frames, FieldStyle::Number, window, cx));
            }
            Section::Voice => {
                let algorithm = self.draft.pitch_algorithm;
                let vocoder = voice::uses_vocoder(algorithm, self.draft.formant_shift.parse().ok());
                let psola = voice::uses_psola(algorithm);
                if algorithm != PitchAlgorithm::StftAsym {
                    body = body.child(self.render_select(SelectField::MathPrecision, cx));
                }
                body = body.child(self.render_select(SelectField::PitchAlgorithm, cx));
                if vocoder {
                    body = body
                        .child(self.render_select(SelectField::AnalysisWindow, cx))
                        .child(self.render_select(SelectField::SynthesisWindow, cx));
                }
                if psola {
                    body = body
                        .child(self.render_select(SelectField::PsolaPitchEstimator, cx))
                        .child(self.render_select(SelectField::PsolaAnalysisWindow, cx))
                        .child(self.render_select(SelectField::PsolaSynthesisWindow, cx));
                }
                if vocoder {
                    body = body.child(self.reset_button(
                        ResetTarget::VoiceWindows,
                        "ウィンドウ長を既定値に戻す",
                        owner.clone(),
                        cx,
                    ));
                }
                if psola {
                    body = body.child(self.reset_button(
                        ResetTarget::PsolaWindows,
                        "PSOLAのウィンドウ長を既定値に戻す",
                        owner.clone(),
                        cx,
                    ));
                }
                if matches!(
                    algorithm,
                    PitchAlgorithm::Pvsola | PitchAlgorithm::AwSbLppsola
                ) {
                    body = body.child(model.text("この変換方式ではウィンドウ長は固定です。"));
                } else if algorithm == PitchAlgorithm::StftAsym {
                    body = body
                        .child(self.render_select(SelectField::StftMode, cx))
                        .child(self.render_number(
                            NumberField::StftFormantStrength,
                            FieldStyle::Number,
                            window,
                            cx,
                        ))
                        .child(model.text(
                            "サンプルレート 48000 Hz 専用です（合成窓 512サンプル・ホップ 128サンプル固定）。設定変更の反映には音声の停止が必要です。",
                        ));
                }
            }
            Section::Deesser => {
                body = body
                    .child(model.text(
                        "サ行などの鋭い高域を検出し、その帯域だけを動的に抑えます（圧縮比 4:1・追加遅延なし）。",
                    ))
                    .child(self.number_grid(
                        &[
                            NumberField::DeesserFrequencyHz,
                            NumberField::DeesserThresholdDb,
                            NumberField::DeesserRangeDb,
                            NumberField::DeesserAttackMs,
                            NumberField::DeesserReleaseMs,
                        ],
                        window,
                        cx,
                    ))
                    .child(self.reset_button(
                        ResetTarget::Deesser,
                        "ディエッサーを標準に戻す",
                        owner,
                        cx,
                    ));
            }
            Section::InputEq | Section::PreConversionEq | Section::PostConversionEq => {
                let kind = EqKind::from_section(section).expect("EQ section");
                let eq = self.draft.eq(kind);
                body = body.child(model.text(
                    "ピーキングEQです。Q値が小さいほど広い帯域に、大きいほど狭い帯域に効きます。",
                ));
                for index in 0..eq.bands.len() {
                    let fields = div().flex().gap_2().children(EqBandField::ALL.map(|field| {
                        div().flex_1().min_w_0().child(self.render_number(
                            NumberField::EqBand(kind, index, field),
                            FieldStyle::Number,
                            window,
                            cx,
                        ))
                    }));
                    body = body.child(
                        div()
                            .border_1()
                            .border_color(p.border)
                            .rounded_md()
                            .p_2()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(format!("{} {}", model.text("バンド"), index + 1))
                            .child(fields),
                    );
                }
                body = body.child(self.render_number(
                    NumberField::EqOutputDb(kind),
                    FieldStyle::Number,
                    window,
                    cx,
                ));
                let gains = eq
                    .bands
                    .iter()
                    .map(|band| band.gain_db.parse::<f64>())
                    .collect::<Result<Vec<_>, _>>();
                if let Ok(gains) = gains {
                    let headroom: f64 = gains.iter().map(|v| v.max(0.)).sum();
                    body = body.child(format!(
                        "{}: {:.1} dB",
                        model.text("クリップ防止の自動減衰"),
                        -headroom
                    ));
                }
                body = body.child(self.reset_button(
                    ResetTarget::Eq(kind),
                    "ゲインと出力トリムを0に戻す",
                    owner.clone(),
                    cx,
                ));
                let count = eq.bands.len();
                let locked = model.dsp_locked();
                let add_owner = owner.clone();
                let remove_owner = owner;
                body = body.child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            Button::new("add-band")
                                .label(model.text("バンドを追加"))
                                .disabled(locked || count >= crate::eq::MAX_BANDS)
                                .on_click(move |_, w, cx| {
                                    add_owner.update(cx, |v, cx| v.band_count(kind, true, w, cx))
                                }),
                        )
                        .child(
                            Button::new("remove-band")
                                .label(model.text("末尾のバンドを削除"))
                                .disabled(locked || count <= 1)
                                .on_click(move |_, w, cx| {
                                    remove_owner
                                        .update(cx, |v, cx| v.band_count(kind, false, w, cx))
                                }),
                        ),
                );
            }
            _ => unreachable!("this section has no inline details"),
        }
        body.test_support().into_any_element()
    }

    pub(super) fn reset_button(
        &self,
        target: ResetTarget,
        label: &str,
        owner: Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        Button::new(SharedString::from(format!("reset:{}", target.id())))
            .label(self.model.read(cx).text(label))
            .disabled(
                self.model.read(cx).dsp_locked() || !self.draft.section_enabled(target.section()),
            )
            .on_click(move |_, w, cx| owner.update(cx, |v, cx| v.reset(target, w, cx)))
            .into_any_element()
    }

    pub(super) fn reset(&mut self, target: ResetTarget, w: &mut Window, cx: &mut Context<Self>) {
        if self.model.read(cx).dsp_locked() {
            return;
        }
        let defaults = Options::default();
        match target {
            ResetTarget::Voice => {
                match self.draft.pitch_unit {
                    PitchUnit::Percent => {
                        self.draft.pitch = "100".into();
                        self.draft.pitch_exact_semitones = Some(0.0);
                    }
                    PitchUnit::Semitones => {
                        self.draft.pitch = "0".into();
                        self.draft.pitch_exact_semitones = None;
                    }
                }
                self.sync_number_widgets(NumberField::Pitch, w, cx);
                self.draft
                    .set_number_text(NumberField::FormantShift, "0".into());
                self.sync_number_widgets(NumberField::FormantShift, w, cx);
            }
            ResetTarget::VoiceWindows => {
                self.draft.analysis_window = defaults.pitch.windows.analysis;
                self.draft.synthesis_window = defaults.pitch.windows.synthesis;
            }
            ResetTarget::PsolaWindows => {
                self.draft.psola_analysis_window = defaults.pitch.psola_windows.analysis;
                self.draft.psola_synthesis_window = defaults.pitch.psola_windows.synthesis;
            }
            ResetTarget::Deesser => {
                let d = defaults.deesser_parameters;
                for (field, value) in [
                    (NumberField::DeesserFrequencyHz, d.frequency_hz),
                    (NumberField::DeesserThresholdDb, d.threshold_db),
                    (NumberField::DeesserRangeDb, d.range_db),
                    (NumberField::DeesserAttackMs, d.attack_ms),
                    (NumberField::DeesserReleaseMs, d.release_ms),
                ] {
                    self.draft.set_number_text(field, value.to_string());
                    self.sync_number_widgets(field, w, cx);
                }
            }
            ResetTarget::AutoLevel => {
                let l = defaults.level;
                for (field, value) in [
                    (NumberField::LevelTargetDb, l.target_db),
                    (NumberField::LevelMaxGainDb, l.max_gain_db),
                    (NumberField::LevelFloorDb, l.floor_db),
                    (NumberField::LevelResponseMs, l.response_ms),
                ] {
                    self.draft.set_number_text(field, value.to_string());
                    self.sync_number_widgets(field, w, cx);
                }
            }
            ResetTarget::PostCompressor => {
                let l = defaults.level;
                for (field, value) in [
                    (NumberField::PostCompressorThresholdDb, l.threshold_db),
                    (NumberField::PostCompressorRatio, l.ratio),
                    (NumberField::PostCompressorAttackMs, l.attack_ms),
                    (NumberField::PostCompressorReleaseMs, l.release_ms),
                ] {
                    self.draft.set_number_text(field, value.to_string());
                    self.sync_number_widgets(field, w, cx);
                }
            }
            ResetTarget::Eq(kind) => {
                let band_count = self.draft.eq(kind).bands.len();
                for index in 0..band_count {
                    let field = NumberField::EqBand(kind, index, EqBandField::GainDb);
                    self.draft.set_number_text(field, "0".into());
                    self.sync_number_widgets(field, w, cx);
                }
                let output = NumberField::EqOutputDb(kind);
                self.draft.set_number_text(output, "0".into());
                self.sync_number_widgets(output, w, cx);
            }
        }
        self.refresh_choices(w, cx);
        self.error = None;
        self.notice.clear();
        self.discard_target = CloseTarget::None;
        w.refresh();
        self.notify_host(cx);
        cx.notify();
    }
}
