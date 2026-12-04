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
mod voice;
use crate::gui::{
    draft::{
        DeviceSlot, DraftError, EqBandField, EqKind, ErrorField, GateThresholdMode, Generation,
        NumberField, PitchUnit, ResetTarget, SelectField, SettingsDraft, ToggleField, UiMode,
    },
    layout,
    model::{self, AppModel},
    plots,
    preferences::{Language, Section},
};
use crate::{
    backend::{self, BackendKind},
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
use std::collections::{BTreeMap, BTreeSet};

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
    model: Entity<AppModel>,
    base: Options,
    draft: SettingsDraft,
    expanded_details: BTreeSet<Section>,
    selects: SelectControls,
    numbers: BTreeMap<NumberField, NumberControl>,
    _select_subscriptions: Vec<Subscription>,
    _observe: Subscription,
    handle: AnyWindowHandle,
    generation: Generation,
    operation: Option<Operation>,
    discovery_deferred: Option<u64>,
    discard_target: CloseTarget,
    close: CloseTarget,
    error: Option<DraftError>,
    device_error: String,
    notice: String,
    rates: Option<backend::DeviceSampleRates>,
    rate_source: Option<model::DiscoveredRates>,
    observed: ObservedModel,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ObservedModel {
    language: Language,
    section: Section,
    active: bool,
    busy: bool,
    saving: bool,
    closing: bool,
    quit_requested: bool,
    quit_epoch: u64,
    auto_backend: BackendKind,
}

impl ObservedModel {
    fn capture(model: &AppModel) -> Self {
        Self {
            language: model.preferences.language,
            section: model.preferences.section,
            active: model.active,
            busy: model.busy,
            saving: model.saving,
            closing: model.closing,
            quit_requested: model.quit_requested,
            quit_epoch: model.quit_epoch(),
            auto_backend: model.resolve_backend(BackendKind::Auto),
        }
    }

    fn locked(&self) -> bool {
        self.active || self.busy || self.saving || self.closing || self.quit_requested
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Save,
    Discover,
}

impl SettingsView {
    fn pending(&self) -> bool {
        self.operation.is_some()
    }

    pub fn new(
        model: Entity<AppModel>,
        options: Options,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let draft = SettingsDraft::from_options(&options);
        let handle = window.window_handle();
        let observe = cx.observe(&model, move |view, model, cx| {
            let snapshot = ObservedModel::capture(model.read(cx));
            let language_changed = view.observed.language != snapshot.language;
            let section_changed = view.observed.section != snapshot.section;
            let backend_changed = view.observed.auto_backend != snapshot.auto_backend;
            let model_changed = view.observed != snapshot;
            let resume_close = view.close != CloseTarget::None
                && !view.pending()
                && !snapshot.busy
                && !snapshot.closing;
            if view
                .discovery_deferred
                .is_some_and(|epoch| epoch != snapshot.quit_epoch)
            {
                view.discovery_deferred = None;
            }
            let resume_discover =
                view.discovery_deferred == Some(snapshot.quit_epoch) && !snapshot.locked();
            if !model_changed && !resume_close && !resume_discover {
                return;
            }
            view.observed = snapshot;
            let weak = cx.weak_entity();
            cx.notify();
            cx.defer(move |cx| {
                let _ = handle.update(cx, |_, window, cx| {
                    let _ = weak.update(cx, |view, cx| {
                        if language_changed || section_changed {
                            view.discard_target = CloseTarget::None;
                        }
                        if language_changed || backend_changed {
                            view.refresh_choices(window, cx);
                        }
                        if view.close != CloseTarget::None
                            && !view.pending()
                            && !view.model.read(cx).busy
                            && !view.model.read(cx).closing
                        {
                            view.save(view.close, cx);
                        } else if view.discovery_deferred == Some(view.model.read(cx).quit_epoch())
                            && !view.model.read(cx).transport_locked()
                        {
                            view.discover(cx);
                        }
                    });
                    window.refresh();
                });
            });
        });
        let observed = ObservedModel::capture(model.read(cx));
        let prefs = model.read(cx).preferences;
        let (selects, select_subscriptions) =
            Self::build_selects(&draft, &prefs, observed.auto_backend, window, cx);
        let mut this = Self {
            observed,
            model,
            base: options,
            draft,
            expanded_details: BTreeSet::new(),
            selects,
            numbers: BTreeMap::new(),
            _select_subscriptions: select_subscriptions,
            _observe: observe,
            handle: window.window_handle(),
            generation: Generation::default(),
            operation: None,
            discovery_deferred: None,
            discard_target: CloseTarget::None,
            close: CloseTarget::None,
            error: None,
            device_error: String::new(),
            notice: String::new(),
            rates: None,
            rate_source: None,
        };
        for field in this.draft.number_fields() {
            let control = this.create_number_control(field, window, cx);
            this.numbers.insert(field, control);
        }
        this.refresh_choices(window, cx);
        this
    }

    fn finish_close(
        &mut self,
        target: CloseTarget,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        self.close = CloseTarget::None;
        match target {
            CloseTarget::None => {}
            CloseTarget::Application => {
                self.model.update(cx, |m, cx| m.discard_and_quit(cx));
            }
            CloseTarget::Settings => {
                self.generation.advance();
                self.model.update(cx, |m, cx| {
                    m.settings = None;
                    cx.notify();
                });
                if let Some(window) = window {
                    window.remove_window();
                } else {
                    let handle = self.handle;
                    cx.defer(move |cx| {
                        _ = handle.update(cx, |_, window, _| window.remove_window());
                    });
                }
            }
        }
    }
    fn discard_and_close(&mut self, cx: &mut Context<Self>) {
        if self.pending() || self.model.read(cx).shutting_down() {
            return;
        }
        self.finish_close(self.discard_target, None, cx);
        cx.notify();
    }

    pub fn quit_candidate(
        &self,
        preferences: crate::gui::preferences::Preferences,
    ) -> Result<Options, String> {
        self.draft
            .to_options()
            .map_err(|error| error.format(&preferences, self.draft.pitch_unit))
    }

    pub(in crate::gui) fn quit_rates(&self) -> Option<model::DiscoveredRates> {
        self.rate_source.clone()
    }

    pub fn close_requested(&mut self, cx: &mut Context<Self>) {
        self.save(CloseTarget::Settings, cx);
    }

    pub fn save(&mut self, target: CloseTarget, cx: &mut Context<Self>) {
        if target == CloseTarget::Application {
            let model = self.model.clone();
            cx.defer(move |cx| model.update(cx, |m, cx| m.request_quit(cx)));
            return;
        }
        if self.model.read(cx).shutting_down() {
            return;
        }
        if self.operation == Some(Operation::Save) {
            if target == CloseTarget::Settings {
                self.close = target;
            } else {
                self.notice = self.model.read(cx).text("設定を保存しています…");
                cx.notify();
            }
            return;
        }
        let options = match self.draft.to_options() {
            Ok(options) => options,
            Err(error) => {
                self.save_failed(error, target, cx);
                return;
            }
        };
        if target == CloseTarget::Settings && self.model.read(cx).close_matches(&options) {
            self.finish_close(target, None, cx);
            return;
        }
        if self.pending() || self.model.read(cx).busy {
            self.save_failed(
                DraftError::plain("デバイスの確認が終わってから保存してください。"),
                target,
                cx,
            );
            return;
        }
        let plan = self.model.update(cx, |m, cx| {
            let result = m.normal_save(options, self.rate_source.as_ref());
            cx.notify();
            result
        });
        let plan = match plan {
            Ok(plan) => plan,
            Err(error) => {
                self.save_failed(error, target, cx);
                return;
            }
        };
        self.close = target;
        self.error = None;
        self.discard_target = CloseTarget::None;
        self.notice.clear();
        self.operation = Some(Operation::Save);
        let model = self.model.clone();
        let path = model.read(cx).path.clone();
        let write = model
            .read(cx)
            .write_needed(&plan.options, model.read(cx).preferences);
        let generation = self.generation.advance();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let mut plan = plan;
            let validation = if let Some(ticket) = plan.device_operation.take() {
                let worker_ticket = ticket.clone();
                let (checked_plan, validation) = executor
                    .spawn(async move {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            plan.validate_device()
                        }))
                        .unwrap_or_else(|_| Err("デバイスの確認が中断されました。".into()));
                        worker_ticket.complete();
                        (plan, result)
                    })
                    .await;
                plan = checked_plan;
                let continue_save = model.update(cx, |m, cx| {
                    let ordinary = m.finish_device_operation(&ticket, None);
                    m.disk_pending = ordinary && validation.is_ok();
                    if !ordinary {
                        m.saving = false;
                    }
                    cx.notify();
                    ordinary
                });
                if !continue_save {
                    _ = this.update(cx, |v, cx| {
                        if v.generation.accepts(generation) {
                            v.operation = None;
                            v.close = CloseTarget::None;
                            cx.notify();
                        }
                    });
                    return;
                }
                validation
            } else {
                Ok(())
            };
            let disk = match validation {
                Ok(()) => {
                    executor
                        .spawn(async move {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                plan.execute(path, write)
                            }))
                            .unwrap_or_else(|_| Err("設定の保存が中断されました。".into()))
                        })
                        .await
                }
                Err(error) => Err(error),
            };
            let written = match disk {
                Ok(written) => written,
                Err(error) => {
                    model.update(cx, |m, cx| {
                        m.saving = false;
                        m.disk_pending = false;
                        m.report(&error, cx);
                    });
                    _ = this.update(cx, |v, cx| {
                        if v.generation.accepts(generation) {
                            v.operation = None;
                            v.save_failed(DraftError::plain(error), v.close, cx);
                        }
                    });
                    return;
                }
            };
            let (options, published, mut message) = model.update(cx, |m, cx| {
                let result = m.saved_on_disk(written);
                cx.notify();
                result
            });
            _ = this.update(cx, |v, cx| {
                if v.generation.accepts(generation) {
                    v.base = options;
                    v.notice = message.clone();
                    cx.notify();
                }
            });
            if let Some(published) = published {
                loop {
                    executor.timer(std::time::Duration::from_millis(10)).await;
                    if let Some((result, terminal)) = published.run.apply_result(published.revision)
                    {
                        let updated = model.update(cx, |m, _| {
                            if result.switching {
                                m.text("設定を切り替え中…")
                            } else if result.applied {
                                let mut text = if result.active_samples != result.previous_samples {
                                    let scale = 1000.0 / f64::from(result.rate);
                                    format!(
                                        "{} ({}: {:.2} → {:.2} ms)",
                                        m.text("設定を反映しました。"),
                                        m.text("DSP遅延"),
                                        result.previous_samples as f64 * scale,
                                        result.active_samples as f64 * scale
                                    )
                                } else {
                                    m.text("設定を反映しました。")
                                };
                                if let Some(reason) = &result.reason {
                                    text.push_str(&format!(" {}", m.text(reason)));
                                }
                                text
                            } else {
                                let mut text =
                                    m.text("設定を保存しました（次回の開始時から反映されます）。");
                                if let Some(reason) = &result.reason {
                                    text.push_str(&format!(" {}", m.text(reason)));
                                }
                                text
                            }
                        });
                        if updated != message {
                            message = updated;
                            model.update(cx, |m, cx| {
                                m.apply_notice = message.clone();
                                cx.notify();
                            });
                            _ = this.update(cx, |v, cx| {
                                if v.generation.accepts(generation) {
                                    v.notice = message.clone();
                                    cx.notify();
                                }
                            });
                        }
                        if terminal {
                            break;
                        }
                    }
                }
            }
            model.update(cx, |m, cx| {
                m.saving = false;
                cx.notify();
            });
            _ = this.update(cx, |v, cx| {
                if v.generation.accepts(generation) {
                    v.operation = None;
                    v.finish_close(v.close, None, cx);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn report_quit_error(&mut self, error: String, cx: &mut Context<Self>) {
        self.save_failed(DraftError::plain(error), CloseTarget::Application, cx);
    }

    fn save_failed(&mut self, error: DraftError, target: CloseTarget, cx: &mut Context<Self>) {
        self.error = Some(error);
        self.discard_target = target;
        self.close = CloseTarget::None;
        cx.notify();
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

impl SettingsView {
    fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        let changed = self.model.update(cx, |m, cx| {
            if m.dsp_locked() || m.preferences.section == section {
                return false;
            }
            m.preferences.section = section;
            m.quit_save_failed = false;
            cx.notify();
            true
        });
        if changed {
            self.discard_target = CloseTarget::None;
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let model = self.model.read(cx);
        let section = model.preferences.section;
        let locked = model.busy || model.saving || model.shutting_down() || self.pending();
        let t = |s: &str| model.text(s);
        let p = crate::gui::theme::palette(cx);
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
            let enabled = self.draft.toggle(field);
            let hpf = if item == Section::InputEq && self.draft.rumble_filter {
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

        let error = self.error_text(cx);
        let notice = self.notice.clone();
        let save = t("設定を保存");
        let hint = t(if model.info.phase == "running" {
            "保存すると反映されます（デバイス設定や一部の変更には停止が必要です）。"
        } else {
            "音声の開始・停止が終わってから保存してください。"
        });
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
            .when(model.active && section == Section::Voice, |body| {
                body.child(div().text_size(px(12.)).child(t("動作中に設定を切り替えると、一瞬音が途切れたりモニターの遅れが変わったりすることがあります。")))
            })
            .when(!error.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(error),
                )
            })
            .when(!self.device_error.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t(&self.device_error)),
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
                    .when(self.discard_target != CloseTarget::None, |row| {
                        row.child(
                            Button::new("discard-settings")
                                .label(t(if self.discard_target == CloseTarget::Application {
                                    "変更を破棄して終了"
                                } else {
                                    "変更を破棄して閉じる"
                                }))
                                .disabled(self.pending() || model.shutting_down())
                                .on_click(cx.listener(|v, _, _, cx| v.discard_and_close(cx))),
                        )
                    })
                    .child(if model.active { hint } else { String::new() }),
            )
    }
}

pub fn window_options() -> WindowOptions {
    layout::window_options("設定 / Settings", 1080., 780., 820., 520.)
}
