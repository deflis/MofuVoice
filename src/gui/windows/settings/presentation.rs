use super::*;
use gpui_kit::base::TestSupportExt as _;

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
        owner: Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        let model = self.model.read(cx);
        let t = |s: &str| model.text(s);
        let value = self.draft.toggle(field);
        let disabled = !self.editable_toggle(field, cx);
        div()
            .id(SharedString::from(format!("field:{}", field.id())))
            .flex()
            .flex_col()
            .gap_2()
            .child(t(field.label()))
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
        let model = self.model.read(cx);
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
        let model = self.model.read(cx);
        let t = |s: &str| model.text(s);
        let disabled = !self.editable_number(field, cx);
        let value = self.draft.number_text(field);
        let label = if style == FieldStyle::SimpleSlider {
            field
                .simple_slider_label(&model.preferences)
                .unwrap_or_else(|| field.label(self.draft.pitch_unit))
        } else {
            field.label(self.draft.pitch_unit)
        };
        let field_id = field.id();
        let mut row = div()
            .id(SharedString::from(format!("field:{field_id}")))
            .flex()
            .flex_col()
            .gap_2()
            .child(t(&label));
        if style != FieldStyle::Number {
            let spec = numbers::slider(field, self.draft.pitch_unit).expect("slider field");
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

    pub(super) fn detail_button(
        &self,
        section: Section,
        owner: Entity<Self>,
        cx: &App,
    ) -> AnyElement {
        let enabled = self.draft.section_enabled(section);
        let model = self.model.read(cx);
        let locked = if section == Section::Devices {
            model.transport_locked()
        } else {
            model.dsp_locked()
        };
        Button::new(SharedString::from(format!("details:{}", section.id())))
            .label(self.model.read(cx).text("詳細設定"))
            .disabled(locked || !enabled)
            .on_click(move |_, w, cx| owner.update(cx, |v, cx| v.open_details(section, w, cx)))
            .into_any_element()
    }

    pub(super) fn render_page(
        &self,
        section: Section,
        owner: Entity<Self>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let model = self.model.read(cx);
        let t = |s: &str| model.text(s);
        let mut body = div()
            .flex()
            .flex_col()
            .gap_4()
            .child(div().text_lg().child(t(section.label())));
        match section {
            Section::Voice => {
                body = body
                    .child(self.render_toggle(ToggleField::VoiceEnabled, owner.clone(), cx))
                    .child(self.detail_button(section, owner.clone(), cx))
                    .child(self.render_select(SelectField::PitchUnit, cx));
                if self.draft.pitch_unit == PitchUnit::Percent {
                    body = body.child(t(
                        "100%が元の高さ、50%で1オクターブ下、200%で1オクターブ上です。",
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
                body = body.child(self.render_toggle(ToggleField::PreserveFormants, owner, cx));
                if !self.draft.voice_enabled {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::InputEq | Section::PreConversionEq | Section::PostConversionEq => {
                let kind = EqKind::from_section(section).expect("EQ section");
                body =
                    body.child(self.render_toggle(ToggleField::EqEnabled(kind), owner.clone(), cx));
                if self.draft.eq(kind).enabled {
                    for index in 0..self.draft.eq(kind).bands.len() {
                        body = body.child(self.render_number(
                            NumberField::EqBand(kind, index, EqBandField::GainDb),
                            FieldStyle::SimpleSlider,
                            window,
                            cx,
                        ));
                    }
                    body = body.child(self.detail_button(section, owner.clone(), cx));
                } else {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
                if section == Section::InputEq {
                    body = body
                        .child(div().border_t_1().pt_3().child(t("低域カット（ハイパスフィルター）")))
                        .child(self.render_toggle(ToggleField::RumbleFilter, owner, cx))
                        .child(t(
                            "マイクの吹かれ音や机の振動ノイズを抑えます。入力EQとは個別にオン・オフできます。",
                        ));
                }
            }
            Section::Deesser => {
                body =
                    body.child(self.render_toggle(ToggleField::DeesserEnabled, owner.clone(), cx));
                if self.draft.deesser_enabled {
                    body = body
                        .child(self.render_number(
                            NumberField::DeesserRangeDb,
                            FieldStyle::SimpleSlider,
                            window,
                            cx,
                        ))
                        .child(t(
                            "サ行が刺さるときは右へ、声がこもるときは左へ動かします。「さしすせそ」と話してオン・オフを聴き比べてみてください。",
                        ))
                        .child(self.detail_button(section, owner, cx));
                    if self.deesser_custom() {
                        body = body.child(t(
                            "詳細設定の調整値を使用中です（このスライダーでは最大減衰量だけが変わります）。",
                        ));
                    }
                } else {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::NoiseGate | Section::AutoLevel | Section::PostCompressor => {
                let toggle = match section {
                    Section::NoiseGate => ToggleField::NoiseGateEnabled,
                    Section::AutoLevel => ToggleField::LevelEnabled,
                    _ => ToggleField::PostCompressorEnabled,
                };
                body = body.child(self.render_toggle(toggle, owner.clone(), cx));
                if self.draft.section_enabled(section) {
                    body = body.child(self.detail_button(section, owner, cx));
                } else {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::Devices => {
                body = body.child(self.render_devices(owner, cx));
            }
            Section::Compressor => {
                body = body
                    .child(self.render_toggle(ToggleField::CompressorEnabled, owner, cx))
                    .child(self.render_number(
                        NumberField::CompressorThresholdDb,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::CompressorRatio,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::CompressorAttackMs,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::CompressorReleaseMs,
                        FieldStyle::Number,
                        window,
                        cx,
                    ));
                if !self.draft.compressor_enabled {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::Limiter => {
                body = body
                    .child(self.render_toggle(ToggleField::LimiterEnabled, owner, cx))
                    .child(self.render_number(
                        NumberField::LimiterCeilingDb,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::LimiterReleaseMs,
                        FieldStyle::Number,
                        window,
                        cx,
                    ));
                if !self.draft.limiter_enabled {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::Dereverb => {
                body = body
                    .child(self.render_toggle(ToggleField::DereverbEnabled, owner, cx))
                    .child(self.render_number(
                        NumberField::DereverbAmount,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::DereverbDecayMs,
                        FieldStyle::Number,
                        window,
                        cx,
                    ));
                if !self.draft.dereverb_enabled {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::Reverb => {
                body = body
                    .child(self.render_toggle(ToggleField::ReverbEnabled, owner, cx))
                    .child(self.render_number(
                        NumberField::ReverbMix,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::ReverbPreDelayMs,
                        FieldStyle::Number,
                        window,
                        cx,
                    ))
                    .child(self.render_number(
                        NumberField::ReverbDecayMs,
                        FieldStyle::Number,
                        window,
                        cx,
                    ));
                if !self.draft.reverb_enabled {
                    body = body.child(t("現在オフです（設定値はそのまま保持されます）。"));
                }
            }
            Section::Overview => unreachable!("overview is rendered by overview::render"),
        }
        body.into_any_element()
    }
}
