use super::*;
use gpui_kit::base::TestSupportExt as _;

impl SettingsView {
    pub(super) fn apply_discovery_selects(
        &mut self,
        result: DiscoveryResult,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok((choices, _rates)) = result {
            let prefs = self.model(cx).preferences;
            let draft = self.draft(cx).clone();
            for (slot, discovered) in [
                (DeviceSlot::Input, choices.inputs),
                (DeviceSlot::Output, choices.outputs.clone()),
                (DeviceSlot::Preview, choices.outputs),
            ] {
                let current = draft.device(slot).to_string();
                let used = slot == DeviceSlot::Input || choices.resolved == BackendKind::Cpal;
                let missing = (used
                    && !current.is_empty()
                    && !crate::gui::model::device_listed(&current, &discovered, choices.resolved))
                .then(|| current.clone());
                if missing.is_some() {
                    self.vm.update(cx, |m, _| {
                        m.device_error = crate::gui::model::DeviceWarning::Missing.message().into();
                    });
                }
                let items = super::controls::device_display_items(&discovered, &current);
                let select = self.selects.device_mut(slot);
                select.discovered = discovered;
                select.missing = missing.clone();
                select.items = items.clone();
                let labeled = fields::device_choices(
                    slot,
                    &items,
                    &prefs,
                    choices.resolved,
                    missing.as_deref(),
                );
                select.state.update(cx, |s, cx| {
                    s.set_items(labeled, window, cx);
                    s.set_selected_value(&current, window, cx);
                });
            }
        }
    }

    pub(super) fn render_devices(
        &self,
        owner: Entity<Self>,
        window: &Window,
        cx: &App,
    ) -> AnyElement {
        let m = self.model(cx);
        let s = self.vm.read(cx);
        let t = |key: &str| m.text(key);
        let kind = s.resolved_backend();
        let mut body = div()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap_3()
            .child(self.render_select(SelectField::Device(DeviceSlot::Input), cx));
        if kind == BackendKind::Cpal {
            body = body
                .child(self.render_select(SelectField::Device(DeviceSlot::Output), cx))
                .child(self.render_select(SelectField::Device(DeviceSlot::Preview), cx));
        }
        body = body.child(self.render_select(SelectField::SampleRate, cx));
        if let Some(rates) = &s.rates {
            if kind == BackendKind::Cpal {
                body = body
                    .child(format!(
                        "{}: {}",
                        t("入力デバイスの対応レート"),
                        format_rates(&rates.input)
                    ))
                    .child(format!(
                        "{}: {}",
                        t("出力デバイスの対応レート"),
                        format_rates(&rates.output)
                    ));
            }
            body = body.child(format!(
                "{}: {}",
                t("変換なしで使える共通レート"),
                format_rates(&rates.common)
            ));
            let rate = s.draft.sample_rate;
            if !rates.common.contains(&rate) {
                body = body.child(t(if kind == BackendKind::Cpal {
                    "標準バックエンドでは非対応レートを自動リサンプリングします（わずかに遅延が増えます）。"
                } else {
                    "選択中のサンプルレートには対応していません。"
                }));
            }
            let input = s.draft.input_channel;
            let selected = &s.draft.output_channels;
            let required = selected.iter().copied().max().unwrap_or(1);
            let at_rate: Vec<_> = rates
                .channels
                .iter()
                .filter(|l| l.sample_rate == rate)
                .collect();
            let rate_available = !at_rate.is_empty();
            let max_inputs = at_rate.iter().map(|l| l.input).max().unwrap_or(0);
            let max_outputs = at_rate.iter().map(|l| l.output).max().unwrap_or(0);
            let inputs = at_rate
                .iter()
                .filter(|l| l.output >= required)
                .map(|l| l.input)
                .max()
                .unwrap_or(0);
            let outputs = at_rate
                .iter()
                .filter(|l| l.input >= input)
                .map(|l| l.output)
                .max()
                .unwrap_or(0);
            let selectable_inputs = if inputs > 0 { inputs } else { max_inputs };
            let selectable_outputs = if outputs > 0 { outputs } else { max_outputs };
            let mut input_choices: Vec<usize> = (1..=selectable_inputs).collect();
            if input > 0 && !input_choices.contains(&input) {
                input_choices.push(input);
                input_choices.sort_unstable();
            }
            let mut input_buttons = div().flex().flex_wrap().gap_2();
            for channel in input_choices {
                let owner = owner.clone();
                let label = if channel > selectable_inputs {
                    format!("{channel}ch{}", t("（利用不可）"))
                } else {
                    format!("{channel}ch")
                };
                input_buttons = input_buttons.child(
                    Button::new(SharedString::from(format!("input-channel:{channel}")))
                        .label(label)
                        .selected(input == channel)
                        .disabled(m.transport_locked() || s.pending())
                        .on_click(move |_, w, cx| {
                            owner.update(cx, |v, cx| v.set_input_channel(channel, w, cx))
                        }),
                );
            }
            body = body
                .child(t("入力チャンネル（1つ選択）"))
                .child(input_buttons);
            let mut choices = (1..=selectable_outputs)
                .chain(selected.iter().copied())
                .collect::<Vec<_>>();
            choices.sort_unstable();
            choices.dedup();
            let mut output_buttons = div().flex().flex_wrap().gap_2();
            for channel in choices {
                let owner = owner.clone();
                let mut next = selected.clone();
                if selected.contains(&channel) {
                    next.retain(|n| *n != channel);
                } else {
                    next.push(channel);
                }
                next.sort_unstable();
                let label = if channel > selectable_outputs {
                    format!("{channel}ch{}", t("（利用不可）"))
                } else {
                    format!("{channel}ch")
                };
                output_buttons = output_buttons.child(
                    Button::new(SharedString::from(format!("output-channel:{channel}")))
                        .label(label)
                        .selected(selected.contains(&channel))
                        .disabled(m.transport_locked() || s.pending())
                        .on_click(move |_, w, cx| {
                            owner.update(cx, |v, cx| v.set_output_channels(next.clone(), w, cx))
                        }),
                );
            }
            body = body
                .child(t("出力チャンネル（複数選択可）"))
                .child(output_buttons);
            if selected.is_empty() {
                body = body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t("出力チャンネルを1つ以上選択してください。")),
                );
            }
            if !rate_available {
                body = body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t(
                            "このサンプルレートで利用できる入出力チャンネルがありません。",
                        )),
                );
            } else if input > inputs || selected.iter().any(|n| *n > outputs) {
                body = body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t(
                        "選択中のチャンネルはこのデバイスで利用できません。選び直してください。",
                    )),
                );
            }
        } else if !s.device_error.is_empty() {
            body = body.child(
                div()
                    .id("device-discovery-failed")
                    .test_support()
                    .child(t("対応レートを取得できませんでした。")),
            );
        } else if s.discovery_deferred.is_some() {
            body = body.child(t("音声を停止すると対応レートとチャンネルを確認できます。"));
        } else if s.operation == Some(Operation::Discover) {
            body = body.child(
                div()
                    .id("device-discovery-pending")
                    .test_support()
                    .child(t("デバイス情報を確認中…")),
            );
        } else if kind == BackendKind::Asio && s.draft.device.is_empty() {
            body = body.child(div().id("device-select-hint").test_support().child(t(
                "入出力デバイスを選ぶと対応レートとチャンネルを表示します。",
            )));
        }
        let refresh = owner.clone();
        body = body
            .child(
                Button::new("refresh-devices")
                    .label(t("デバイス一覧を更新"))
                    .disabled(m.transport_locked() || s.pending())
                    .on_click(move |_, _, cx| refresh.update(cx, |v, cx| v.discover(cx))),
            )
            .child(self.details_disclosure(Section::Devices, owner, window, cx));
        body.into_any_element()
    }
}

fn format_rates(rates: &[u32]) -> String {
    if rates.is_empty() {
        return "—".into();
    }
    format!(
        "{} Hz",
        rates
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    )
}
