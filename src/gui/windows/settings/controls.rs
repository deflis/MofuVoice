use super::*;
use crate::gui::preferences::Preferences;

fn initial_device_items(current: &str) -> Vec<String> {
    device_display_items(&[], current)
}

/// Build the select display list from discovered names plus an optional current.
pub(super) fn device_display_items(discovered: &[String], current: &str) -> Vec<String> {
    let mut items = Vec::with_capacity(discovered.len() + 2);
    items.push(String::new());
    items.extend(discovered.iter().cloned());
    if !current.is_empty() && !items.iter().any(|item| item == current) {
        items.push(current.into());
    }
    items
}

fn new_select<T: Clone + PartialEq + 'static>(
    items: Vec<Choice<T>>,
    selected: &T,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
) -> Entity<SelectState<Vec<Choice<T>>>> {
    cx.new(|cx| {
        let mut state = SelectState::new(items, None, window, cx);
        state.set_selected_value(selected, window, cx);
        state
    })
}

fn subscribe_select<T: Clone + PartialEq + 'static>(
    select: &Entity<SelectState<Vec<Choice<T>>>>,
    window: &mut Window,
    cx: &mut Context<SettingsView>,
    on_change: impl Fn(&mut SettingsView, T, &mut Window, &mut Context<SettingsView>) + 'static,
) -> Subscription {
    cx.subscribe_in(select, window, move |this, _, event, window, cx| {
        if let SelectEvent::Confirm(Some(value)) = event {
            on_change(this, value.clone(), window, cx);
        }
    })
}

impl SettingsView {
    pub(super) fn build_selects(
        draft: &SettingsDraft,
        prefs: &Preferences,
        auto_backend: BackendKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (SelectControls, Vec<Subscription>) {
        let resolved_backend = match draft.backend {
            BackendKind::Auto => auto_backend,
            explicit => explicit,
        };
        let mut subscriptions = Vec::new();

        let backend = new_select(fields::backend_choices(prefs), &draft.backend, window, cx);
        subscriptions.push(subscribe_select(&backend, window, cx, Self::set_backend));

        let build_device = |slot: DeviceSlot,
                            window: &mut Window,
                            cx: &mut Context<Self>,
                            subscriptions: &mut Vec<Subscription>| {
            let current = draft.device(slot).to_string();
            let items = initial_device_items(&current);
            let choices = fields::device_choices(slot, &items, prefs, resolved_backend, None);
            let state = new_select(choices, &current, window, cx);
            subscriptions.push(subscribe_select(
                &state,
                window,
                cx,
                move |this, value, window, cx| this.set_device(slot, value, window, cx),
            ));
            DeviceSelect {
                state,
                items,
                discovered: Vec::new(),
                missing: None,
            }
        };
        let input_device = build_device(DeviceSlot::Input, window, cx, &mut subscriptions);
        let output_device = build_device(DeviceSlot::Output, window, cx, &mut subscriptions);
        let preview_device = build_device(DeviceSlot::Preview, window, cx, &mut subscriptions);

        let sample_rate = new_select(
            fields::sample_rate_choices(draft.sample_rate),
            &draft.sample_rate,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &sample_rate,
            window,
            cx,
            Self::set_sample_rate,
        ));

        let pitch_unit = new_select(
            fields::pitch_unit_choices(prefs),
            &draft.pitch_unit,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &pitch_unit,
            window,
            cx,
            Self::set_pitch_unit,
        ));

        let math_precision = new_select(
            fields::math_precision_choices(prefs),
            &draft.math_precision,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &math_precision,
            window,
            cx,
            Self::set_math_precision,
        ));

        let pitch_algorithm = new_select(
            fields::pitch_algorithm_choices(prefs),
            &draft.pitch_algorithm,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &pitch_algorithm,
            window,
            cx,
            Self::set_pitch_algorithm,
        ));

        let stft_mode = new_select(fields::stft_mode_choices(), &draft.stft_mode, window, cx);
        subscriptions.push(subscribe_select(
            &stft_mode,
            window,
            cx,
            Self::set_stft_mode,
        ));

        let psola_pitch_estimator = new_select(
            fields::pitch_estimator_choices(prefs),
            &draft.psola_pitch_estimator,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &psola_pitch_estimator,
            window,
            cx,
            Self::set_psola_pitch_estimator,
        ));

        let analysis_window = new_select(
            fields::analysis_window_choices(draft.analysis_window),
            &draft.analysis_window,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &analysis_window,
            window,
            cx,
            Self::set_analysis_window,
        ));

        let synthesis_window = new_select(
            fields::synthesis_window_choices(draft.analysis_window, draft.synthesis_window),
            &draft.synthesis_window,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &synthesis_window,
            window,
            cx,
            Self::set_synthesis_window,
        ));

        let psola_analysis_window = new_select(
            fields::analysis_window_choices(draft.psola_analysis_window),
            &draft.psola_analysis_window,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &psola_analysis_window,
            window,
            cx,
            Self::set_psola_analysis_window,
        ));

        let psola_synthesis_window = new_select(
            fields::synthesis_window_choices(
                draft.psola_analysis_window,
                draft.psola_synthesis_window,
            ),
            &draft.psola_synthesis_window,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &psola_synthesis_window,
            window,
            cx,
            Self::set_psola_synthesis_window,
        ));

        let gate_threshold_mode = new_select(
            fields::gate_threshold_mode_choices(prefs),
            &draft.gate_threshold_mode,
            window,
            cx,
        );
        subscriptions.push(subscribe_select(
            &gate_threshold_mode,
            window,
            cx,
            Self::set_gate_threshold_mode,
        ));

        (
            SelectControls {
                backend,
                input_device,
                output_device,
                preview_device,
                sample_rate,
                pitch_unit,
                math_precision,
                pitch_algorithm,
                stft_mode,
                psola_pitch_estimator,
                analysis_window,
                synthesis_window,
                psola_analysis_window,
                psola_synthesis_window,
                gate_threshold_mode,
            },
            subscriptions,
        )
    }

    pub(super) fn create_number_control(
        &self,
        field: NumberField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> NumberControl {
        let (text, pitch_unit) = {
            let draft = self.draft(cx);
            (draft.number_text(field).to_string(), draft.pitch_unit)
        };
        let displayed = if Self::uses_percent_display(field, pitch_unit) {
            voice::display_percent(&text)
        } else {
            text.clone()
        };
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_step(None, window, cx);
            state.set_value(displayed, window, cx);
            state
        });
        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &input,
            window,
            move |this, state, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.on_number_input(field, state.read(cx).value().to_string(), window, cx);
                }
            },
        ));
        subscriptions.push(
            cx.subscribe_in(&input, window, move |this, _, event, window, cx| {
                if !this.editable_number(field, cx) {
                    return;
                }
                let NumberInputEvent::Step(action) = event;
                let draft = this.draft(cx);
                let spec = numbers::spec(field, draft.pitch_unit);
                let next = spec.step_value(
                    draft.number_text(field),
                    matches!(action, StepAction::Increment),
                );
                this.set_number(field, next, window, cx);
            }),
        );
        let slider = numbers::slider(field, pitch_unit).map(|spec| {
            let value = text
                .parse::<f32>()
                .ok()
                .filter(|_| spec.valid(&text))
                .unwrap_or(spec.neutral);
            let state = cx.new(|_| {
                SliderState::new()
                    .min(spec.min)
                    .max(spec.max)
                    .step(spec.step)
                    .default_value(value)
            });
            subscriptions.push(cx.subscribe_in(
                &state,
                window,
                move |this, _, event, window, cx| {
                    if let SliderEvent::Change(SliderValue::Single(value)) = event {
                        if !this.editable_number(field, cx) {
                            return;
                        }
                        let draft = this.draft(cx);
                        let spec =
                            numbers::slider(field, draft.pitch_unit).expect("slider specification");
                        if !spec.valid(draft.number_text(field)) {
                            return;
                        }
                        let next = spec.text(*value);
                        this.set_number(field, next, window, cx);
                    }
                },
            ));
            state
        });
        NumberControl {
            input,
            slider_focus: slider.as_ref().map(|_| cx.focus_handle()),
            slider,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn editable_toggle(&self, field: ToggleField, cx: &App) -> bool {
        let s = self.vm.read(cx);
        if s.model.read(cx).dsp_locked() {
            return false;
        }
        match field {
            ToggleField::PreserveFormants => {
                s.draft.voice_enabled && !s.draft.pitch_algorithm.uses_td_psola()
            }
            _ => true,
        }
    }

    pub(super) fn editable_select(&self, field: SelectField, cx: &App) -> bool {
        let s = self.vm.read(cx);
        if s.model.read(cx).dsp_locked() {
            return false;
        }
        match field {
            SelectField::Backend | SelectField::Device(_) | SelectField::SampleRate => {
                !s.model.read(cx).transport_locked()
            }
            SelectField::StftMode => {
                s.draft.voice_enabled && s.draft.pitch_algorithm == PitchAlgorithm::StftAsym
            }
            SelectField::PitchUnit
            | SelectField::MathPrecision
            | SelectField::PitchAlgorithm
            | SelectField::PsolaPitchEstimator
            | SelectField::AnalysisWindow
            | SelectField::SynthesisWindow
            | SelectField::PsolaAnalysisWindow
            | SelectField::PsolaSynthesisWindow => s.draft.voice_enabled,
            SelectField::GateThresholdMode => s.draft.gate_enabled,
        }
    }

    pub(super) fn editable_number(&self, field: NumberField, cx: &App) -> bool {
        let s = self.vm.read(cx);
        if s.model.read(cx).dsp_locked() {
            return false;
        }
        match field {
            NumberField::Frames => !s.model.read(cx).transport_locked(),
            NumberField::Pitch => s.draft.voice_enabled,
            NumberField::FormantShift => s.draft.voice_enabled && s.draft.preserve_formants,
            NumberField::StftFormantStrength => {
                s.draft.voice_enabled
                    && s.draft.preserve_formants
                    && s.draft.pitch_algorithm == PitchAlgorithm::StftAsym
            }
            NumberField::GateThresholdDb => {
                s.draft.gate_enabled && s.draft.gate_threshold_mode == GateThresholdMode::Manual
            }
            NumberField::GateAttackMs | NumberField::GateReleaseMs => s.draft.gate_enabled,
            NumberField::DeesserFrequencyHz
            | NumberField::DeesserThresholdDb
            | NumberField::DeesserRangeDb
            | NumberField::DeesserAttackMs
            | NumberField::DeesserReleaseMs => s.draft.deesser_enabled,
            NumberField::CompressorThresholdDb
            | NumberField::CompressorRatio
            | NumberField::CompressorAttackMs
            | NumberField::CompressorReleaseMs => s.draft.compressor_enabled,
            NumberField::LimiterCeilingDb | NumberField::LimiterReleaseMs => {
                s.draft.limiter_enabled
            }
            NumberField::DereverbAmount | NumberField::DereverbDecayMs => s.draft.dereverb_enabled,
            NumberField::ReverbMix | NumberField::ReverbPreDelayMs | NumberField::ReverbDecayMs => {
                s.draft.reverb_enabled
            }
            NumberField::LevelTargetDb
            | NumberField::LevelMaxGainDb
            | NumberField::LevelFloorDb
            | NumberField::LevelResponseMs => s.draft.level_enabled,
            NumberField::PostCompressorThresholdDb
            | NumberField::PostCompressorRatio
            | NumberField::PostCompressorAttackMs
            | NumberField::PostCompressorReleaseMs => s.draft.post_compressor_enabled,
            NumberField::EqBand(kind, _, _) | NumberField::EqOutputDb(kind) => {
                s.draft.eq(kind).enabled
            }
        }
    }

    fn finish_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.refresh();
        self.vm.update(cx, |m, cx| m.publish_host(cx));
        cx.notify();
    }

    pub(super) fn sync_number_widgets(
        &self,
        field: NumberField,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(control) = self.numbers.get(&field) else {
            return;
        };
        let (text, pitch_unit) = {
            let draft = self.draft(cx);
            (draft.number_text(field).to_string(), draft.pitch_unit)
        };
        let displayed = if Self::uses_percent_display(field, pitch_unit) {
            voice::display_percent(&text)
        } else {
            text
        };
        control
            .input
            .update(cx, |state, cx| state.set_value(displayed, window, cx));
        self.sync_slider(field, window, cx);
    }

    fn sync_slider(&self, field: NumberField, window: &mut Window, cx: &mut Context<Self>) {
        let Some(control) = self.numbers.get(&field) else {
            return;
        };
        let (text, pitch_unit) = {
            let draft = self.draft(cx);
            (draft.number_text(field).to_string(), draft.pitch_unit)
        };
        let (Some(slider), Some(spec)) = (&control.slider, numbers::slider(field, pitch_unit))
        else {
            return;
        };
        let value = text
            .parse::<f32>()
            .ok()
            .filter(|_| spec.valid(&text))
            .unwrap_or(spec.neutral);
        slider.update(cx, |state, cx| state.set_value(value, window, cx));
    }

    pub(super) fn on_number_input(
        &mut self,
        field: NumberField,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_number(field, cx) {
            return;
        }
        // Ignore programmatic display rounding echoing back unchanged percent text.
        let draft = self.draft(cx);
        if Self::uses_percent_display(field, draft.pitch_unit)
            && match field {
                NumberField::Pitch => draft.pitch_exact_semitones.is_some(),
                NumberField::FormantShift => draft.formant_exact_semitones.is_some(),
                _ => false,
            }
            && text == voice::display_percent(draft.number_text(field))
        {
            return;
        }
        // Input events already own their text state; do not replace that state's cursor on each keystroke.
        self.vm.update(cx, |m, _| {
            m.draft.set_number_text(field, text);
            m.clear_feedback();
        });
        self.sync_slider(field, window, cx);
        self.finish_edit(window, cx);
    }

    pub(super) fn set_number(
        &mut self,
        field: NumberField,
        text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_number(field, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.set_number_text(field, text);
            m.clear_feedback();
        });
        self.sync_number_widgets(field, window, cx);
        self.finish_edit(window, cx);
    }

    pub(super) fn set_toggle(
        &mut self,
        field: ToggleField,
        value: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_toggle(field, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.set_toggle(field, value);
            if !value {
                m.expanded_details
                    .retain(|&section| m.draft.section_enabled(section));
            }
            if field == ToggleField::PreserveFormants
                && !value
                && m.draft.pitch_algorithm != PitchAlgorithm::StftAsym
            {
                m.draft.set_formant_shift_semitones(0.0);
            }
            m.clear_feedback();
        });
        if field == ToggleField::PreserveFormants && !value {
            let algorithm = self.draft(cx).pitch_algorithm;
            if algorithm != PitchAlgorithm::StftAsym {
                self.sync_number_widgets(NumberField::FormantShift, window, cx);
            }
        }
        self.finish_edit(window, cx);
    }

    pub(super) fn set_backend(
        &mut self,
        backend: BackendKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::Backend, cx) {
            return;
        }
        let changed = self.draft(cx).backend != backend;
        self.vm.update(cx, |m, _| {
            m.draft.backend = backend;
            m.clear_feedback();
        });
        self.selects
            .backend
            .update(cx, |s, cx| s.set_selected_value(&backend, window, cx));
        if changed {
            self.reset_device_choices(window, cx);
            self.discover(cx);
        }
        self.finish_edit(window, cx);
    }

    pub(super) fn set_device(
        &mut self,
        slot: DeviceSlot,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::Device(slot), cx) {
            return;
        }
        let changed = self.draft(cx).device(slot) != value;
        self.vm.update(cx, |m, _| {
            m.draft.set_device(slot, value.clone());
            m.clear_feedback();
        });
        let kind = self.resolved_backend(cx);
        let prefs = self.model(cx).preferences;
        let used = slot == DeviceSlot::Input || kind == BackendKind::Cpal;
        let select = self.selects.device_mut(slot);
        select.missing = (used
            && !value.is_empty()
            && !crate::gui::model::device_listed(&value, &select.discovered, kind))
        .then(|| value.clone());
        select.items = device_display_items(&select.discovered, &value);
        let items = select.items.clone();
        let missing = select.missing.clone();
        select.state.update(cx, |s, cx| {
            s.set_items(
                fields::device_choices(slot, &items, &prefs, kind, missing.as_deref()),
                window,
                cx,
            );
            s.set_selected_value(&value, window, cx);
        });
        self.sync_missing_device_error(cx);
        if changed && matches!(slot, DeviceSlot::Input | DeviceSlot::Output) {
            self.discover(cx);
        }
        self.finish_edit(window, cx);
    }

    fn sync_missing_device_error(&mut self, cx: &mut Context<Self>) {
        let has_missing = DeviceSlot::ALL
            .iter()
            .any(|slot| self.selects.device(*slot).missing.is_some());
        self.vm.update(cx, |m, _| {
            if has_missing {
                m.device_error = crate::gui::model::DeviceWarning::Missing.message().into();
            } else if m.device_error == crate::gui::model::DeviceWarning::Missing.message() {
                m.device_error.clear();
            }
        });
    }

    pub(super) fn set_sample_rate(
        &mut self,
        sample_rate: u32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::SampleRate, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.sample_rate = sample_rate;
            m.clear_feedback();
        });
        self.selects
            .sample_rate
            .update(cx, |s, cx| s.set_selected_value(&sample_rate, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn set_input_channel(
        &mut self,
        channel: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending(cx) || self.model(cx).transport_locked() {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.input_channel = channel;
            m.clear_feedback();
        });
        self.finish_edit(window, cx);
    }

    pub(super) fn set_output_channels(
        &mut self,
        channels: Vec<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.pending(cx) || self.model(cx).transport_locked() {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.output_channels = channels;
            m.clear_feedback();
        });
        self.finish_edit(window, cx);
    }

    fn uses_percent_display(field: NumberField, unit: PitchUnit) -> bool {
        matches!(field, NumberField::Pitch | NumberField::FormantShift)
            && unit == PitchUnit::Percent
    }

    fn convert_display_semitones(
        unit: PitchUnit,
        text: &str,
        exact: Option<f64>,
        missing: &str,
        validate: impl FnOnce(f64) -> Result<f64, String>,
    ) -> Result<f64, String> {
        if unit == PitchUnit::Percent {
            if let Some(exact) = exact {
                return Ok(exact);
            }
            text.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| missing.to_string())
                .and_then(crate::gui::draft::percent_to_semitones)
        } else {
            text.parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .ok_or_else(|| missing.to_string())
                .and_then(validate)
        }
    }

    fn apply_unit_display(
        &self,
        field: NumberField,
        unit: PitchUnit,
        text: &str,
        slider_value: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(control) = self.numbers.get(&field) else {
            return;
        };
        let displayed = if Self::uses_percent_display(field, unit) {
            voice::display_percent(text)
        } else {
            text.to_string()
        };
        control
            .input
            .update(cx, |s, cx| s.set_value(displayed, window, cx));
        if let Some(slider) = &control.slider {
            let spec = numbers::slider(field, unit).unwrap();
            slider.update(cx, |s, cx| {
                *s = SliderState::new()
                    .min(spec.min)
                    .max(spec.max)
                    .step(spec.step)
                    .default_value(slider_value);
                cx.notify();
            });
        }
    }

    pub(super) fn set_pitch_unit(
        &mut self,
        unit: PitchUnit,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::PitchUnit, cx) {
            return;
        }
        if unit == self.draft(cx).pitch_unit {
            return;
        }
        let previous = self.draft(cx).pitch_unit;
        let draft = self.draft(cx).clone();
        let converted = Self::convert_display_semitones(
            previous,
            &draft.pitch,
            draft.pitch_exact_semitones,
            "声の高さの値を入力してから単位を変更してください。",
            |n| {
                crate::pitch::pitch_ratio(n)
                    .map(|_| n)
                    .map_err(|error| error.to_string())
            },
        )
        .and_then(|pitch| {
            Self::convert_display_semitones(
                previous,
                &draft.formant_shift,
                draft.formant_exact_semitones,
                "フォルマントの値を入力してから単位を変更してください。",
                |n| {
                    crate::pitch::formant_ratio(n)
                        .map(|_| n)
                        .map_err(|error| error.to_string())
                },
            )
            .map(|formant| (pitch, formant))
        });
        match converted {
            Ok((pitch_semitones, formant_semitones)) => {
                let (pitch_text, pitch_exact, pitch_slider) = match unit {
                    PitchUnit::Percent => {
                        let pct = crate::gui::draft::semitones_to_percent(pitch_semitones);
                        (pct.to_string(), Some(pitch_semitones), pct as f32)
                    }
                    PitchUnit::Semitones => {
                        (pitch_semitones.to_string(), None, pitch_semitones as f32)
                    }
                };
                let (formant_text, formant_exact, formant_slider) = match unit {
                    PitchUnit::Percent => {
                        let pct = crate::gui::draft::semitones_to_percent(formant_semitones);
                        (pct.to_string(), Some(formant_semitones), pct as f32)
                    }
                    PitchUnit::Semitones => (
                        formant_semitones.to_string(),
                        None,
                        formant_semitones as f32,
                    ),
                };
                self.vm.update(cx, |m, _| {
                    m.draft.pitch_unit = unit;
                    m.draft.pitch = pitch_text.clone();
                    m.draft.pitch_exact_semitones = pitch_exact;
                    m.draft.formant_shift = formant_text.clone();
                    m.draft.formant_exact_semitones = formant_exact;
                    m.clear_feedback();
                });
                self.selects
                    .pitch_unit
                    .update(cx, |s, cx| s.set_selected_value(&unit, window, cx));
                self.apply_unit_display(
                    NumberField::Pitch,
                    unit,
                    &pitch_text,
                    pitch_slider,
                    window,
                    cx,
                );
                self.apply_unit_display(
                    NumberField::FormantShift,
                    unit,
                    &formant_text,
                    formant_slider,
                    window,
                    cx,
                );
            }
            Err(message) => {
                self.selects
                    .pitch_unit
                    .update(cx, |s, cx| s.set_selected_value(&previous, window, cx));
                self.vm.update(cx, |m, _| {
                    m.error = Some(DraftError::plain(message));
                });
            }
        }
        self.finish_edit(window, cx);
    }

    pub(super) fn set_math_precision(
        &mut self,
        precision: MathPrecision,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::MathPrecision, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.math_precision = precision;
            m.clear_feedback();
        });
        self.selects
            .math_precision
            .update(cx, |s, cx| s.set_selected_value(&precision, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn set_pitch_algorithm(
        &mut self,
        algorithm: PitchAlgorithm,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::PitchAlgorithm, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.pitch_algorithm = algorithm;
            if algorithm.uses_td_psola() {
                m.draft.preserve_formants = true;
            }
            if algorithm != PitchAlgorithm::StftAsym && !m.draft.preserve_formants {
                m.draft.set_formant_shift_semitones(0.0);
            }
            m.clear_feedback();
        });
        self.selects
            .pitch_algorithm
            .update(cx, |s, cx| s.set_selected_value(&algorithm, window, cx));
        if algorithm != PitchAlgorithm::StftAsym && !self.draft(cx).preserve_formants {
            self.sync_number_widgets(NumberField::FormantShift, window, cx);
        }
        self.finish_edit(window, cx);
    }

    pub(super) fn set_stft_mode(
        &mut self,
        mode: StftMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::StftMode, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.stft_mode = mode;
            m.clear_feedback();
        });
        self.selects
            .stft_mode
            .update(cx, |s, cx| s.set_selected_value(&mode, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn set_psola_pitch_estimator(
        &mut self,
        estimator: PitchEstimator,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::PsolaPitchEstimator, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.psola_pitch_estimator = estimator;
            m.clear_feedback();
        });
        self.selects
            .psola_pitch_estimator
            .update(cx, |s, cx| s.set_selected_value(&estimator, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn set_analysis_window(
        &mut self,
        size: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::AnalysisWindow, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.analysis_window = size;
            if size == 1024 && m.draft.synthesis_window == 2048 {
                m.draft.synthesis_window = 1024;
            }
            m.clear_feedback();
        });
        self.selects
            .analysis_window
            .update(cx, |s, cx| s.set_selected_value(&size, window, cx));
        self.refresh_choices(window, cx);
        self.finish_edit(window, cx);
    }

    pub(super) fn set_synthesis_window(
        &mut self,
        size: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::SynthesisWindow, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.synthesis_window = size;
            m.clear_feedback();
        });
        self.selects
            .synthesis_window
            .update(cx, |s, cx| s.set_selected_value(&size, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn set_psola_analysis_window(
        &mut self,
        size: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::PsolaAnalysisWindow, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.psola_analysis_window = size;
            if size == 1024 && m.draft.psola_synthesis_window == 2048 {
                m.draft.psola_synthesis_window = 1024;
            }
            m.clear_feedback();
        });
        self.selects
            .psola_analysis_window
            .update(cx, |s, cx| s.set_selected_value(&size, window, cx));
        self.refresh_choices(window, cx);
        self.finish_edit(window, cx);
    }

    pub(super) fn set_psola_synthesis_window(
        &mut self,
        size: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::PsolaSynthesisWindow, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.psola_synthesis_window = size;
            m.clear_feedback();
        });
        self.selects
            .psola_synthesis_window
            .update(cx, |s, cx| s.set_selected_value(&size, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn set_gate_threshold_mode(
        &mut self,
        mode: GateThresholdMode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editable_select(SelectField::GateThresholdMode, cx) {
            return;
        }
        self.vm.update(cx, |m, _| {
            m.draft.gate_threshold_mode = mode;
            m.clear_feedback();
        });
        self.selects
            .gate_threshold_mode
            .update(cx, |s, cx| s.set_selected_value(&mode, window, cx));
        self.finish_edit(window, cx);
    }

    pub(super) fn refresh_choices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let prefs = self.model(cx).preferences;
        let resolved_backend = self.resolved_backend(cx);
        let draft = self.draft(cx).clone();

        self.selects.backend.update(cx, |s, cx| {
            s.set_items(fields::backend_choices(&prefs), window, cx);
            s.set_selected_value(&draft.backend, window, cx);
        });
        for slot in DeviceSlot::ALL {
            let current = draft.device(slot).to_string();
            let select = self.selects.device_mut(slot);
            select.items = device_display_items(&select.discovered, &current);
            let choices = fields::device_choices(
                slot,
                &select.items,
                &prefs,
                resolved_backend,
                select.missing.as_deref(),
            );
            select.state.update(cx, |s, cx| {
                s.set_items(choices, window, cx);
                s.set_selected_value(&current, window, cx);
            });
        }
        self.selects.sample_rate.update(cx, |s, cx| {
            s.set_items(fields::sample_rate_choices(draft.sample_rate), window, cx);
            s.set_selected_value(&draft.sample_rate, window, cx);
        });
        self.selects.pitch_unit.update(cx, |s, cx| {
            s.set_items(fields::pitch_unit_choices(&prefs), window, cx);
            s.set_selected_value(&draft.pitch_unit, window, cx);
        });
        self.selects.math_precision.update(cx, |s, cx| {
            s.set_items(fields::math_precision_choices(&prefs), window, cx);
            s.set_selected_value(&draft.math_precision, window, cx);
        });
        self.selects.stft_mode.update(cx, |s, cx| {
            s.set_selected_value(&draft.stft_mode, window, cx);
        });
        self.selects.pitch_algorithm.update(cx, |s, cx| {
            s.set_items(fields::pitch_algorithm_choices(&prefs), window, cx);
            s.set_selected_value(&draft.pitch_algorithm, window, cx);
        });
        self.selects.psola_pitch_estimator.update(cx, |s, cx| {
            s.set_items(fields::pitch_estimator_choices(&prefs), window, cx);
            s.set_selected_value(&draft.psola_pitch_estimator, window, cx);
        });
        self.selects.analysis_window.update(cx, |s, cx| {
            s.set_items(
                fields::analysis_window_choices(draft.analysis_window),
                window,
                cx,
            );
            s.set_selected_value(&draft.analysis_window, window, cx);
        });
        self.selects.synthesis_window.update(cx, |s, cx| {
            s.set_items(
                fields::synthesis_window_choices(draft.analysis_window, draft.synthesis_window),
                window,
                cx,
            );
            s.set_selected_value(&draft.synthesis_window, window, cx);
        });
        self.selects.psola_analysis_window.update(cx, |s, cx| {
            s.set_items(
                fields::analysis_window_choices(draft.psola_analysis_window),
                window,
                cx,
            );
            s.set_selected_value(&draft.psola_analysis_window, window, cx);
        });
        self.selects.psola_synthesis_window.update(cx, |s, cx| {
            s.set_items(
                fields::synthesis_window_choices(
                    draft.psola_analysis_window,
                    draft.psola_synthesis_window,
                ),
                window,
                cx,
            );
            s.set_selected_value(&draft.psola_synthesis_window, window, cx);
        });
        self.selects.gate_threshold_mode.update(cx, |s, cx| {
            s.set_items(fields::gate_threshold_mode_choices(&prefs), window, cx);
            s.set_selected_value(&draft.gate_threshold_mode, window, cx);
        });
    }

    pub(super) fn reset_device_choices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, _| {
            for slot in DeviceSlot::ALL {
                m.draft.set_device(slot, String::new());
            }
        });
        for slot in DeviceSlot::ALL {
            let select = self.selects.device_mut(slot);
            select.discovered.clear();
            select.items = device_display_items(&select.discovered, "");
            select.missing = None;
        }
        self.refresh_choices(window, cx);
    }

    pub(super) fn resolved_backend(&self, cx: &App) -> BackendKind {
        self.vm.read(cx).resolved_backend()
    }
}
