mod controls;
mod deesser;
mod details;
mod devices;
mod eq;
mod fields;
mod numbers;
mod overview;
mod presentation;
#[cfg(all(test, feature = "desktop-tests"))]
mod tests;
mod view_model;
mod voice;

pub use view_model::{Operation, SettingsModel};

use crate::gui::{
    draft::{
        DeviceSlot, DraftError, EqBandField, EqKind, GateThresholdMode, NumberField, PitchUnit,
        ResetTarget, SelectField, SettingsDraft, ToggleField, UiMode,
    },
    layout,
    model::{self, AppModel},
    plots,
    preferences::Section,
};
use crate::{
    backend::BackendKind,
    cli::Options,
    pitch::{MathPrecision, PitchAlgorithm, PitchEstimator, StftMode},
};
use fields::Choice;
use gpui_kit::base::{TestSupportExt as _, TestTextExt as _};
use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        input::{InputEvent, InputState, NumberInput, NumberInputEvent, StepAction},
        select::{Select, SelectEvent, SelectState},
        slider::{Slider, SliderEvent, SliderState, SliderValue},
        Disableable, Selectable, Sizable,
    },
    prelude::FluentBuilder,
    *,
};
use std::collections::BTreeMap;
use view_model::{DiscoveryResult, ObservedModel};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CloseTarget {
    None,
    Settings,
    Application,
}

struct DeviceSelect {
    state: Entity<SelectState<Vec<Choice<String>>>>,
    /// Display list: empty choice, discovered names, and an optional missing current.
    items: Vec<String>,
    /// Raw names returned by the last successful discovery (no empty/missing entries).
    discovered: Vec<String>,
    missing: Option<String>,
}

struct SelectControls {
    backend: Entity<SelectState<Vec<Choice<BackendKind>>>>,
    input_device: DeviceSelect,
    output_device: DeviceSelect,
    preview_device: DeviceSelect,
    sample_rate: Entity<SelectState<Vec<Choice<u32>>>>,
    pitch_unit: Entity<SelectState<Vec<Choice<PitchUnit>>>>,
    math_precision: Entity<SelectState<Vec<Choice<MathPrecision>>>>,
    pitch_algorithm: Entity<SelectState<Vec<Choice<PitchAlgorithm>>>>,
    stft_mode: Entity<SelectState<Vec<Choice<StftMode>>>>,
    psola_pitch_estimator: Entity<SelectState<Vec<Choice<PitchEstimator>>>>,
    analysis_window: Entity<SelectState<Vec<Choice<usize>>>>,
    synthesis_window: Entity<SelectState<Vec<Choice<usize>>>>,
    psola_analysis_window: Entity<SelectState<Vec<Choice<usize>>>>,
    psola_synthesis_window: Entity<SelectState<Vec<Choice<usize>>>>,
    gate_threshold_mode: Entity<SelectState<Vec<Choice<GateThresholdMode>>>>,
}

impl SelectControls {
    fn device(&self, slot: DeviceSlot) -> &DeviceSelect {
        match slot {
            DeviceSlot::Input => &self.input_device,
            DeviceSlot::Output => &self.output_device,
            DeviceSlot::Preview => &self.preview_device,
        }
    }

    fn device_mut(&mut self, slot: DeviceSlot) -> &mut DeviceSelect {
        match slot {
            DeviceSlot::Input => &mut self.input_device,
            DeviceSlot::Output => &mut self.output_device,
            DeviceSlot::Preview => &mut self.preview_device,
        }
    }
}

struct NumberControl {
    input: Entity<InputState>,
    slider: Option<Entity<SliderState>>,
    slider_focus: Option<FocusHandle>,
    _subscriptions: Vec<Subscription>,
}

pub struct SettingsView {
    pub(super) vm: Entity<SettingsModel>,
    selects: SelectControls,
    numbers: BTreeMap<NumberField, NumberControl>,
    _select_subscriptions: Vec<Subscription>,
    _observe_vm: Subscription,
    /// Widget-sync snapshot of observed host/app state.
    widget_observed: ObservedModel,
    applied_discovery_seq: u64,
}

impl SettingsView {
    pub fn new(vm: Entity<SettingsModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (draft, prefs, observed) = {
            let m = vm.read(cx);
            (m.draft.clone(), m.model.read(cx).preferences, m.observed)
        };
        let (selects, select_subscriptions) =
            Self::build_selects(&draft, &prefs, observed.auto_backend, window, cx);
        let observe_vm = cx.observe(&vm, move |view, model, cx| {
            let snapshot = model.read(cx).observed;
            let language_changed = view.widget_observed.language != snapshot.language;
            let backend_changed = view.widget_observed.auto_backend != snapshot.auto_backend;
            let discovery_seq = model.read(cx).discovery_seq;
            let pending = (discovery_seq != view.applied_discovery_seq)
                .then(|| model.read(cx).pending_discovery.clone())
                .flatten();
            view.widget_observed = snapshot;
            let handle = model.read(cx).handle;
            let weak = cx.weak_entity();
            cx.notify();
            if !language_changed && !backend_changed && pending.is_none() {
                return;
            }
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |view, cx| {
                        if language_changed || backend_changed {
                            view.refresh_choices(window, cx);
                        }
                        if let Some(result) = pending {
                            view.applied_discovery_seq = discovery_seq;
                            view.apply_discovery_selects(result, window, cx);
                            view.vm.update(cx, |m, _| {
                                m.pending_discovery = None;
                            });
                        }
                    });
                    window.refresh();
                });
            });
        });
        let mut this = Self {
            vm: vm.clone(),
            selects,
            numbers: BTreeMap::new(),
            _select_subscriptions: select_subscriptions,
            _observe_vm: observe_vm,
            widget_observed: observed,
            applied_discovery_seq: 0,
        };
        for field in draft.number_fields() {
            let control = this.create_number_control(field, window, cx);
            this.numbers.insert(field, control);
        }
        this.refresh_choices(window, cx);
        this
    }

    pub(super) fn model<'a>(&'a self, cx: &'a App) -> &'a AppModel {
        self.vm.read(cx).model.read(cx)
    }

    pub(super) fn draft<'a>(&'a self, cx: &'a App) -> &'a SettingsDraft {
        &self.vm.read(cx).draft
    }

    pub(super) fn pending(&self, cx: &App) -> bool {
        self.vm.read(cx).pending()
    }

    pub fn close_requested(&mut self, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, cx| m.close_requested(cx));
    }

    pub fn save(&mut self, target: CloseTarget, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, cx| m.save(target, cx));
    }

    pub fn discover(&mut self, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, cx| m.discover(cx));
    }

    pub fn discard_and_close(&mut self, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, cx| m.discard_and_close(cx));
    }

    #[allow(dead_code)]
    pub fn report_quit_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, cx| m.report_quit_error(error, cx));
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn options(&self, cx: &App) -> Result<Options, crate::gui::draft::DraftError> {
        self.vm.read(cx).options()
    }

    /// Apply discovery payload to model state and device select widgets (tests + View sync).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn apply_discovery(
        &mut self,
        result: DiscoveryResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.vm.update(cx, |m, cx| {
            m.apply_discovery_state(&result);
            m.publish_host(cx);
        });
        self.apply_discovery_selects(result, window, cx);
    }

    #[allow(dead_code)]
    pub(super) fn error_text(&self, cx: &App) -> String {
        self.vm.read(cx).error_text(cx)
    }

    fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        self.vm.update(cx, |m, cx| m.select_section(section, cx));
    }
}

fn primary_toggle(section: Section) -> ToggleField {
    match section {
        Section::InputEq => ToggleField::EqEnabled(EqKind::Input),
        Section::NoiseGate => ToggleField::NoiseGateEnabled,
        Section::Dereverb => ToggleField::DereverbEnabled,
        Section::Deesser => ToggleField::DeesserEnabled,
        Section::Compressor => ToggleField::CompressorEnabled,
        Section::PreConversionEq => ToggleField::EqEnabled(EqKind::PreConversion),
        Section::Voice => ToggleField::VoiceEnabled,
        Section::PostConversionEq => ToggleField::EqEnabled(EqKind::PostConversion),
        Section::AutoLevel => ToggleField::LevelEnabled,
        Section::PostCompressor => ToggleField::PostCompressorEnabled,
        Section::Limiter => ToggleField::LimiterEnabled,
        Section::Reverb => ToggleField::ReverbEnabled,
        Section::Overview | Section::Devices => unreachable!("expected a filter section"),
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = self.vm.read(cx);
        let model = s.model.read(cx);
        let section = model.preferences.section;
        let locked = model.busy || model.saving || model.shutting_down() || s.pending();
        let t = |key: &str| model.text(key);
        let p = crate::gui::theme::palette(cx);
        let draft = &s.draft;
        let device_error = s.device_error.clone();
        let notice = s.notice.clone();
        let discard_target = s.discard_target;
        let pending = s.pending();
        let error = s.error_text(cx);
        let nav_button = |item: Section, label: String| {
            Button::new(SharedString::from(format!("nav-{}", item.id())))
                .small()
                .flex_1()
                .min_w_0()
                .justify_start()
                .label(label)
                .selected(section == item)
                .disabled(model.dsp_locked())
                .on_click(cx.listener(move |v, _, _, cx| v.select_section(item, cx)))
        };
        let chain_label = t("処理順（入力 ↓ 出力）");
        let mut nav = div()
            .id("settings-navigation")
            .w(px(264.))
            .flex_shrink_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_1()
            .overflow_y_scroll()
            .child(nav_button(Section::Overview, t(Section::Overview.label())).flex_none())
            .child(nav_button(Section::Devices, t(Section::Devices.label())).flex_none())
            .child(
                div()
                    .border_t_1()
                    .border_color(p.border)
                    .mt_2()
                    .pt_2()
                    .text_size(px(12.))
                    .text_color(p.secondary)
                    .child(chain_label.clone())
                    .test_text(chain_label),
            );
        for (index, item) in Section::CHAIN.into_iter().enumerate() {
            let field = primary_toggle(item);
            let enabled = draft.toggle(field);
            let hpf = if item == Section::InputEq && draft.rumble_filter {
                " · HPF"
            } else {
                ""
            };
            nav = nav.child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .gap_1()
                    .child(nav_button(
                        item,
                        format!("{}  {}{hpf}", index + 1, t(item.label())),
                    ))
                    .child(
                        Button::new(SharedString::from(format!("chain-toggle:{}", field.id())))
                            .small()
                            .w(px(48.))
                            .flex_shrink_0()
                            .label(if enabled { "ON" } else { "OFF" })
                            .when(enabled, |button| button.primary())
                            .selected(enabled)
                            .disabled(!self.editable_toggle(field, cx))
                            .on_click(cx.listener(move |v, _, window, cx| {
                                v.set_toggle(field, !enabled, window, cx)
                            })),
                    ),
            );
        }

        let mut content = div()
            .id("settings-content")
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .overflow_y_scroll();
        let mut page = div()
            .id(SharedString::from(section.id()))
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .gap_3();
        match section {
            Section::Overview => content = overview::render(content, model, self, cx),
            Section::Devices => {
                page = page.child(div().text_lg().flex_shrink_0().child(t(section.label())));
                content = content.child(self.render_devices(cx.entity(), window, cx));
            }
            _ => {
                page = page.child(self.render_section_header(section, cx.entity(), cx));
                content = content.child(self.render_page(section, cx.entity(), window, cx));
            }
        }

        let save = t("設定を保存");
        let hint = t(if model.info.phase == "running" {
            "保存すると反映されます（デバイス設定や一部の変更には停止が必要です）。"
        } else {
            "音声の開始・停止が終わってから保存してください。"
        });
        let active = model.active;
        layout::surface(cx)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .gap_4()
                    .child(nav)
                    .child(page.child(content.test_support())),
            )
            .when(active && section == Section::Voice, |body| {
                body.child(div().text_size(px(12.)).child(t("動作中に設定を切り替えると、一瞬音が途切れたりモニターの遅れが変わったりすることがあります。")))
            })
            .when(!error.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(error),
                )
            })
            .when(!device_error.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t(&device_error)),
                )
            })
            .when(!notice.is_empty(), |body| body.child(t(&notice)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        Button::new("save-settings")
                            .primary()
                            .label(save)
                            .disabled(locked)
                            .on_click(cx.listener(|v, _, _, cx| v.save(CloseTarget::None, cx))),
                    )
                    .when(discard_target != CloseTarget::None, |row| {
                        row.child(
                            Button::new("discard-settings")
                                .label(t(if discard_target == CloseTarget::Application {
                                    "変更を破棄して終了"
                                } else {
                                    "変更を破棄して閉じる"
                                }))
                                .disabled(pending || model.shutting_down())
                                .on_click(cx.listener(|v, _, _, cx| v.discard_and_close(cx))),
                        )
                    })
                    .child(if active { hint } else { String::new() }),
            )
    }
}

pub fn window_options() -> WindowOptions {
    layout::window_options("設定 / Settings", 1080., 780., 820., 520.)
}

pub fn open_settings_window(
    app: Entity<AppModel>,
    options: Options,
    cx: &mut App,
) -> Result<AnyWindowHandle, String> {
    let epoch = app.read(cx).quit_epoch();
    let (handle, view) = gpui_kit::open_window(window_options(), cx, |window, cx| {
        let handle = window.window_handle();
        let vm = cx.new(|cx| SettingsModel::new(app.clone(), options.clone(), handle, cx));
        vm.update(cx, |m, cx| m.publish_host(cx));
        let view = cx.new(|cx| SettingsView::new(vm, window, cx));
        let weak = view.downgrade();
        window.on_window_should_close(cx, move |_, cx| {
            _ = weak.update(cx, |v, cx| v.close_requested(cx));
            false
        });
        view
    })
    .map_err(|e| e.to_string())?;
    let vm = view.read(cx).vm.clone();
    let app = app.clone();
    cx.defer(move |cx| {
        if app.read(cx).quit_epoch() == epoch {
            vm.update(cx, |m, cx| m.discover(cx));
        }
    });
    Ok(handle)
}
