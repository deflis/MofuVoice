use super::*;
use gpui_kit::base::TestSupportExt as _;
use overview::preview::{self, Preview};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum FieldStyle {
    Number,
    VoiceSlider,
    SimpleSlider,
}

impl SettingsView {
    pub(super) fn render_toggle(
        &self,
        field: ToggleField,
        show_label: bool,
        owner: Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        let model = self.model(cx);
        let t = |s: &str| model.text(s);
        let value = self.draft(cx).toggle(field);
        let disabled = !self.editable_toggle(field, cx);
        div()
            .id(SharedString::from(format!("field:{}", field.id())))
            .flex()
            .flex_col()
            .gap_2()
            .when(show_label, |row| row.child(t(field.label())))
            .child(
                Button::new(SharedString::from(format!("toggle:{}", field.id())))
                    .label(t(if value { "有効" } else { "無効" }))
                    .selected(value)
                    .disabled(disabled)
                    .on_click(move |_, w, cx| {
                        owner.update(cx, |v, cx| v.set_toggle(field, !value, w, cx))
                    }),
            )
            .test_support()
            .into_any_element()
    }

    pub(super) fn render_select(&self, field: SelectField, cx: &App) -> AnyElement {
        let model = self.model(cx);
        let t = |s: &str| model.text(s);
        let disabled = !self.editable_select(field, cx);
        let bg = crate::gui::theme::palette(cx).raised;
        let label = field.label(self.resolved_backend(cx));
        let control: AnyElement = match field {
            SelectField::Backend => Select::new(&self.selects.backend)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::Device(slot) => Select::new(&self.selects.device(slot).state)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::SampleRate => Select::new(&self.selects.sample_rate)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::PitchUnit => Select::new(&self.selects.pitch_unit)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::MathPrecision => Select::new(&self.selects.math_precision)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::PitchAlgorithm => Select::new(&self.selects.pitch_algorithm)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::StftMode => Select::new(&self.selects.stft_mode)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::PsolaPitchEstimator => Select::new(&self.selects.psola_pitch_estimator)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::AnalysisWindow => Select::new(&self.selects.analysis_window)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::SynthesisWindow => Select::new(&self.selects.synthesis_window)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::PsolaAnalysisWindow => Select::new(&self.selects.psola_analysis_window)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::PsolaSynthesisWindow => Select::new(&self.selects.psola_synthesis_window)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
            SelectField::GateThresholdMode => Select::new(&self.selects.gate_threshold_mode)
                .bg(bg)
                .disabled(disabled)
                .into_any_element(),
        };
        div()
            .id(SharedString::from(format!("field:{}", field.id())))
            .flex()
            .flex_col()
            .gap_2()
            .child(t(label))
            .child(control)
            .test_support()
            .into_any_element()
    }

    pub(super) fn render_number(
        &self,
        field: NumberField,
        style: FieldStyle,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let control = self
            .numbers
            .get(&field)
            .expect("number settings control exists");
        let model = self.model(cx);
        let t = |s: &str| model.text(s);
        let disabled = !self.editable_number(field, cx);
        let value = self.draft(cx).number_text(field);
        let label = if style == FieldStyle::SimpleSlider {
            field
                .simple_slider_label(&model.preferences)
                .unwrap_or_else(|| field.label(self.draft(cx).pitch_unit))
        } else {
            field.label(self.draft(cx).pitch_unit)
        };
        let visible_label = match (style, field) {
            (FieldStyle::Number, NumberField::EqBand(_, _, band_field)) => t(band_field.label()),
            _ => t(&label),
        };
        let field_id = field.id();
        let mut row = div()
            .id(SharedString::from(if style == FieldStyle::SimpleSlider {
                format!("simple-field:{field_id}")
            } else {
                format!("field:{field_id}")
            }))
            .flex()
            .flex_col()
            .gap_2()
            .child(visible_label);
        if style != FieldStyle::Number {
            let spec = numbers::slider(field, self.draft(cx).pitch_unit).expect("slider field");
            let valid = spec.valid(value);
            let slider = control.slider.as_ref().expect("retained slider");
            let accessible_label = t(&label);
            let blocked = disabled || !valid;
            let slider_el = if style == FieldStyle::SimpleSlider {
                let focus = control
                    .slider_focus
                    .as_ref()
                    .expect("simple slider focus handle");
                let focused = focus.is_focused(window);
                let state = slider.clone();
                let ring = crate::gui::theme::palette(cx).accent;
                // FocusHandle defaults to tab_stop=false; div.tab_index is ignored when
                // track_focus is set, so configure tab order on the handle itself.
                let mut slider_el = div()
                    .id(SharedString::from(format!("slider:{field_id}")))
                    .flex_1()
                    .h(px(28.))
                    .border_1()
                    .border_color(rgba(0x0000_0000))
                    .focus(move |style| style.border_color(ring));
                if !blocked {
                    let handle = focus.clone().tab_index(0).tab_stop(true);
                    let click_focus = handle.clone();
                    // Capture phase: SliderThumb stops bubbling mouse-down, so focus
                    // must be taken before the thumb owns the press.
                    slider_el = slider_el.track_focus(&handle).capture_any_mouse_down(
                        move |event, window, cx| {
                            if event.button == MouseButton::Left {
                                click_focus.focus(window, cx);
                            }
                        },
                    );
                } else {
                    // Keep tracking while focused so Tab can leave; stop clicks
                    // from refocusing or reaching the disabled slider.
                    if focused {
                        let handle = focus.clone().tab_index(0).tab_stop(false);
                        slider_el = slider_el.track_focus(&handle);
                    }
                    slider_el = slider_el.on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    });
                }
                slider_el
                    .on_key_down(move |event, window, cx| {
                        if blocked {
                            return;
                        }
                        let direction = match event.keystroke.key.as_str() {
                            "left" | "down" => -1.0,
                            "right" | "up" => 1.0,
                            _ => return,
                        };
                        state.update(cx, |slider, cx| {
                            let step = slider.accessibility_step();
                            slider.step_thumb(false, direction * step, window, cx);
                        });
                        cx.stop_propagation();
                    })
                    .child(
                        Slider::new(slider)
                            .disabled(blocked)
                            .accessibility_label(accessible_label.clone())
                            .w_full(),
                    )
                    .test_support()
            } else {
                div()
                    .id(SharedString::from(format!("slider:{field_id}")))
                    .flex_1()
                    .h(px(28.))
                    .child(
                        Slider::new(slider)
                            .disabled(blocked)
                            .accessibility_label(accessible_label.clone())
                            .w_full(),
                    )
                    .test_support()
            };
            let mut track = div().flex().items_center().gap_3().child(slider_el);
            if style == FieldStyle::VoiceSlider {
                track = track.child(
                    div().w(px(130.)).child(
                        NumberInput::new(&control.input)
                            .bg(crate::gui::theme::palette(cx).raised)
                            .accessibility_label(accessible_label)
                            .disabled(disabled),
                    ),
                );
            }
            row = row.child(track).child(
                div().flex().justify_between().children(
                    spec.labels
                        .into_iter()
                        .map(|s| div().text_size(px(12.)).child(t(s))),
                ),
            );
            if !valid {
                row = row.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t("数値を正しい範囲に直すか、標準に戻してください。")),
                );
            }
        } else {
            row = row.child(
                NumberInput::new(&control.input)
                    .bg(crate::gui::theme::palette(cx).raised)
                    .accessibility_label(t(&label))
                    .disabled(disabled),
            );
            if let Some(help) = field.help() {
                row = row.child(div().text_size(px(12.)).child(t(help)));
            }
        }
        row.test_support().into_any_element()
    }

    pub(super) fn details_disclosure(
        &self,
        section: Section,
        owner: Entity<Self>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let model = self.model(cx);
        let expanded = self.vm.read(cx).expanded_details.contains(&section);
        let locked = if section == Section::Devices {
            model.transport_locked()
        } else {
            model.dsp_locked()
        };
        let label = format!(
            "{} {}",
            if expanded { "▾" } else { "▸" },
            model.text("詳細設定"),
        );
        let panel_owner = owner.clone();
        div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                Button::new(SharedString::from(format!("details:{}", section.id())))
                    .label(label)
                    .disabled(locked || !self.draft(cx).section_enabled(section))
                    .on_click(move |_, w, cx| {
                        owner.update(cx, |v, cx| v.toggle_details(section, w, cx));
                    }),
            )
            .when(expanded, |group| {
                group.child(self.render_details(section, panel_owner, window, cx))
            })
            .into_any_element()
    }

    pub(super) fn number_grid(&self, fields: &[NumberField], window: &Window, cx: &App) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .children(fields.chunks(2).map(|row| {
                div()
                    .flex()
                    .gap_3()
                    .children(row.iter().map(|&field| {
                        div().flex_1().min_w_0().child(self.render_number(
                            field,
                            FieldStyle::Number,
                            window,
                            cx,
                        ))
                    }))
                    .when(row.len() == 1, |row| row.child(div().flex_1()))
            }))
    }

    pub(super) fn section_preview(
        &self,
        section: Section,
        cx: &App,
    ) -> Result<Preview, DraftError> {
        let stage = section.filter_stage().expect("expected a filter section");
        let preferences = &self.model(cx).preferences;
        // The two level processors share a DSP stage. Validate the selected
        // controls with defaults for its sibling section.
        let options = if matches!(section, Section::AutoLevel | Section::PostCompressor) {
            let mut draft = SettingsDraft::from_options(&Options::default());
            draft.sample_rate = self.draft(cx).sample_rate;
            let field = primary_toggle(section);
            draft.set_toggle(field, self.draft(cx).toggle(field));
            let fields = if section == Section::AutoLevel {
                AUTO_LEVEL_FIELDS
            } else {
                POST_COMPRESSOR_FIELDS
            };
            for field in fields {
                draft.set_number_text(field, self.draft(cx).number_text(field).into());
            }
            draft.to_stage_options(stage)?
        } else {
            self.draft(cx).to_stage_options(stage)?
        };
        Ok(preview::build_section(section, &options, preferences))
    }

    pub(super) fn render_section_header(
        &self,
        section: Section,
        owner: Entity<Self>,
        cx: &App,
    ) -> Div {
        let model = self.model(cx);
        let p = crate::gui::theme::palette(cx);
        let hpf = section == Section::InputEq && self.draft(cx).rumble_filter;
        let enabled = self.draft(cx).section_enabled(section) || hpf;
        let status = model.text(if enabled { "有効" } else { "無効" });
        let card = div()
            .id(SharedString::from(format!(
                "section-preview:{}",
                section.id()
            )))
            .border_1()
            .border_color(p.border)
            .rounded_md()
            .bg(p.surface)
            .p_2()
            .flex()
            .flex_col()
            .gap_1()
            .test_support();
        let card = match self.section_preview(section, cx) {
            Ok(preview) => {
                card.child(div().flex().gap_2().children(
                    preview.graphs.into_iter().enumerate().map(|(i, graph)| {
                        div()
                            .id(SharedString::from(format!(
                                "section-plot:{}:{i}",
                                section.id()
                            )))
                            .flex_1()
                            .min_w_0()
                            .child(plots::render(graph, cx))
                            .test_support()
                    }),
                ))
                .children(preview.values.into_iter().map(|value| {
                    div()
                        .text_size(px(12.))
                        .text_color(p.secondary)
                        .child(value)
                }))
            }
            Err(_) => card.child(
                div()
                    .id(SharedString::from(format!(
                        "section-preview-invalid:{}",
                        section.id()
                    )))
                    .text_size(px(12.))
                    .text_color(p.secondary)
                    .child(
                        model.text("入力途中または範囲外の値があるため、グラフを表示できません。"),
                    )
                    .test_support(),
            ),
        };
        div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(div().text_lg().child(model.text(section.label())))
                            .child(
                                div()
                                    .text_size(px(12.))
                                    .text_color(p.secondary)
                                    .child(status),
                            )
                            .when(hpf, |label| {
                                label.child(div().text_size(px(12.)).child("HPF"))
                            }),
                    )
                    .child(self.render_toggle(primary_toggle(section), false, owner, cx)),
            )
            .child(card.when(!enabled, |card| {
                card.child(
                    div()
                        .text_size(px(12.))
                        .text_color(p.secondary)
                        .child(model.text("現在オフです（設定値はそのまま保持されます）。")),
                )
            }))
    }

    pub(super) fn render_page(
        &self,
        section: Section,
        owner: Entity<Self>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let model = self.model(cx);
        let t = |s: &str| model.text(s);
        let mut body = div().flex().flex_col().flex_shrink_0().gap_3();
        match section {
            Section::Voice => {
                body = body.child(self.render_select(SelectField::PitchUnit, cx));
                if self.draft(cx).pitch_unit == PitchUnit::Percent {
                    body = body.child(t(
                        "100%が元の声、50%で1オクターブ下、200%で1オクターブ上です（声の高さとフォルマントで共通）。",
                    ));
                }
                body = body.child(self.render_number(
                    NumberField::Pitch,
                    FieldStyle::VoiceSlider,
                    window,
                    cx,
                ));
                body = body
                    .child(self.render_number(
                        NumberField::FormantShift,
                        FieldStyle::VoiceSlider,
                        window,
                        cx,
                    ))
                    .child(t(
                        "声質の太さ・明るさを変えます（声の高さとは別に声色を整えられます）。",
                    ));
                body = body.child(self.reset_button(
                    ResetTarget::Voice,
                    "元の声に戻す",
                    owner.clone(),
                    cx,
                ));
                body = body.child(self.render_toggle(
                    ToggleField::PreserveFormants,
                    true,
                    owner.clone(),
                    cx,
                ));
                body = body.child(self.details_disclosure(section, owner, window, cx));
            }
            Section::InputEq | Section::PreConversionEq | Section::PostConversionEq => {
                let kind = EqKind::from_section(section).expect("EQ section");
                if self.draft(cx).eq(kind).enabled {
                    for index in 0..self.draft(cx).eq(kind).bands.len() {
                        body = body.child(self.render_number(
                            NumberField::EqBand(kind, index, EqBandField::GainDb),
                            FieldStyle::SimpleSlider,
                            window,
                            cx,
                        ));
                    }
                }
                if section == Section::InputEq {
                    body = body
                        .child(div().border_t_1().pt_3().child(t("低域カット（ハイパスフィルター）")))
                        .child(self.render_toggle(ToggleField::RumbleFilter, true, owner.clone(), cx))
                        .child(t(
                            "マイクの吹かれ音や机の振動ノイズを抑えます。入力EQとは個別にオン・オフできます。",
                        ));
                }
                body = body.child(self.details_disclosure(section, owner, window, cx));
            }
            Section::Deesser => {
                if self.draft(cx).deesser_enabled {
                    body = body
                        .child(self.render_number(
                            NumberField::DeesserRangeDb,
                            FieldStyle::SimpleSlider,
                            window,
                            cx,
                        ))
                        .child(t(
                            "サ行が刺さるときは右へ、声がこもるときは左へ動かします。「さしすせそ」と話してオン・オフを聴き比べてみてください。",
                        ));
                    if self.deesser_custom(cx) {
                        body = body.child(t(
                            "詳細設定の調整値を使用中です（このスライダーでは最大減衰量だけが変わります）。",
                        ));
                    }
                }
                body = body.child(self.details_disclosure(section, owner, window, cx));
            }
            Section::NoiseGate => {
                body = body.child(self.render_select(SelectField::GateThresholdMode, cx));
                if self.draft(cx).gate_threshold_mode == GateThresholdMode::Manual {
                    body = body.child(self.render_number(
                        NumberField::GateThresholdDb,
                        FieldStyle::Number,
                        window,
                        cx,
                    ));
                } else {
                    body = body.child(t("背景ノイズに合わせてしきい値を自動調整します。"));
                }
                body = body.child(self.number_grid(
                    &[NumberField::GateAttackMs, NumberField::GateReleaseMs],
                    window,
                    cx,
                ));
            }
            Section::AutoLevel => {
                body = body
                    .child(self.number_grid(&AUTO_LEVEL_FIELDS, window, cx))
                    .child(self.reset_button(ResetTarget::AutoLevel, "標準に戻す", owner, cx));
            }
            Section::PostCompressor => {
                body = body
                    .child(self.number_grid(&POST_COMPRESSOR_FIELDS, window, cx))
                    .child(self.reset_button(ResetTarget::PostCompressor, "標準に戻す", owner, cx));
            }
            Section::Compressor => {
                body = body.child(self.number_grid(
                    &[
                        NumberField::CompressorThresholdDb,
                        NumberField::CompressorRatio,
                        NumberField::CompressorAttackMs,
                        NumberField::CompressorReleaseMs,
                    ],
                    window,
                    cx,
                ));
            }
            Section::Limiter => {
                body = body.child(self.number_grid(
                    &[NumberField::LimiterCeilingDb, NumberField::LimiterReleaseMs],
                    window,
                    cx,
                ));
            }
            Section::Dereverb => {
                body = body.child(self.number_grid(
                    &[NumberField::DereverbAmount, NumberField::DereverbDecayMs],
                    window,
                    cx,
                ));
            }
            Section::Reverb => {
                body = body.child(self.number_grid(
                    &[
                        NumberField::ReverbMix,
                        NumberField::ReverbPreDelayMs,
                        NumberField::ReverbDecayMs,
                    ],
                    window,
                    cx,
                ));
            }
            Section::Overview | Section::Devices => unreachable!("expected a filter section"),
        }
        body.into_any_element()
    }
}

const AUTO_LEVEL_FIELDS: [NumberField; 4] = [
    NumberField::LevelTargetDb,
    NumberField::LevelMaxGainDb,
    NumberField::LevelFloorDb,
    NumberField::LevelResponseMs,
];

const POST_COMPRESSOR_FIELDS: [NumberField; 4] = [
    NumberField::PostCompressorThresholdDb,
    NumberField::PostCompressorRatio,
    NumberField::PostCompressorAttackMs,
    NumberField::PostCompressorReleaseMs,
];
