use crate::gui::{
    hotkey::{CENSOR_HOTKEY_LABEL, MUTE_HOTKEY_LABEL},
    layout,
    model::{AppModel, TransportCommand},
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
const AUTO_RESIZE_FALLBACK_MAX_HEIGHT: f32 = 720.;
const AUTO_RESIZE_BOTTOM_MARGIN: f32 = 16.;
const LOGO_SVG_BYTES: &[u8] = include_bytes!("../../../assets/logo-wordmark.svg");
const LOGO_DISPLAY_WIDTH: f32 = 126.;
const LOGO_DISPLAY_HEIGHT: f32 = 46.;

fn logo_image() -> std::sync::Arc<Image> {
    static LOGO: std::sync::OnceLock<std::sync::Arc<Image>> = std::sync::OnceLock::new();
    LOGO.get_or_init(|| {
        std::sync::Arc::new(Image::from_bytes(ImageFormat::Svg, LOGO_SVG_BYTES.to_vec()))
    })
    .clone()
}

pub struct MainView {
    model: Entity<AppModel>,
    scroll_handle: ScrollHandle,
    last_content_height: Option<Pixels>,
    #[cfg(test)]
    last_auto_resized_height: Option<Pixels>,
    _observe: Subscription,
    _appearance: Subscription,
    _activation: Subscription,
}
impl MainView {
    pub fn new(model: Entity<AppModel>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let appearance = crate::gui::theme::observe(window, cx);
        let observe = cx.observe(&model, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |view, window, cx| {
            if !window.is_window_active() {
                view.model.update(cx, |m, cx| {
                    m.dispatch(TransportCommand::HoldCensorTone(false), cx)
                });
            }
        });
        Self {
            model,
            scroll_handle: ScrollHandle::new(),
            last_content_height: None,
            #[cfg(test)]
            last_auto_resized_height: None,
            _observe: observe,
            _appearance: appearance,
            _activation: activation,
        }
    }

    fn schedule_overflow_resize(&self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |view, cx| {
            let _ = view.update_in(cx, |this, window, cx| {
                this.resize_to_fit_overflow(window, cx);
            });
        })
        .detach();
    }

    fn resize_to_fit_overflow(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let viewport = window.viewport_size();
        let overflow = self.scroll_handle.max_offset().y;
        let content_height = viewport.height + overflow;
        let should_auto_resize = match self.last_content_height {
            None => true,
            Some(prev) => content_height > prev + px(1.),
        };
        self.last_content_height = Some(content_height);
        if !should_auto_resize {
            return;
        }

        let visible_bounds = window.display(cx).map(|display| display.visible_bounds());
        let client_bounds = window.bounds();
        let max_height = max_client_height_for_display(visible_bounds, client_bounds);

        if let Some(target_height) = compute_auto_resize_height(
            viewport.height,
            overflow,
            max_height,
            window.is_maximized(),
            window.is_fullscreen(),
        ) {
            #[cfg(test)]
            {
                self.last_auto_resized_height = Some(target_height);
            }
            window.resize(size(viewport.width, target_height));
        }
    }
}

fn max_client_height_for_display(
    visible_bounds: Option<Bounds<Pixels>>,
    client_bounds: Bounds<Pixels>,
) -> Pixels {
    let Some(visible_bounds) = visible_bounds.filter(|bounds| bounds.size.height > px(0.)) else {
        return px(AUTO_RESIZE_FALLBACK_MAX_HEIGHT);
    };
    let visible_bottom = visible_bounds.origin.y + visible_bounds.size.height;
    (visible_bottom - client_bounds.origin.y - px(AUTO_RESIZE_BOTTOM_MARGIN)).max(px(0.))
}

fn compute_auto_resize_height(
    viewport_height: Pixels,
    overflow: Pixels,
    max_height: Pixels,
    is_maximized: bool,
    is_fullscreen: bool,
) -> Option<Pixels> {
    if is_maximized || is_fullscreen {
        return None;
    }
    if overflow <= px(1.) {
        return None;
    }
    let target_height = (viewport_height + overflow + px(2.)).min(max_height);
    if target_height <= viewport_height + px(1.) {
        return None;
    }
    Some(target_height)
}
impl Render for MainView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.schedule_overflow_resize(window, cx);
        let m = self.model.read(cx);
        let t = |s: &str| m.text(s);
        let can_start = m.can_start(cx);
        let unsaved_draft = m.has_unsaved_audio_draft();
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
            .text_size(px(13.))
            .text_color(status_color)
            .child(div().size(px(8.)).rounded(px(999.)).bg(status_color))
            .child(status_label);

        let transport_button = primary_button(
            "audio-toggle",
            t(if audio_stopping {
                "停止中…"
            } else if audio_busy {
                "音声を停止"
            } else {
                "音声を開始"
            }),
        )
        .when(!audio_busy, |b| b.primary())
        .when(audio_busy, |b| b.secondary())
        .disabled(audio_toggle_disabled)
        .on_click(cx.listener(|v, _, _, cx| {
            v.model.update(cx, |m, cx| {
                if m.active {
                    m.dispatch(TransportCommand::Stop, cx);
                } else {
                    m.dispatch(TransportCommand::Start { inspect: false }, cx);
                }
            })
        }));

        let mute_label = if m.muted {
            t("ミュート解除")
        } else {
            t("ミュート")
        };

        layout::surface(cx)
            .id("main-content")
            .overflow_y_scroll()
            .track_scroll(&self.scroll_handle)
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .gap_2()
                    .child(
                        div().id("app-logo").flex().items_center().child(
                            img(logo_image())
                                .w(px(LOGO_DISPLAY_WIDTH))
                                .h(px(LOGO_DISPLAY_HEIGHT))
                                .object_fit(ObjectFit::Contain),
                        ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                header_button(
                                    "language",
                                    if m.preferences.language == Language::Ja {
                                        "English"
                                    } else {
                                        "日本語"
                                    },
                                )
                                .disabled(m.dsp_locked())
                                .on_click(cx.listener(
                                    |v, _, _, cx| {
                                        v.model.update(cx, |m, cx| {
                                            let language = m.preferences.language.toggle();
                                            m.set_language(language, cx);
                                        })
                                    },
                                )),
                            )
                            .child(
                                header_button("settings", t("設定"))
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
                    .p_4()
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
                                    primary_button("mute-audio", mute_label)
                                        .when(m.muted, |b| b.warning())
                                        .disabled(m.shutting_down())
                                        .on_click(cx.listener(|v, _, _, cx| {
                                            v.model.update(cx, |m, cx| {
                                                m.dispatch(TransportCommand::ToggleMute, cx)
                                            })
                                        })),
                                ),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|v, _, _, cx| {
                                            v.model.update(cx, |m, cx| {
                                                m.dispatch(
                                                    TransportCommand::HoldCensorTone(true),
                                                    cx,
                                                )
                                            })
                                        }),
                                    )
                                    .capture_any_mouse_up(cx.listener(
                                        |v, event: &MouseUpEvent, _, cx| {
                                            if event.button == MouseButton::Left {
                                                v.model.update(cx, |m, cx| {
                                                    m.dispatch(
                                                        TransportCommand::HoldCensorTone(false),
                                                        cx,
                                                    )
                                                });
                                            }
                                        },
                                    ))
                                    .on_mouse_up_out(
                                        MouseButton::Left,
                                        cx.listener(|v, _, _, cx| {
                                            v.model.update(cx, |m, cx| {
                                                m.dispatch(
                                                    TransportCommand::HoldCensorTone(false),
                                                    cx,
                                                )
                                            });
                                        }),
                                    )
                                    .child(
                                        primary_button(
                                            "censor-tone",
                                            if m.censor_hotkey_available() {
                                                format!("{} {CENSOR_HOTKEY_LABEL}", t("ピー音"))
                                            } else {
                                                t("ピー音")
                                            },
                                        )
                                        .disabled(m.shutting_down() || m.info.phase != "running"),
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
                            tool_button(
                                "voice-settings",
                                t("声を調整する"),
                                Some(FontWeight::MEDIUM),
                            )
                            .w_full()
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model
                                    .update(cx, |m, cx| m.open_settings(Some(Section::Voice), cx))
                            })),
                        ),
                    )
                    .child(
                        tool_button("spectrum", t("スペアナ"), None)
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.open_spectrum(cx))
                            })),
                    )
                    .child(
                        tool_button("log", t("ログ"), None)
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.open_log(cx))
                            })),
                    )
                    .child(
                        tool_button("inspect-audio", t("デバイス診断"), None)
                            .disabled(!can_start)
                            .on_click(cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| {
                                    m.dispatch(TransportCommand::Start { inspect: true }, cx)
                                })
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
                            banner_button(
                                "device-settings",
                                t(if unsaved_draft {
                                    "設定を確認"
                                } else {
                                    "音声デバイスを設定"
                                }),
                            )
                            .disabled(m.shutting_down())
                            .on_click(cx.listener(
                                move |v, _, _, cx| {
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
                                },
                            )),
                        ),
                )
            })
            .when(m.device_warning.is_some() && !unsaved_draft, |body| {
                body.child(
                    banner_button("refresh-saved-devices", t("音声デバイスを再検出"))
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
                        banner_button("quit-without-saving", t("保存せず終了")).on_click(
                            cx.listener(|v, _, _, cx| {
                                v.model.update(cx, |m, cx| m.discard_and_quit(cx))
                            }),
                        ),
                    )
                },
            )
    }
}

fn primary_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    let label = label.into();
    Button::new(id)
        .h(px(48.))
        .w_full()
        .rounded(px(8.))
        .accessibility_label(label.clone())
        .child(
            div()
                .text_size(px(15.))
                .font_weight(FontWeight::SEMIBOLD)
                .child(label),
        )
}

fn tool_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    weight: Option<FontWeight>,
) -> Button {
    let label = label.into();
    Button::new(id)
        .h(px(36.))
        .px(px(14.))
        .accessibility_label(label.clone())
        .child(
            div()
                .text_size(px(13.))
                .when_some(weight, |d, w| d.font_weight(w))
                .child(label),
        )
}

fn header_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id).h(px(32.)).px(px(12.)).label(label)
}

fn banner_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id).h(px(34.)).px(px(14.)).label(label)
}

pub fn window_options() -> WindowOptions {
    layout::window_options("もふボイス / MofuVoice", 540., 320., 480., 270.)
}

#[cfg(test)]
mod tests {
    use super::{
        compute_auto_resize_height, max_client_height_for_display, AUTO_RESIZE_BOTTOM_MARGIN,
        AUTO_RESIZE_FALLBACK_MAX_HEIGHT,
    };
    use gpui_kit::{point, px, size, Bounds};

    #[test]
    fn compute_auto_resize_height_expands_on_overflow() {
        let height = compute_auto_resize_height(px(320.), px(80.), px(720.), false, false);
        assert_eq!(height, Some(px(402.)));
    }

    #[test]
    fn compute_auto_resize_height_clamps_to_display_bottom() {
        let visible_bounds = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(1920.), px(900.)),
        };
        let client_bounds = Bounds {
            origin: point(px(100.), px(520.)),
            size: size(px(540.), px(320.)),
        };
        // max_height = 900 - 520 - 16 = 364
        let max_height = max_client_height_for_display(Some(visible_bounds), client_bounds);
        assert_eq!(max_height, px(900. - 520. - AUTO_RESIZE_BOTTOM_MARGIN));

        let height = compute_auto_resize_height(px(320.), px(120.), max_height, false, false);
        assert_eq!(height, Some(max_height));
    }

    #[test]
    fn max_client_height_uses_fallback_when_display_missing() {
        let bounds = Bounds {
            origin: point(px(0.), px(0.)),
            size: size(px(540.), px(320.)),
        };
        let max_height = max_client_height_for_display(None, bounds);
        assert_eq!(max_height, px(AUTO_RESIZE_FALLBACK_MAX_HEIGHT));
    }

    #[test]
    fn compute_auto_resize_height_skips_when_maximized_or_fullscreen() {
        assert_eq!(
            compute_auto_resize_height(px(320.), px(80.), px(720.), true, false),
            None
        );
        assert_eq!(
            compute_auto_resize_height(px(320.), px(80.), px(720.), false, true),
            None
        );
    }

    #[test]
    fn compute_auto_resize_height_skips_when_not_overflowing() {
        assert_eq!(
            compute_auto_resize_height(px(500.), px(0.), px(720.), false, false),
            None
        );
        assert_eq!(
            compute_auto_resize_height(px(500.), px(1.), px(720.), false, false),
            None
        );
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn logo_svg_renders_with_expected_dimensions_and_non_empty_pixels(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let rendered = cx.update(|cx| {
            super::logo_image()
                .to_image_data(cx.svg_renderer())
                .expect("logo SVG should render via GPUI SvgRenderer")
        });
        let size = rendered.size(0);
        assert!(size.width.0 > 0 && size.height.0 > 0);
        assert_eq!(size.width.0 * 318, size.height.0 * 874);
        let bytes = rendered.as_bytes(0).expect("rendered frame bytes");
        assert!(
            bytes.as_chunks::<4>().0.iter().any(|px| px[3] > 0),
            "rendered logo should contain non-transparent pixels"
        );
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn settings_button_restores_section_and_shortcuts_open_their_pages(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::{window_options, AppModel, MainView};
        use gpui_kit::{test::TestWindowExt, AppContext};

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
            m.settings.as_ref().copied().unwrap()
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
            assert_eq!(m.settings.take().unwrap(), settings);
        });
        settings
            .update(cx, |_, window, _| window.remove_window())
            .unwrap();
        main.update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }

    #[cfg(feature = "desktop-tests")]
    #[gpui_kit::test]
    fn auto_resizes_window_when_content_overflows(cx: &mut gpui_kit::TestAppContext) {
        use super::{window_options, AppModel, MainView};
        use gpui_kit::AppContext;

        let (main, view, model) = cx.update(|cx| {
            gpui_kit::init(cx);
            crate::gui::theme::init(cx);
            let model = cx.new(|cx| {
                let options = crate::cli::Options {
                    backend: crate::backend::BackendKind::Asio,
                    ..Default::default()
                };
                AppModel::new(
                    options,
                    None,
                    std::path::PathBuf::new(),
                    crate::gui::preferences::Preferences::system(),
                    cx,
                )
            });
            model.update(cx, |m, _| {
                m.hotkey_error = Some("failed".into());
                m.error = "Device open failed".into();
                m.quit_save_failed = true;
            });
            let (main, view) = gpui_kit::open_window(window_options(), cx, |window, cx| {
                cx.new(|cx| MainView::new(model.clone(), window, cx))
            })
            .unwrap();
            (main, view, model)
        });
        cx.run_until_parked();
        let initial_height = px(320.);
        let resized_height = main
            .update(cx, |_, window, _| window.viewport_size().height)
            .unwrap();
        let (overflow, last_content_height, requested_height) = view.read_with(cx, |v, _| {
            (
                v.scroll_handle.max_offset().y,
                v.last_content_height,
                v.last_auto_resized_height,
            )
        });
        assert!(
            resized_height > initial_height || requested_height.is_some_and(|h| h > initial_height),
            "expected window height to grow beyond {initial_height:?}, got viewport={resized_height:?}, requested={requested_height:?}, overflow={overflow:?}"
        );
        assert!(
            last_content_height.is_some(),
            "expected last_content_height to be recorded after initial resize"
        );

        // Unrelated model notification after manual shrink must not re-expand when content height does not grow.
        let shrunk_height = px(300.);
        cx.simulate_window_resize(main, size(px(540.), shrunk_height));
        cx.run_until_parked();
        assert_eq!(
            main.update(cx, |_, window, _| window.viewport_size().height)
                .unwrap(),
            shrunk_height,
            "expected manual shrink to update viewport height"
        );
        view.update(cx, |v, _| {
            v.last_auto_resized_height = None;
        });
        model.update(cx, |m, cx| {
            m.muted = !m.muted;
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(
            main.update(cx, |_, window, _| window.viewport_size().height)
                .unwrap(),
            shrunk_height,
            "expected viewport height to stay shrunk after unrelated model notification"
        );
        assert_eq!(
            view.read_with(cx, |v, _| v.last_auto_resized_height),
            None,
            "expected no auto-resize on unrelated model notification when content height did not grow"
        );

        // Model change that increases content height should re-expand.
        model.update(cx, |m, cx| {
            m.apply_notice = "Settings updated".into();
            cx.notify();
        });
        cx.run_until_parked();
        assert!(
            view.read_with(cx, |v, _| v.last_auto_resized_height)
                .is_some_and(|h| h > initial_height),
            "expected auto-resize to run again when content height grows"
        );

        main.update(cx, |_, window, _| window.remove_window())
            .unwrap();
    }
}
