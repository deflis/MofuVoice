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
                                div()
                                    .px_2()
                                    .py_1()
                                    .rounded_xl()
                                    .bg(crate::gui::theme::palette(cx).raised)
                                    .text_color(crate::gui::theme::palette(cx).accent)
                                    .child(t(if m.shutting_down() {
                                        "終了中"
                                    } else {
                                        crate::gui::model::phase_label(m.info.phase)
                                    })),
                            )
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
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .gap(px(6.))
                    .child(
                        Button::new("audio-toggle")
                            .when(!audio_busy, |b| b.primary())
                            .when(audio_busy, |b| b.secondary())
                            .w_full()
                            .h(px(46.))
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
                            })),
                    )
                    .child(
                        Button::new("mute-audio")
                            .w_full()
                            .h(px(38.))
                            .label(if m.muted {
                                format!("{} ({MUTE_HOTKEY_LABEL})", t("ミュート解除"))
                            } else {
                                format!("{} ({MUTE_HOTKEY_LABEL})", t("ミュート"))
                            })
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.toggle_mute(cx))
                            })),
                    ),
            )
            .when_some(m.hotkey_error.as_ref(), |body, _| {
                body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(t("ショートカット Ctrl+Shift+M を登録できませんでした。")),
                )
            })
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        Button::new("voice-settings")
                            .primary()
                            .label(t("声を調整する"))
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model
                                    .update(cx, |m, cx| m.open_settings(Some(Section::Voice), cx))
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
                        Button::new("spectrum")
                            .label(t("スペアナ"))
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.open_spectrum(cx))
                            })),
                    )
                    .child(
                        Button::new("settings")
                            .label(t("設定"))
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.open_settings(None, cx))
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
            .when_some(
                m.info.dsp_ms.zip(m.info.pitch_algorithm),
                |body, (ms, algorithm)| {
                    let algorithm = t(crate::gui::preferences::pitch_algorithm_name_label(
                        algorithm,
                    ));
                    body.child(format!("{algorithm} · {} {ms:.2} ms", t("DSP遅延")))
                },
            )
            .when(!m.apply_notice.is_empty(), |body| {
                body.child(m.apply_notice.clone())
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
            .when_some(start_guidance, |body, message| {
                body.child(t(if unsaved_draft && m.info.phase == "running" {
                    "未保存の設定変更があります。"
                } else {
                    message
                }))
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
                )
            })
            .child(div().child(format!(
                "{} Hz · {}{}",
                m.saved.sample_rate,
                m.saved.frames,
                t("サンプル")
            )))
            .when(!error_text.is_empty(), |body| {
                body.child(
                    div()
                        .text_color(crate::gui::theme::palette(cx).danger)
                        .child(error_text),
                )
            })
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
