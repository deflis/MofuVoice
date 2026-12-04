use crate::gui::{
    hotkey::MUTE_HOTKEY_LABEL,
    layout,
    model::AppModel,
    preferences::{Language, Section},
};
use gpui_kit::{
    component::{
        button::{Button, ButtonVariants},
        Disableable,
    },
    prelude::FluentBuilder,
    *,
};
pub struct MainView {
    model: Entity<AppModel>,
    _observe: Subscription,
    _appearance: Subscription,
}
impl MainView {
    pub fn new(model: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = crate::gui::theme::observe(window, cx);
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        Self {
            model,
            _observe: observe,
            _appearance: appearance,
        }
    }
}
impl Render for MainView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let m = self.model.read(cx);
        let t = |s: &str| m.text(s);
        let can_start = m.can_start(cx);
        let unsaved_draft = m.has_unsaved_audio_draft(cx);
        let start_guidance = m.start_blocked_message(cx);
        let audio_on = m.active;
        // Keep Stop clickable during opening so Session::stop can cancel a blocked driver open.
        // Only disable while stopping (or shut down / not startable).
        let audio_stopping = m.info.phase == "stopping";
        // Match React busy (running|stopping). Start was accent; Stop was default control.
        let audio_busy = audio_on || audio_stopping;
        let audio_toggle_disabled =
            m.shutting_down() || audio_stopping || if audio_on { false } else { !can_start };
        let error_text = if m.error.is_empty() {
            m.info.error.clone().unwrap_or_default()
        } else {
            m.error.clone()
        };
        let palette = crate::gui::theme::palette(cx);
        let (status_label, status_color) = if m.shutting_down() {
            (t("終了中"), palette.secondary)
        } else if m.info.phase == "running" {
            if m.muted {
                (t("ミュート中"), palette.warning)
            } else {
                (
                    t(crate::gui::model::phase_label(m.info.phase)),
                    palette.accent,
                )
            }
        } else if !error_text.is_empty() {
            (t("エラー"), palette.danger)
        } else {
            (
                t(crate::gui::model::phase_label(m.info.phase)),
                palette.secondary,
            )
        };
        let status_badge = div()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded(px(999.))
            .bg(palette.raised)
            .border_1()
            .border_color(status_color)
            .text_size(px(12.))
            .text_color(status_color)
            .child(div().size(px(7.)).rounded(px(999.)).bg(status_color))
            .child(status_label);

        let transport_button = Button::new("audio-toggle")
            .when(!audio_busy, |b| b.primary())
            .when(audio_busy, |b| b.secondary())
            .label(t(if audio_stopping {
                "停止中…"
            } else if audio_busy {
                "音声を停止"
            } else {
                "音声を開始"
            }))
            .disabled(audio_toggle_disabled)
            .on_click(cx.listener(|v, _, _, cx| {
                v.model.update(cx, |m, cx| {
                    if m.active {
                        m.stop(cx);
                    } else {
                        m.start(false, cx);
                    }
                })
            }));

        layout::surface(cx)
            .id("main-content")
            .overflow_y_scroll()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(div().text_xl().child(t("もふボイス")))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Button::new("language")
                                    .label(if m.preferences.language == Language::Ja {
                                        "English"
                                    } else {
                                        "日本語"
                                    })
                                    .disabled(m.dsp_locked())
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.model.update(cx, |m, cx| {
                                            if m.dsp_locked() {
                                                return;
                                            }
                                            m.preferences.language =
                                                m.preferences.language.toggle();
                                            m.quit_save_failed = false;
                                            cx.notify();
                                        })
                                    })),
                            )
                            .child(
                                Button::new("settings")
                                    .label(t("設定"))
                                    .disabled(m.shutting_down())
                                    .on_click(cx.listener(|v, _, _, cx| {
                                        v.model.update(cx, |m, cx| m.open_settings(None, cx))
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .p_3()
                    .rounded(px(8.))
                    .bg(palette.surface)
                    .border_1()
                    .border_color(palette.border)
                    .child(
                        div()
                            .flex()
                            .justify_between()
                            .items_center()
                            .gap_2()
                            .child(status_badge)
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(palette.muted)
                                    .child(format!("{} {MUTE_HOTKEY_LABEL}", t("ミュート"))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(div().flex_1().child(transport_button))
                            .child(
                                div().flex_1().child(
                                    Button::new("mute-audio")
                                        .label(if m.muted {
                                            t("ミュート解除")
                                        } else {
                                            t("ミュート")
                                        })
                                        .disabled(m.shutting_down())
                                        .on_click(cx.listener(|v, _, _, cx| {
                                            v.model.update(cx, |m, cx| m.toggle_mute(cx))
                                        })),
                                ),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div().flex_1().child(
                            Button::new("voice-settings")
                                .label(t("声を調整する"))
                                .disabled(m.shutting_down())
                                .on_click(cx.listener(|v, _, _, cx| {
                                    v.model.update(cx, |m, cx| {
                                        m.open_settings(Some(Section::Voice), cx)
                                    })
                                })),
                        ),
                    )
                    .child(
                        Button::new("spectrum")
                            .label(t("スペアナ"))
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.open_spectrum(cx))
                            })),
                    )
                    .child(
                        Button::new("log")
                            .label(t("ログ"))
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.open_log(cx))
                            })),
                    )
                    .child(
                        Button::new("inspect-audio")
                            .label(t("デバイス診断"))
                            .disabled(!can_start)
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.start(true, cx))
                            })),
                    ),
            )
            .when_some(start_guidance, |body, message| {
                body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .p_2()
                        .rounded(px(6.))
                        .bg(palette.surface)
                        .border_1()
                        .border_color(palette.warning)
                        .child(div().text_color(palette.warning).child(t(
                            if unsaved_draft && m.info.phase == "running" {
                                "未保存の設定変更があります。"
                            } else {
                                message
                            },
                        )))
                        .child(
                            Button::new("device-settings")
                                .label(t(if unsaved_draft {
                                    "設定を確認"
                                } else {
                                    "音声デバイスを設定"
                                }))
                                .disabled(m.shutting_down())
                                .on_click(cx.listener(move |v, _, _, cx| {
                                    v.model.update(cx, |m, cx| {
                                        m.open_settings(
                                            Some(if unsaved_draft {
                                                m.preferences.section
                                            } else {
                                                Section::Devices
                                            }),
                                            cx,
                                        )
                                    })
                                })),
                        ),
                )
            })
            .when(m.device_warning.is_some() && !unsaved_draft, |body| {
                body.child(
                    Button::new("refresh-saved-devices")
                        .label(t("音声デバイスを再検出"))
                        .disabled(m.transport_locked())
                        .on_click(cx.listener(|v, _, _, cx| {
                            v.model.update(cx, |m, cx| m.check_saved_devices(cx))
                        })),
                )
            })
            .when(!m.apply_notice.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(palette.secondary)
                        .child(m.apply_notice.clone()),
                )
            })
            .when_some(m.hotkey_error.as_ref(), |body, _| {
                body.child(
                    div()
                        .text_color(palette.danger)
                        .child(t("ショートカット Ctrl+Shift+M を登録できませんでした。")),
                )
            })
            .when(!error_text.is_empty(), |body| {
                body.child(div().text_color(palette.danger).child(error_text))
            })
            .when(
                m.quit_save_failed || (m.quit_requested && !m.closing && !m.quit_writing),
                |body| {
                    body.child(
                        Button::new("quit-without-saving")
                            .label(t("保存せず終了"))
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.discard_and_quit(cx))
                            })),
                    )
                },
            )
    }
}

pub fn window_options() -> WindowOptions {
    layout::window_options("もふボイス / MofuVoice", 480., 280., 420., 240.)
}

#[cfg(all(test, feature = "desktop-tests"))]
mod tests {
    use super::{window_options, AppModel, MainView};
    use gpui_kit::{AppContext, TestAppContext};

    #[gpui_kit::test]
    fn settings_button_restores_section_and_shortcuts_open_their_pages(cx: &mut TestAppContext) {
        use gpui_kit::test::TestWindowExt;

        let (main, model) = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::gui::theme::init(cx);
            let model = cx.new(|cx| {
                let options = crate::cli::Options {
                    backend: crate::backend::BackendKind::Asio,
                    ..Default::default()
                };
                AppModel::new(
                    options.clone(),
                    None,
                    std::path::PathBuf::new(),
                    crate::gui::preferences::Preferences::from_saved(
                        crate::gui_settings::UiPreferences {
                            language: Some("en".into()),
                            section: Some("inputEq".into()),
                        },
                    ),
                    cx,
                )
            });
            model.update(cx, |m, _| m.busy = true);
            let (main, _) = gpui_kit::open_window(window_options(), cx, |window, cx| {
                cx.new(|cx| MainView::new(model.clone(), window, cx))
            })
            .unwrap();
            (main, model)
        });
        main.update(cx, |_, window, cx| window.click("settings", cx))
            .unwrap();
        cx.run_until_parked();
        let settings = model.read_with(cx, |m, _| {
            assert_eq!(m.preferences.section, super::Section::InputEq);
            m.settings.as_ref().unwrap().0
        });

        main.update(cx, |_, window, cx| window.click("voice-settings", cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            model.read_with(cx, |m, _| m.preferences.section),
            super::Section::Voice
        );

        main.update(cx, |_, window, cx| window.click("device-settings", cx))
            .unwrap();
        cx.run_until_parked();
        model.update(cx, |m, _| {
            assert_eq!(m.preferences.section, super::Section::Devices);
            assert_eq!(m.settings.take().unwrap().0, settings);
        });
        settings
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        main.update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}
