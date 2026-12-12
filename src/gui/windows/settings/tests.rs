use super::{CloseTarget, Operation, SettingsModel, SettingsView};
use crate::{
    backend::{BackendKind, DeviceChannels, DeviceSampleRates},
    cli::Options,
    gui::{
        draft::{
            DeviceSlot, EqBandField, EqKind, ErrorField, GateThresholdMode, NumberField, PitchUnit,
            ToggleField, UiMode,
        },
        model::{AppModel, DeviceChoices, DeviceWarning},
        preferences::{Language, Preferences, Section},
    },
    pitch::{PitchAlgorithm, StftMode},
};
use gpui_kit::{
    test::TestWindowExt, AnyWindowHandle, AppContext, Entity, SharedString, TestAppContext,
};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

pub(super) fn open(
    cx: &mut TestAppContext,
    directory: &std::path::Path,
) -> (Entity<AppModel>, AnyWindowHandle, Entity<SettingsView>) {
    open_with_options(cx, directory, Options::default())
}

fn open_with_options(
    cx: &mut TestAppContext,
    directory: &std::path::Path,
    options: Options,
) -> (Entity<AppModel>, AnyWindowHandle, Entity<SettingsView>) {
    cx.update(|cx| {
        gpui_kit::init(cx);
        crate::gui::theme::init(cx);
    });
    let model = cx.update(|cx| {
        cx.new(|cx| {
            AppModel::new(
                options.clone(),
                None,
                directory.join("settings.ini"),
                Preferences {
                    language: Language::En,
                    section: Section::Voice,
                },
                cx,
            )
        })
    });
    let (handle, view) = cx
        .update(|cx| {
            gpui_kit::open_window(super::window_options(), cx, |w, cx| {
                let window_handle = w.window_handle();
                let vm = cx.new(|cx| {
                    SettingsModel::new(model.clone(), options.clone(), window_handle, cx)
                });
                vm.update(cx, |m, cx| m.publish_host(cx));
                cx.new(|cx| SettingsView::new(vm, w, cx))
            })
        })
        .unwrap();
    model.update(cx, |m, _| m.settings = Some(handle));
    (model, handle, view)
}

pub(super) fn directory() -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    std::env::temp_dir().join(format!(
        "mofu-gpui-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn navigate(
    model: &Entity<AppModel>,
    window: AnyWindowHandle,
    section: Section,
    cx: &mut TestAppContext,
) {
    model.update(cx, |m, cx| {
        m.preferences.section = section;
        cx.notify();
    });
    cx.run_until_parked();
    window.update(cx, |_, w, cx| w.render_frame(cx)).unwrap();
}

pub(super) fn set_number(
    view: &Entity<SettingsView>,
    window: AnyWindowHandle,
    field: NumberField,
    text: &str,
    cx: &mut TestAppContext,
) {
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.vm.update(cx, |m, _| {
                    m.draft.set_number_text(field, text.into());
                });
                v.sync_number_widgets(field, w, cx);
                w.refresh();
                v.vm.update(cx, |m, cx| m.publish_host(cx));
                cx.notify();
            })
        })
        .unwrap();
    cx.run_until_parked();
}

fn set_toggle(
    view: &Entity<SettingsView>,
    window: AnyWindowHandle,
    field: ToggleField,
    value: bool,
    cx: &mut TestAppContext,
) {
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.vm.update(cx, |m, _| {
                    m.draft.set_toggle(field, value);
                });
                w.refresh();
                v.vm.update(cx, |m, cx| m.publish_host(cx));
                cx.notify();
            })
        })
        .unwrap();
    cx.run_until_parked();
}

pub(super) fn cleanup(model: Entity<AppModel>, window: AnyWindowHandle, cx: &mut TestAppContext) {
    model.update(cx, |m, cx| m.clear_settings_host(cx));
    window.update(cx, |_, w, _| w.remove_window()).unwrap();
}

fn drag_slider(
    window: AnyWindowHandle,
    field: NumberField,
    fraction: f32,
    cx: &mut TestAppContext,
) {
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            let bounds = w
                .find(SharedString::from(format!("slider:{}", field.id())))
                .bounds();
            let center = bounds.center();
            let end = gpui_kit::point(bounds.left() + bounds.size.width * fraction, center.y);
            w.drag(center, end, cx);
        })
        .unwrap();
    cx.run_until_parked();
}

fn scroll_in_content(
    w: &mut gpui_kit::Window,
    id: impl Into<gpui_kit::ElementId>,
    cx: &mut gpui_kit::App,
) {
    w.render_frame(cx);
    let viewport = w.find("settings-content").bounds();
    let target = w.find(id).bounds();
    if target.top() < viewport.top() || target.bottom() > viewport.bottom() {
        w.scroll(
            "settings-content",
            gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                gpui_kit::px(0.),
                viewport.center().y - target.center().y,
            )),
            cx,
        );
    }
}

fn click_in_content(
    w: &mut gpui_kit::Window,
    id: impl Into<gpui_kit::ElementId>,
    cx: &mut gpui_kit::App,
) {
    let id = id.into();
    scroll_in_content(w, id.clone(), cx);
    w.click(id, cx);
}

#[gpui_kit::test]
fn failed_device_discovery_replaces_pending_status(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    model.update(cx, |m, cx| {
        m.preferences.section = Section::Devices;
        cx.notify();
    });
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.operation = Some(Operation::Save);
            m.publish_host(cx);
        });
        cx.notify();
    });
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("device-discovery-pending").is_none());
        })
        .unwrap();
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.operation = Some(Operation::Discover);
            m.publish_host(cx);
        });
        cx.notify();
    });
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("device-discovery-pending").is_some());
        })
        .unwrap();
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.operation = None;
            m.device_error = "device disconnected".into();
            m.publish_host(cx);
        });
        cx.notify();
    });
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("device-discovery-pending").is_none());
            assert!(w.try_find("device-discovery-failed").is_some());
        })
        .unwrap();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn changing_eq_band_count_preserves_other_drafts_and_manual_gate_threshold(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::NoiseGateEnabled, true, cx);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_gate_threshold_mode(GateThresholdMode::Manual, w, cx);
            });
        })
        .unwrap();
    set_number(&view, window, NumberField::GateThresholdDb, "-35", cx);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_gate_threshold_mode(GateThresholdMode::Auto, w, cx);
            });
        })
        .unwrap();
    set_number(&view, window, NumberField::Pitch, "7.50", cx);
    for kind in EqKind::ALL {
        for add in [true, false] {
            window
                .update(cx, |_, w, cx| {
                    view.update(cx, |v, cx| v.band_count(kind, add, w, cx));
                })
                .unwrap();
            cx.run_until_parked();
            assert_eq!(
                view.read_with(cx, |v, cx| v
                    .draft(cx)
                    .number_text(NumberField::GateThresholdDb)
                    .to_string()),
                "-35"
            );
            assert_eq!(
                view.read_with(cx, |v, cx| v
                    .draft(cx)
                    .number_text(NumberField::Pitch)
                    .to_string()),
                "7.50"
            );
        }
    }
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_gate_threshold_mode(GateThresholdMode::Manual, w, cx);
            });
        })
        .unwrap();
    assert_eq!(
        view.read_with(cx, |v, cx| v.options(cx).unwrap().gate_threshold),
        crate::gate::GateThreshold::Db(-35.)
    );
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn changing_eq_band_count_preserves_discovered_device_choices(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    let devices = [
        (DeviceSlot::Input, ["", "Microphone A", "Microphone B"]),
        (DeviceSlot::Output, ["", "Output A", "Output B"]),
        (DeviceSlot::Preview, ["", "Output A", "Output B"]),
    ];
    view.update(cx, |v, _| {
        for (slot, items) in devices {
            v.selects.device_mut(slot).items = items.map(str::to_owned).into();
        }
    });
    for add in [true, false] {
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| {
                    v.band_count(EqKind::PostConversion, add, window, cx)
                });
            })
            .unwrap();
        view.read_with(cx, |v, _| {
            for (slot, items) in devices {
                assert_eq!(v.selects.device(slot).items.as_slice(), items);
            }
        });
    }
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn settings_close_can_be_retried_after_another_device_operation(cx: &mut TestAppContext) {
    let dir = directory();
    std::fs::create_dir(&dir).unwrap();
    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "6.5", cx);
    model.update(cx, |m, cx| {
        m.busy = true;
        cx.notify();
    });
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_some()));
    model.update(cx, |m, cx| {
        m.busy = false;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
    assert!(!dir.join("settings.ini").exists());
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
    assert_eq!(
        crate::gui_settings::load(&dir.join("settings.ini"))
            .unwrap()
            .options
            .pitch
            .semitones,
        6.5
    );
    assert!(window.update(cx, |_, _, _| ()).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui_kit::test]
fn live_save_admission_uses_the_pinned_opening_stopping_and_inspect_snapshot(
    cx: &mut TestAppContext,
) {
    use crate::live_dsp::{NativePath, Route, RunControl};
    use std::{sync::mpsc, time::Duration};

    for phase in ["opening", "stopping", "inspect", "running"] {
        for persisted in ["none", "same", "pitch override", "device override"] {
            if phase == "running" && !persisted.ends_with("override") {
                continue;
            }
            let mut options = Options {
                backend: BackendKind::Cpal,
                ..Options::default()
            };
            if persisted == "pitch override" {
                options.pitch.semitones = 3.0;
            } else if persisted == "device override" {
                options.device = "argv microphone".into();
            }
            let dir = directory();
            let path = dir.join("settings.ini");
            let (model, window, view) = open_with_options(cx, &dir, options.clone());
            let (entered, opening) = mpsc::sync_channel(0);
            let (release, hold) = mpsc::channel();
            let start_options = Options {
                inspect: phase == "inspect",
                ..options.clone()
            };
            let run = RunControl::new(&start_options).unwrap();
            model.update(cx, |m, cx| {
                if persisted != "none" {
                    let options = if persisted == "same" {
                        options.clone()
                    } else {
                        Options {
                            backend: BackendKind::Cpal,
                            ..Options::default()
                        }
                    };
                    crate::gui_settings::save(&path, &options, &m.preferences.stored()).unwrap();
                    m.persisted = Some(crate::gui::model::PersistedSnapshot::new(
                        options,
                        m.preferences,
                    ));
                }
                m.session
                    .lock()
                    .unwrap()
                    .start_test_worker(start_options, run.clone(), move |options, run, shared| {
                        let _runtime = if phase == "running" {
                            let path = NativePath {
                                format: "f32",
                                rate: 48_000,
                                frames: Some((512, 512)),
                            };
                            let route = Route {
                                backend: BackendKind::Cpal,
                                input: path,
                                main: path,
                                preview: None,
                            };
                            let runtime = run.configure(
                                (&options).into(),
                                48_000,
                                route,
                                shared.mute.clone(),
                            )?;
                            assert!(run.publish_running(|| {}));
                            Some(runtime)
                        } else {
                            None
                        };
                        entered.send(()).unwrap();
                        hold.recv().unwrap();
                        Ok(())
                    })
                    .unwrap();
                m.active = true;
                if phase == "stopping" {
                    m.stop(cx);
                }
                cx.notify();
            });
            opening.recv_timeout(Duration::from_secs(1)).unwrap();
            assert!(model.read_with(cx, |m, _| m.transport_locked() && !m.dsp_locked()));
            assert!(
                view.read_with(cx, |v, cx| v.editable_number(NumberField::Pitch, cx)
                    && !v.editable_number(NumberField::Frames, cx))
            );
            set_number(&view, window, NumberField::Pitch, "6", cx);
            view.update(cx, |v, cx| v.save(CloseTarget::None, cx));
            cx.run_until_parked();
            assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
            set_number(
                &view,
                window,
                NumberField::Pitch,
                &options.pitch.semitones.to_string(),
                cx,
            );
            if persisted == "none" {
                view.update(cx, |v, cx| v.save(CloseTarget::None, cx));
                cx.run_until_parked();
                assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
                assert!(!path.exists());
                let section = model.read_with(cx, |m, _| m.preferences.section);
                model.update(cx, |m, _| m.preferences.section = Section::NoiseGate);
                view.update(cx, |v, cx| v.close_requested(cx));
                cx.run_until_parked();
                assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
                assert!(model.read_with(cx, |m, _| m.settings.is_some()));
                assert!(
                    !path.exists(),
                    "display-only close must reject first creation"
                );
                model.update(cx, |m, _| m.preferences.section = section);
            }
            if persisted == "same" {
                model.update(cx, |m, _| m.preferences.section = Section::NoiseGate);
                view.update(cx, |v, cx| v.save(CloseTarget::None, cx));
                cx.run_until_parked();
                assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_none()));
                assert_eq!(
                    crate::gui_settings::load(&path)
                        .unwrap()
                        .ui
                        .section
                        .as_deref(),
                    Some("noiseGate")
                );
            } else {
                view.update(cx, |v, cx| v.close_requested(cx));
                cx.run_until_parked();
                if persisted == "none" {
                    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
                    assert!(!path.exists());
                } else if phase == "running" {
                    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
                    assert_eq!(run.metadata().unwrap().0, 0);
                    let written = crate::gui_settings::load(&path).unwrap();
                    assert_eq!(written.options.pitch.semitones, options.pitch.semitones);
                    assert_eq!(written.options.device, options.device);
                } else {
                    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
                    assert_eq!(
                        crate::gui_settings::load(&path)
                            .unwrap()
                            .options
                            .pitch
                            .semitones,
                        0.0
                    );
                    assert!(crate::gui_settings::load(&path)
                        .unwrap()
                        .options
                        .device
                        .is_empty());
                }
            }
            release.send(()).unwrap();
            if model.read_with(cx, |m, _| m.settings.is_some()) {
                cleanup(model, window, cx);
            }
            if dir.exists() {
                std::fs::remove_dir_all(dir).unwrap();
            }
        }
    }
}

#[gpui_kit::test]
fn normal_save_and_settings_close_persist_and_ack_via_the_session_worker(cx: &mut TestAppContext) {
    use crate::{
        backend::{AudioConfiguration, AudioStream, AudioTelemetry, Result},
        live_dsp::{NativePath, Route, RunControl},
    };
    use std::{
        cell::Cell,
        sync::{mpsc, Arc},
        time::Duration,
    };

    struct Probe {
        run: Arc<RunControl>,
        callback_blocks: Arc<AtomicU64>,
        started: mpsc::SyncSender<()>,
        settled: mpsc::SyncSender<()>,
        switching: mpsc::SyncSender<()>,
        released: mpsc::SyncSender<()>,
        latency_reads: Cell<u32>,
    }
    impl AudioStream for Probe {
        fn start(&mut self) -> Result<()> {
            Ok(())
        }
        fn stop(&mut self) -> Result<()> {
            Ok(())
        }
        fn release(&mut self) -> Result<()> {
            let _ = self.released.try_send(());
            Ok(())
        }
        fn blocks(&self) -> u64 {
            let _ = self.started.try_send(());
            if let Some((result, terminal)) = self.run.apply_result(1) {
                if terminal {
                    let _ = self.settled.try_send(());
                } else if result.switching {
                    let _ = self.switching.try_send(());
                }
            }
            self.callback_blocks.load(Ordering::Relaxed)
        }
        fn configuration(&self) -> AudioConfiguration {
            AudioConfiguration {
                device: "fake".into(),
                output_device: "fake".into(),
                sample_rate: 48_000.0,
                inputs: 1,
                outputs: 1,
            }
        }
        fn details(&self) -> String {
            String::new()
        }
        fn telemetry(&self) -> AudioTelemetry {
            AudioTelemetry::default()
        }
        fn latency_ms(&self) -> Result<(Option<f64>, Option<f64>)> {
            assert_eq!(
                self.latency_reads.replace(1),
                0,
                "Running must use cached driver latency"
            );
            Ok((Some(1.0), Some(1.0)))
        }
        fn summary(&self) -> String {
            String::new()
        }
        fn latency_summary(&self) -> Result<String> {
            Ok(String::new())
        }
        fn check_events(&self) -> Result<()> {
            Ok(())
        }
        fn check_test_result(&self) -> Result<()> {
            Ok(())
        }
    }

    fn assert_frozen(
        model: &Entity<AppModel>,
        view: &Entity<SettingsView>,
        settings: AnyWindowHandle,
        main: AnyWindowHandle,
        cx: &mut TestAppContext,
    ) {
        let language = model.read_with(cx, |m, _| m.preferences.language);
        main.update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.click("language", cx);
            w.click("voice-settings", cx);
        })
        .unwrap();
        settings
            .update(cx, |_, w, cx| {
                w.render_frame(cx);
                w.click("nav-devices", cx);
                w.click("stage-inputEq", cx);
                view.update(cx, |v, cx| {
                    v.set_number(NumberField::Pitch, "-6".into(), w, cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.saving
            && m.preferences.language == language
            && m.preferences.section == Section::Overview));
        assert_eq!(
            view.read_with(cx, |v, cx| v
                .draft(cx)
                .to_options()
                .unwrap()
                .pitch
                .semitones),
            3.0
        );
    }

    for (kind, target, cancel) in [
        (BackendKind::Cpal, CloseTarget::None, false),
        (BackendKind::Asio, CloseTarget::Settings, false),
        (BackendKind::Asio, CloseTarget::Settings, true),
    ] {
        let options = Options {
            backend: kind,
            ..Options::default()
        };
        let dir = directory();
        let (model, window, view) = open_with_options(cx, &dir, options.clone());
        let main = cx
            .update(|cx| {
                gpui_kit::open_window(
                    crate::gui::windows::main::window_options(),
                    cx,
                    |window, cx| {
                        cx.new(|cx| {
                            crate::gui::windows::main::MainView::new(model.clone(), window, cx)
                        })
                    },
                )
            })
            .unwrap()
            .0;
        let native = NativePath {
            format: if kind == BackendKind::Asio {
                "i32"
            } else {
                "f32"
            },
            rate: 48_000,
            frames: Some((512, 512)),
        };
        let route = Route {
            backend: options.backend,
            input: native,
            main: native,
            preview: None,
        };
        // The two Session deadlines stay at the same instant while the GUI
        // checks each phase. The test advances DSP by issuing callbacks.
        let run = RunControl::test_with_frozen_deadlines(&options);
        let callback_blocks = Arc::new(AtomicU64::new(0));
        let observed_blocks = callback_blocks.clone();
        let (sender, runtime) = mpsc::sync_channel(1);
        let (started, running) = mpsc::sync_channel(1);
        let (settled, completed) = mpsc::sync_channel(1);
        let (switching, applied) = mpsc::sync_channel(1);
        let (released, stopped) = mpsc::sync_channel(1);
        model.update(cx, |m, cx| {
            m.session
                .lock()
                .unwrap()
                .start_test_worker(options, run.clone(), move |options, run, shared| {
                    sender
                        .send(run.configure(
                            (&options).into(),
                            48_000,
                            route,
                            shared.mute.clone(),
                        )?)
                        .unwrap();
                    let mut probe = Probe {
                        run: run.clone(),
                        callback_blocks: observed_blocks,
                        started,
                        settled,
                        switching,
                        released,
                        latency_reads: Cell::new(0),
                    };
                    crate::session::run_stream(
                        &mut probe,
                        &options,
                        run,
                        crate::session::StreamState {
                            status: &shared.status,
                            info: &shared.info,
                            log: &shared.log,
                            logging: &shared.logging,
                        },
                        kind,
                    )
                })
                .unwrap();
            m.active = true;
            cx.notify();
        });
        let mut runtime = runtime.recv_timeout(Duration::from_secs(1)).unwrap();
        running.recv_timeout(Duration::from_secs(1)).unwrap();
        navigate(&model, window, Section::Devices, cx);
        window
            .update(cx, |_, window, cx| {
                window.render_frame(cx);
                click_in_content(window, "details:devices", cx);
                view.update(cx, |v, cx| {
                    v.toggle_details(Section::Devices, window, cx);
                    assert!(window.try_find("details-content").is_none());
                    v.discover(cx);
                    assert!(v.vm.read(cx).discovery_deferred.is_some());
                    assert!(!v.pending(cx));
                });
            })
            .unwrap();
        navigate(&model, window, Section::Overview, cx);
        set_number(&view, window, NumberField::Pitch, "3", cx);
        view.update(cx, |v, cx| {
            if target == CloseTarget::Settings {
                v.close_requested(cx);
            } else {
                v.save(target, cx);
            }
        });
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.saving
            && !m.disk_pending
            && m.settings.is_some()));
        assert_eq!(
            crate::gui_settings::load(&dir.join("settings.ini"))
                .unwrap()
                .options
                .pitch
                .semitones,
            3.0
        );
        assert_eq!(run.metadata().unwrap().0, 0);
        assert_frozen(&model, &view, window, main, cx);
        assert!(run.apply_result(1).is_none());
        let executor = cx.update(|cx| cx.background_executor().clone());
        assert!(model.read_with(cx, |m, _| m.dsp_locked()));
        assert!(!view.read_with(cx, |v, cx| v.editable_number(NumberField::Pitch, cx)));
        model.update(cx, |m, cx| {
            let section = m.preferences.section;
            m.open_settings(Some(Section::NoiseGate), cx);
            assert_eq!(m.preferences.section, section);
            m.toggle_mute(cx);
            assert!(m.muted);
            m.toggle_mute(cx);
            assert!(!m.muted);
        });

        if target == CloseTarget::Settings {
            view.update(cx, |v, cx| v.close_requested(cx));
        }
        let path = dir.join("settings.ini");
        let marked_file = if cancel {
            // A second save serializes the INI from scratch and would erase
            // this marker, even when it persisted the same settings values.
            let mut original = std::fs::read_to_string(&path).unwrap();
            original.push_str("# persisted once before cancellation\n");
            std::fs::write(&path, &original).unwrap();
            main.update(cx, |_, w, cx| {
                w.render_frame(cx);
                w.click("audio-toggle", cx);
            })
            .unwrap();
            assert!(run.closed());
            Some(original)
        } else {
            assert!(runtime.begin_callback());
            runtime
                .process(
                    &[0.2; 145],
                    &mut [0.0; 145],
                    &mut [0.0; 145],
                    crate::audio::preserve_sample,
                )
                .unwrap();
            callback_blocks.fetch_add(1, Ordering::Relaxed);
            applied.recv_timeout(Duration::from_secs(1)).unwrap();
            executor.advance_clock(Duration::from_millis(20));
            cx.run_until_parked();
            assert_eq!(run.metadata().unwrap().0, 1);
            assert!(model.read_with(cx, |m, _| m.apply_notice.contains("Applying changes")));
            assert_frozen(&model, &view, window, main, cx);
            assert!(runtime.begin_callback());
            runtime
                .process(
                    &[0.2; 143],
                    &mut [0.0; 143],
                    &mut [0.0; 143],
                    crate::audio::preserve_sample,
                )
                .unwrap();
            callback_blocks.fetch_add(1, Ordering::Relaxed);
            None
        };
        if cancel {
            stopped.recv_timeout(Duration::from_secs(1)).unwrap();
        } else {
            completed.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        executor.advance_clock(Duration::from_millis(20));
        cx.run_until_parked();
        assert_eq!(run.metadata().unwrap().0, u64::from(!cancel));
        assert!(model.read_with(cx, |m, _| !m.saving
            && (m.settings.is_some() == (target == CloseTarget::None))));
        if target == CloseTarget::None {
            cleanup(model.clone(), window, cx);
        } else {
            assert!(window.update(cx, |_, _, _| ()).is_err());
        }
        if let Some(marked_file) = marked_file {
            assert_eq!(std::fs::read_to_string(&path).unwrap(), marked_file);
            assert!(model.read_with(cx, |m, _| {
                m.apply_notice.contains("Settings saved for next start.")
                    && m.apply_notice.contains("Audio stopped.")
            }));
        } else {
            run.stop();
            stopped.recv_timeout(Duration::from_secs(1)).unwrap();
        }
        main.update(cx, |_, w, _| w.remove_window()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }
}

#[gpui_kit::test]
fn settings_close_persists_ui_preferences_with_audio_options(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "6.5", cx);
    model.update(cx, |m, cx| {
        m.preferences.language = Language::Ja;
        m.preferences.section = Section::Devices;
        cx.notify();
    });

    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();

    let saved = crate::gui_settings::load(&dir.join("settings.ini")).unwrap();
    assert_eq!(saved.options.pitch.semitones, 6.5);
    assert_eq!(saved.ui.language.as_deref(), Some("ja"));
    assert_eq!(saved.ui.section.as_deref(), Some("devices"));
    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
    assert!(window.update(cx, |_, _, _| ()).is_err());
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui_kit::test]
fn deferred_close_keeps_the_window_and_draft_when_saving_fails(cx: &mut TestAppContext) {
    let dir = directory();
    std::fs::write(&dir, "not a directory").unwrap();
    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "6.5", cx);
    model.update(cx, |m, cx| {
        m.busy = true;
        cx.notify();
    });
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    model.update(cx, |m, cx| {
        m.busy = false;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_some() && !m.busy));
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()
        && v.vm.read(cx).close == CloseTarget::None
        && !v.pending(cx)));
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::Pitch)
            .to_string()),
        "6.5"
    );
    cleanup(model, window, cx);
    std::fs::remove_file(dir).unwrap();
}

#[gpui_kit::test]
fn overview_renders_active_stages_and_isolates_unfinished_fields(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    for field in [
        ToggleField::EqEnabled(EqKind::Input),
        ToggleField::EqEnabled(EqKind::PreConversion),
        ToggleField::EqEnabled(EqKind::PostConversion),
        ToggleField::LimiterEnabled,
        ToggleField::NoiseGateEnabled,
        ToggleField::DereverbEnabled,
        ToggleField::DeesserEnabled,
        ToggleField::CompressorEnabled,
        ToggleField::LevelEnabled,
        ToggleField::PostCompressorEnabled,
        ToggleField::ReverbEnabled,
    ] {
        set_toggle(&view, window, field, true, cx);
    }
    navigate(&model, window, Section::Overview, cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            for stage in crate::audio::FILTER_STAGES {
                assert!(
                    w.try_find(SharedString::from(format!(
                        "overview-plot:{}:0",
                        stage.id()
                    )))
                    .is_some(),
                    "{}",
                    stage.id()
                );
            }
        })
        .unwrap();
    set_number(&view, window, NumberField::CompressorRatio, "-", cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("overview-plot:compressor:0").is_none());
            assert!(w.try_find("overview-plot:voice:0").is_some());
        })
        .unwrap();
    set_number(&view, window, NumberField::CompressorRatio, "3", cx);
    set_toggle(
        &view,
        window,
        ToggleField::EqEnabled(EqKind::Input),
        false,
        cx,
    );
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("overview-plot:inputEq:0").is_none());
        })
        .unwrap();
    set_toggle(&view, window, ToggleField::RumbleFilter, true, cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("overview-plot:inputEq:0").is_some());
        })
        .unwrap();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn input_survives_redraw_and_navigation_and_saves_to_shared_model(cx: &mut TestAppContext) {
    let directory = directory();
    std::fs::create_dir(&directory).unwrap();
    let (model, window, view) = open(cx, &directory);
    let input = view.read_with(cx, |v, _| v.numbers[&NumberField::Pitch].input.clone());
    window
        .update(cx, |_, w, cx| {
            input.update(cx, |s, cx| s.focus(w, cx));
            w.render_frame(cx);
            w.press(
                if cfg!(target_os = "macos") {
                    "cmd-a"
                } else {
                    "ctrl-a"
                },
                cx,
            );
            w.input("7.5", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::Pitch)
            .to_string()),
        "7.5"
    );
    model.update(cx, |m, cx| {
        m.preferences.section = Section::Devices;
        cx.notify();
    });
    cx.run_until_parked();
    model.update(cx, |m, cx| {
        m.preferences.section = Section::Voice;
        cx.notify();
    });
    cx.run_until_parked();
    window.update(cx, |_, w, cx| w.render_frame(cx)).unwrap();
    assert_eq!(
        view.read_with(cx, |v, cx| v.options(cx).unwrap().pitch.semitones),
        7.5
    );
    view.update(cx, |v, cx| v.save(CloseTarget::None, cx));
    cx.run_until_parked();
    assert_eq!(model.read_with(cx, |m, _| m.saved.pitch.semitones), 7.5);
    assert_eq!(
        crate::gui_settings::load(&directory.join("settings.ini"))
            .unwrap()
            .options
            .pitch
            .semitones,
        7.5
    );
    model.update(cx, |m, cx| m.clear_settings_host(cx));
    window.update(cx, |_, w, _| w.remove_window()).unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[gpui_kit::test]
fn failed_save_keeps_the_draft_and_cancels_application_close(cx: &mut TestAppContext) {
    let directory = directory();
    std::fs::write(&directory, "parent is a file").unwrap(); // A parent file prevents create_dir_all.
    let (model, window, view) = open(cx, &directory);
    set_number(&view, window, NumberField::Pitch, "8", cx);
    model.update(cx, |m, cx| {
        m.request_quit(cx);
        m.request_quit(cx);
    });
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some() && !v.pending(cx)));
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::Pitch)
            .to_string()),
        "8"
    );
    assert!(model.read_with(cx, |m, _| !m.closing
        && !m.quit_requested
        && m.saved.pitch.semitones == 0.));
    model.update(cx, |m, cx| m.clear_settings_host(cx));
    window.update(cx, |_, w, _| w.remove_window()).unwrap();
    std::fs::remove_file(directory).unwrap();
}

#[gpui_kit::test]
fn application_close_activates_settings_when_draft_is_invalid(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, settings, view) = open(cx, &dir);
    let (main, _) = cx
        .update(|cx| {
            gpui_kit::open_window(
                crate::gui::windows::main::window_options(),
                cx,
                |window, cx| {
                    cx.new(|cx| crate::gui::windows::main::MainView::new(model.clone(), window, cx))
                },
            )
        })
        .unwrap();
    set_number(&view, settings, NumberField::Pitch, "", cx);
    main.update(cx, |_, window, _| window.activate_window())
        .unwrap();
    assert_eq!(cx.update(|cx| cx.active_window()), Some(main));

    model.update(cx, |m, cx| m.request_quit(cx));
    cx.run_until_parked();

    assert_eq!(cx.update(|cx| cx.active_window()), Some(settings));
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
    assert!(model.read_with(cx, |m, _| !m.quit_requested && !m.closing));
    cleanup(model, settings, cx);
    main.update(cx, |_, window, _| window.remove_window())
        .unwrap();
}

#[gpui_kit::test]
fn settings_window_is_reused_and_can_be_closed_and_reopened(cx: &mut TestAppContext) {
    let directory = directory();
    std::fs::create_dir(&directory).unwrap();
    let (model, first, view) = open(cx, &directory);
    model.update(cx, |m, cx| {
        m.busy = true;
        m.open_settings(Some(Section::InputEq), cx);
    });
    assert_eq!(
        model.read_with(cx, |m, _| m.settings.as_ref().copied().unwrap()),
        first
    );
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::InputEq
    );
    model.update(cx, |m, _| m.busy = false);
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
    model.update(cx, |m, cx| {
        m.busy = true;
        m.open_settings(Some(Section::Voice), cx);
    });
    cx.run_until_parked();
    let second = model.read_with(cx, |m, _| m.settings.as_ref().copied().unwrap());
    assert_ne!(first, second);
    model.update(cx, |m, cx| m.clear_settings_host(cx));
    second.update(cx, |_, w, _| w.remove_window()).unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[gpui_kit::test]
fn eq_simple_slider_and_details_share_values_and_reset_preserves_shape(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    for kind in EqKind::ALL {
        let section = kind.section();
        set_toggle(&view, window, ToggleField::EqEnabled(kind), true, cx);
        navigate(&model, window, section, cx);
        let gain_field = NumberField::EqBand(kind, 0, EqBandField::GainDb);
        let freq_field = NumberField::EqBand(kind, 0, EqBandField::Frequency);
        let q_field = NumberField::EqBand(kind, 0, EqBandField::Q);
        let output_field = NumberField::EqOutputDb(kind);
        drag_slider(window, gain_field, 0.75, cx);
        let gain = view.read_with(cx, |v, cx| {
            v.draft(cx).number_text(gain_field).parse::<f64>().unwrap()
        });
        assert!(gain > 3. && gain <= 12., "{gain}");
        window
            .update(cx, |_, w, cx| {
                click_in_content(
                    w,
                    SharedString::from(format!("details:{}", section.id())),
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, cx| v.draft(cx).eq(kind).mode),
            UiMode::Pro
        );
        set_number(&view, window, freq_field, "420", cx);
        set_number(&view, window, q_field, "1.8", cx);
        set_number(&view, window, output_field, "-3.5", cx);
        window
            .update(cx, |_, w, cx| {
                w.scroll(
                    "settings-content",
                    gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                        gpui_kit::px(0.),
                        gpui_kit::px(-1500.),
                    )),
                    cx,
                );
                w.click(SharedString::from(format!("reset:{}", section.id())), cx)
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, cx| v.draft(cx).number_text(gain_field).to_string()),
            "0"
        );
        assert_eq!(
            view.read_with(cx, |v, cx| v
                .draft(cx)
                .number_text(output_field)
                .to_string()),
            "0"
        );
        assert_eq!(
            view.read_with(cx, |v, cx| v.draft(cx).number_text(freq_field).to_string()),
            "420"
        );
        assert_eq!(
            view.read_with(cx, |v, cx| v.draft(cx).number_text(q_field).to_string()),
            "1.8"
        );
        assert_eq!(
            view.read_with(cx, |v, cx| v.draft(cx).eq(kind).mode),
            UiMode::Pro
        );
        window
            .update(cx, |_, w, cx| {
                click_in_content(
                    w,
                    SharedString::from(format!("details:{}", section.id())),
                    cx,
                )
            })
            .unwrap();
        cx.run_until_parked();
    }
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn deesser_simple_amount_preserves_custom_details_and_reset_preserves_mode(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    navigate(&model, window, Section::Deesser, cx);
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).deesser_mode),
        UiMode::Pro
    );
    set_number(&view, window, NumberField::DeesserFrequencyHz, "7200", cx);
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| v.deesser_custom(cx)));
    window
        .update(cx, |_, w, cx| {
            scroll_in_content(w, "slider:/deesser/rangeDb", cx)
        })
        .unwrap();
    drag_slider(window, NumberField::DeesserRangeDb, 0.8, cx);
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::DeesserFrequencyHz)
            .to_string()),
        "7200"
    );
    assert!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::DeesserRangeDb)
            .parse::<f64>()
            .unwrap())
            > 6.
    );
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |_, w, cx| {
            w.scroll(
                "settings-content",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                    gpui_kit::px(0.),
                    gpui_kit::px(-1500.),
                )),
                cx,
            );
            w.click("reset:deesser", cx)
        })
        .unwrap();
    cx.run_until_parked();
    assert!(!view.read_with(cx, |v, cx| v.deesser_custom(cx)));
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).deesser_mode),
        UiMode::Pro
    );
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn pitch_percent_converts_formant_units_and_keeps_an_unfinished_other_field(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "12", cx);
    set_number(&view, window, NumberField::FormantShift, "3", cx);
    set_number(&view, window, NumberField::CompressorRatio, "-", cx);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| v.set_pitch_unit(PitchUnit::Percent, w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::Pitch)
            .parse::<f64>()
            .unwrap()),
        200.
    );
    let formant_percent = view.read_with(cx, |v, cx| {
        v.draft(cx)
            .number_text(NumberField::FormantShift)
            .parse::<f64>()
            .unwrap()
    });
    assert!((formant_percent - crate::gui::draft::semitones_to_percent(3.)).abs() < 1e-10);
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::CompressorRatio)
            .to_string()),
        "-"
    );
    let range = view.read_with(cx, |v, cx| {
        let slider = v.numbers[&NumberField::FormantShift]
            .slider
            .as_ref()
            .unwrap()
            .read(cx);
        (slider.min_value(), slider.max_value())
    });
    assert_eq!(range, (50., 200.));
    window
        .update(cx, |_, w, cx| w.click("reset:voice", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::Pitch)
            .to_string()),
        "100"
    );
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::FormantShift)
            .to_string()),
        "100"
    );
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn stft_asym_settings_remain_editable_while_running(cx: &mut TestAppContext) {
    use crate::gui::draft::SelectField;

    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_pitch_algorithm(PitchAlgorithm::StftAsym, w, cx)
            });
            click_in_content(w, "details:voice", cx);
        })
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |_, w, cx| {
            for id in ["field:/voice/stftMode", "field:/voice/stftFormantStrength"] {
                scroll_in_content(w, id, cx);
                assert!(w.find(id).visible());
            }
        })
        .unwrap();
    for mode in StftMode::ALL {
        window
            .update(cx, |_, w, cx| {
                view.update(cx, |v, cx| v.set_stft_mode(mode, w, cx));
            })
            .unwrap();
        assert_eq!(
            view.read_with(cx, |v, cx| v
                .draft(cx)
                .to_options()
                .unwrap()
                .pitch
                .stft_mode),
            mode
        );
    }
    model.update(cx, |m, _| m.active = true);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                assert!(v.editable_select(SelectField::StftMode, cx));
                assert!(!v.editable_select(SelectField::SampleRate, cx));
                v.set_stft_mode(StftMode::AFull, w, cx);
                assert_eq!(v.draft(cx).stft_mode, StftMode::AFull);
            });
        })
        .unwrap();
    model.update(cx, |m, _| m.active = false);
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn voice_dependencies_and_hidden_manual_threshold_match_react(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_toggle(ToggleField::PreserveFormants, false, w, cx);
                v.set_pitch_algorithm(PitchAlgorithm::TdPsola, w, cx);
            })
        })
        .unwrap();
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| v.draft(cx).preserve_formants));
    assert!(!view.read_with(cx, |v, cx| v
        .editable_toggle(ToggleField::PreserveFormants, cx)));
    set_toggle(&view, window, ToggleField::NoiseGateEnabled, true, cx);
    navigate(&model, window, Section::NoiseGate, cx);
    window
        .update(cx, |_, w, _| {
            assert!(w.try_find("details:noiseGate").is_none());
            assert!(w.find("field:/noise/attackMs").visible());
            assert!(w.find("field:/noise/releaseMs").visible());
        })
        .unwrap();
    assert!(!view.read_with(cx, |v, cx| v
        .editable_number(NumberField::GateThresholdDb, cx)));
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_gate_threshold_mode(GateThresholdMode::Manual, w, cx)
            })
        })
        .unwrap();
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| v
        .editable_number(NumberField::GateThresholdDb, cx)));
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn invalid_numeric_draft_disables_simple_slider_and_save_locks_details(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    navigate(&model, window, Section::Deesser, cx);
    set_number(&view, window, NumberField::DeesserRangeDb, "-", cx);
    drag_slider(window, NumberField::DeesserRangeDb, 0.9, cx);
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::DeesserRangeDb)
            .to_string()),
        "-"
    );
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    model.update(cx, |m, cx| {
        m.saving = true;
        cx.notify();
    });
    cx.run_until_parked();
    assert!(!view.read_with(cx, |v, cx| v
        .editable_number(NumberField::DeesserRangeDb, cx)));
    window
        .update(cx, |_, w, cx| {
            w.scroll(
                "settings-content",
                gpui_kit::ScrollDelta::Pixels(gpui_kit::point(
                    gpui_kit::px(0.),
                    gpui_kit::px(-1500.),
                )),
                cx,
            );
            w.click("reset:deesser", cx)
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::DeesserRangeDb)
            .to_string()),
        "-"
    );
    window
        .update(cx, |_, w, cx| {
            click_in_content(w, "details:deesser", cx);
            w.render_frame(cx);
            assert!(w.try_find("details-content").is_some());
        })
        .unwrap();
    model.update(cx, |m, _| m.saving = false);
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn voice_sliders_and_numeric_arrows_stay_synchronized(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    drag_slider(window, NumberField::Pitch, 0.75, cx);
    let pitch = view.read_with(cx, |v, cx| {
        v.draft(cx)
            .number_text(NumberField::Pitch)
            .parse::<f64>()
            .unwrap()
    });
    assert!((4.5..=7.5).contains(&pitch));
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| v.set_pitch_unit(PitchUnit::Percent, w, cx))
        })
        .unwrap();
    cx.run_until_parked();
    drag_slider(window, NumberField::FormantShift, 0.75, cx);
    let formant = view.read_with(cx, |v, cx| {
        v.draft(cx)
            .number_text(NumberField::FormantShift)
            .parse::<f64>()
            .unwrap()
    });
    assert!((156.25..=168.75).contains(&formant));
    let input = view.read_with(cx, |v, _| {
        v.numbers[&NumberField::FormantShift].input.clone()
    });
    window
        .update(cx, |_, w, cx| {
            input.update(cx, |s, cx| s.focus(w, cx));
            w.render_frame(cx);
            w.press("up", cx);
        })
        .unwrap();
    cx.run_until_parked();
    let number = view.read_with(cx, |v, cx| {
        v.draft(cx)
            .number_text(NumberField::FormantShift)
            .parse::<f64>()
            .unwrap()
    });
    // Percent mode uses the Pitch-style free step of 1 when arrows have no fixed step.
    assert!((number - formant - 1.).abs() < 1e-8);
    let slider = view.read_with(cx, |v, cx| {
        v.numbers[&NumberField::FormantShift]
            .slider
            .as_ref()
            .unwrap()
            .read(cx)
            .value()
    });
    let gpui_kit::component::slider::SliderValue::Single(value) = slider else {
        panic!()
    };
    assert!((value as f64 - number).abs() < 1e-5);
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn level_resets_are_independent_and_window_choices_follow_analysis(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::LevelEnabled, true, cx);
    set_toggle(&view, window, ToggleField::PostCompressorEnabled, true, cx);
    set_number(&view, window, NumberField::LevelTargetDb, "-16", cx);
    set_number(
        &view,
        window,
        NumberField::PostCompressorThresholdDb,
        "-22",
        cx,
    );
    navigate(&model, window, Section::AutoLevel, cx);
    window
        .update(cx, |_, w, cx| click_in_content(w, "reset:autoLevel", cx))
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::LevelTargetDb)
            .parse::<f64>()
            .unwrap()),
        -20.
    );
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::PostCompressorThresholdDb)
            .to_string()),
        "-22"
    );
    navigate(&model, window, Section::PostCompressor, cx);
    window
        .update(cx, |_, w, cx| {
            click_in_content(w, "reset:postCompressor", cx)
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v
            .draft(cx)
            .number_text(NumberField::PostCompressorThresholdDb)
            .parse::<f64>()
            .unwrap()),
        -12.
    );
    assert!(view.read_with(cx, |v, cx| v.draft(cx).level_enabled));
    assert!(view.read_with(cx, |v, cx| v.draft(cx).post_compressor_enabled));
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_synthesis_window(2048, w, cx);
                v.set_analysis_window(1024, w, cx);
            })
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).synthesis_window),
        1024
    );
    navigate(&model, window, Section::Voice, cx);
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:voice", cx))
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |_, w, cx| {
            scroll_in_content(w, "field:/voice/analysisWindow", cx);
            assert!(w.find("field:/voice/analysisWindow").visible());
            assert!(w.try_find("field:/voice/psolaAnalysisWindow").is_none());
        })
        .unwrap();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn detailed_values_survive_disk_save_and_reopen_in_the_simple_page(cx: &mut TestAppContext) {
    let dir = directory();
    std::fs::create_dir(&dir).unwrap();
    let (model, window, view) = open(cx, &dir);
    set_toggle(
        &view,
        window,
        ToggleField::EqEnabled(EqKind::Input),
        true,
        cx,
    );
    set_number(
        &view,
        window,
        NumberField::EqBand(EqKind::Input, 0, EqBandField::Frequency),
        "380",
        cx,
    );
    set_number(
        &view,
        window,
        NumberField::EqBand(EqKind::Input, 0, EqBandField::GainDb),
        "-2.5",
        cx,
    );
    set_number(
        &view,
        window,
        NumberField::EqBand(EqKind::Input, 0, EqBandField::Q),
        "1.7",
        cx,
    );
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    set_number(&view, window, NumberField::DeesserFrequencyHz, "6500", cx);
    set_number(&view, window, NumberField::DeesserRangeDb, "9.5", cx);
    navigate(&model, window, Section::InputEq, cx);
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:inputEq", cx))
        .unwrap();
    cx.run_until_parked();
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:inputEq", cx))
        .unwrap();
    cx.run_until_parked();
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    let saved = crate::gui_settings::load(&dir.join("settings.ini"))
        .unwrap()
        .options;
    assert_eq!(saved.input_eq_mode, "pro");
    assert_eq!(saved.input_eq.bands[0].frequency, 380.);
    assert_eq!(saved.input_eq.bands[0].gain_db, -2.5);
    assert_eq!(saved.deesser_parameters.frequency_hz, 6500.);
    model.update(cx, |m, cx| {
        m.busy = true;
        m.open_settings(Some(Section::InputEq), cx);
    });
    cx.run_until_parked();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::InputEq
    );
    let reopened = model.read_with(cx, |m, _| m.settings.as_ref().copied().unwrap());
    cleanup(model, reopened, cx);

    let (model, window, editor) = open_with_options(cx, &dir, saved);
    navigate(&model, window, Section::InputEq, cx);
    assert_eq!(
        editor.read_with(cx, |v, cx| {
            v.draft(cx)
                .number_text(NumberField::EqBand(EqKind::Input, 0, EqBandField::Q))
                .parse::<f64>()
                .unwrap()
        }),
        1.7
    );
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.find("slider:/inputEq/bands/0/gainDb").visible());
            assert!(w.try_find("field:/inputEq/bands/0/frequency").is_none());
        })
        .unwrap();
    cleanup(model, window, cx);
    std::fs::remove_dir_all(dir).unwrap();
}

#[gpui_kit::test]
fn changing_theme_preserves_inline_input_and_updates_existing_and_new_windows(
    cx: &mut TestAppContext,
) {
    use gpui_kit::WindowAppearance;
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    set_number(&view, window, NumberField::DeesserFrequencyHz, "6500", cx);
    navigate(&model, window, Section::Deesser, cx);
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    for appearance in [
        WindowAppearance::Dark,
        WindowAppearance::Light,
        WindowAppearance::Dark,
    ] {
        cx.update(|cx| crate::gui::theme::apply_appearance(appearance, cx));
        cx.run_until_parked();
        window.update(cx, |_, w, cx| w.render_frame(cx)).unwrap();
        assert_eq!(
            view.read_with(cx, |v, cx| v
                .draft(cx)
                .number_text(NumberField::DeesserFrequencyHz)
                .to_string()),
            "6500"
        );
        window
            .update(cx, |_, w, cx| {
                scroll_in_content(w, "field:/deesser/frequencyHz", cx);
                assert!(w.find("field:/deesser/frequencyHz").visible());
                let p = crate::gui::theme::palette(cx);
                assert_eq!(gpui_kit::component::Theme::global(cx).popover, p.surface);
            })
            .unwrap();
    }
    model.update(cx, |m, cx| m.open_log(cx));
    cx.run_until_parked();
    let log = model.read_with(cx, |m, _| m.log_window.unwrap());
    log.update(cx, |_, w, cx| {
        w.render_frame(cx);
        assert!(gpui_kit::component::Theme::global(cx).is_dark());
    })
    .unwrap();
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:deesser", cx))
        .unwrap();
    cx.run_until_parked();
    model.update(cx, |m, _| m.log_window = None);
    log.update(cx, |_, w, _| w.remove_window()).unwrap();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn pitch_unit_switch_rejects_out_of_range_semitones(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    for invalid in ["20", "-13", "12000"] {
        set_number(&view, window, NumberField::Pitch, invalid, cx);
        window
            .update(cx, |_, w, cx| {
                view.update(cx, |v, cx| v.set_pitch_unit(PitchUnit::Percent, w, cx))
            })
            .unwrap();
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, cx| v.draft(cx).pitch_unit),
            PitchUnit::Semitones
        );
        assert_eq!(
            view.read_with(cx, |v, cx| v
                .draft(cx)
                .number_text(NumberField::Pitch)
                .to_string()),
            invalid
        );
        assert!(view.read_with(cx, |v, cx| v.vm.read(cx).error.is_some()));
    }
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn invalid_draft_can_be_discarded_on_quit(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "-", cx);

    model.update(cx, |m, cx| m.request_quit(cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).discard_target
        == CloseTarget::Application));
    assert!(model.read_with(cx, |m, _| !m.closing && !m.quit_requested));

    view.update(cx, |v, cx| v.discard_and_close(cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.closing));
    assert!(!dir.exists());
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn close_retries_after_explicit_save_failure(cx: &mut TestAppContext) {
    let dir = directory();
    std::fs::write(&dir, "not a directory").unwrap();
    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "3", cx);

    view.update(cx, |v, cx| v.save(CloseTarget::None, cx));
    cx.run_until_parked();
    assert!(view.read_with(cx, |v, cx| {
        v.vm.read(cx).error.is_some() && v.vm.read(cx).discard_target == CloseTarget::None
    }));

    std::fs::remove_file(&dir).unwrap();
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_none()
        && m.saved.pitch.semitones == 3.));
    std::fs::remove_file(dir.join("settings.ini")).unwrap();
    std::fs::remove_dir(dir).unwrap();
}

#[gpui_kit::test]
fn unmodified_settings_close_skips_disk_write_and_failed_close_allows_discard(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    std::fs::write(&dir, "not a directory").unwrap();

    let (model, window, view) = open(cx, &dir);
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
    assert!(window.update(cx, |_, _, _| ()).is_err());

    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "6.5", cx);
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_some()));
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).discard_target
        == CloseTarget::Settings
        && v.vm.read(cx).error.is_some()));

    view.update(cx, |v, cx| v.discard_and_close(cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
    assert!(window.update(cx, |_, _, _| ()).is_err());

    let (model, window, view) = open(cx, &dir);
    set_number(&view, window, NumberField::Pitch, "7", cx);
    view.update(cx, |v, cx| v.save(CloseTarget::Application, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| !m.closing));
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).discard_target
        == CloseTarget::Application));

    view.update(cx, |v, cx| v.discard_and_close(cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.closing));
    cleanup(model, window, cx);
    std::fs::remove_file(dir).unwrap();
}

#[gpui_kit::test]
fn pitch_unit_and_eq_band_edits_clear_saved_notice(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.notice = "設定を保存しました。".into();
            m.publish_host(cx);
        });
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| v.set_pitch_unit(PitchUnit::Percent, w, cx))
        })
        .unwrap();
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).notice.is_empty()));

    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.notice = "設定を保存しました。".into();
            m.publish_host(cx);
        });
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.band_count(EqKind::PostConversion, true, w, cx)
            })
        })
        .unwrap();
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).notice.is_empty()));
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn missing_device_and_unavailable_input_channel_are_labeled(cx: &mut TestAppContext) {
    use super::fields::device_choices;

    let en = Preferences {
        language: Language::En,
        section: Section::Devices,
    };
    let ja = Preferences {
        language: Language::Ja,
        section: Section::Devices,
    };
    let items = vec![String::new(), "OldMic".into()];
    let en_choices = device_choices(
        DeviceSlot::Input,
        &items,
        &en,
        BackendKind::Cpal,
        Some("OldMic"),
    );
    assert_eq!(
        en_choices[1].label,
        SharedString::from("OldMic (not detected)")
    );
    let ja_choices = device_choices(
        DeviceSlot::Input,
        &items,
        &ja,
        BackendKind::Cpal,
        Some("OldMic"),
    );
    assert_eq!(ja_choices[1].label, SharedString::from("OldMic（未検出）"));

    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| v.set_input_channel(4, w, cx));
        })
        .unwrap();
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.rates = Some(DeviceSampleRates {
                channels: vec![DeviceChannels {
                    sample_rate: 48000,
                    input: 2,
                    output: 2,
                }],
                input: vec![48000],
                output: vec![48000],
                common: vec![48000],
            });
            m.publish_host(cx);
        });
        cx.notify();
    });
    navigate(&model, window, Section::Devices, cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("input-channel:4").is_some());
        })
        .unwrap();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn initial_device_choices_do_not_duplicate_empty_default_and_backend_switch_clears_stale_items(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    view.read_with(cx, |v, _| {
        for slot in DeviceSlot::ALL {
            assert_eq!(v.selects.device(slot).items.as_slice(), &[String::new()]);
        }
    });
    view.update(cx, |v, _| {
        for (slot, items) in [
            (DeviceSlot::Input, vec![String::new(), "Old Mic".into()]),
            (
                DeviceSlot::Output,
                vec![String::new(), "Old Speaker".into()],
            ),
            (
                DeviceSlot::Preview,
                vec![String::new(), "Old Headphones".into()],
            ),
        ] {
            let select = v.selects.device_mut(slot);
            select.items = items;
            select.missing = Some("Old Missing".into());
        }
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.vm.update(cx, |m, cx| {
                    m.draft.set_device(DeviceSlot::Input, "Old Mic".into());
                    m.publish_host(cx);
                });

                v.refresh_choices(w, cx);
            });
        })
        .unwrap();
    let current_backend = view.read_with(cx, |v, cx| v.draft(cx).backend);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| v.set_backend(current_backend, w, cx));
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert!(!v.pending(cx));
        assert_eq!(v.draft(cx).device(DeviceSlot::Input), "Old Mic");
        assert_eq!(
            v.selects.device(DeviceSlot::Input).items.as_slice(),
            &[String::new(), "Old Mic".into()]
        );
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.reset_device_choices(w, cx);
                v.apply_discovery(Err("discovery failed".into()), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert_eq!(v.vm.read(cx).device_error, "discovery failed");
        for slot in DeviceSlot::ALL {
            let select = v.selects.device(slot);
            assert_eq!(select.items.as_slice(), &[String::new()]);
            assert_eq!(select.missing, None);
            assert_eq!(v.draft(cx).device(slot), "");
        }
    });
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn asio_discovery_ignores_unused_cpal_output_and_preview_devices(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.draft.set_device(DeviceSlot::Input, "ASIO Driver".into());
            m.draft
                .set_device(DeviceSlot::Output, "Old CPAL Out".into());
            m.draft
                .set_device(DeviceSlot::Preview, "Old CPAL Preview".into());
            m.publish_host(cx);
        });
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.apply_discovery(
                    Ok((
                        DeviceChoices {
                            inputs: vec!["ASIO Driver".into()],
                            outputs: Vec::new(),
                            resolved: BackendKind::Asio,
                        },
                        Ok(None),
                    )),
                    w,
                    cx,
                );
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert!(v.vm.read(cx).device_error.is_empty());
        for slot in DeviceSlot::ALL {
            assert_eq!(v.selects.device(slot).missing, None);
        }
    });
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn missing_device_message_is_not_overwritten_by_rate_lookup_failure(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.draft.set_device(DeviceSlot::Input, "MissingMic".into());
            m.publish_host(cx);
        });
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.apply_discovery(
                    Ok((
                        DeviceChoices {
                            inputs: vec!["PresentMic".into()],
                            outputs: vec!["PresentOut".into()],
                            resolved: BackendKind::Cpal,
                        },
                        Err("raw backend error".into()),
                    )),
                    w,
                    cx,
                );
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert_eq!(
            v.vm.read(cx).device_error,
            "設定された音声デバイスが見つかりません。接続とデバイス選択を確認してください。"
        );
    });
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn closing_disables_settings_navigation_and_overview_stage_buttons(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    navigate(&model, window, Section::Overview, cx);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.discard_target = CloseTarget::Settings;
            m.publish_host(cx);
        });
    });
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.click("stage-inputEq", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::InputEq
    );
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).discard_target
        == CloseTarget::None));

    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.discard_target = CloseTarget::Settings;
            m.publish_host(cx);
        });
    });
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.click("nav-overview", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::Overview
    );
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).discard_target
        == CloseTarget::None));

    model.update(cx, |m, cx| {
        m.quit_requested = true;
        cx.notify();
    });
    cx.run_until_parked();
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.click("nav-devices", cx);
            w.click("stage-inputEq", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::Overview
    );

    model.update(cx, |m, cx| {
        m.quit_requested = false;
        m.closing = true;
        cx.notify();
    });
    cx.run_until_parked();
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.click("nav-devices", cx);
            w.click("stage-inputEq", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::Overview
    );
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn out_of_range_input_and_output_channels_still_offer_valid_device_channels(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_input_channel(4, w, cx);
                v.set_output_channels(vec![3, 4], w, cx);
            });
        })
        .unwrap();
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.rates = Some(DeviceSampleRates {
                channels: vec![DeviceChannels {
                    sample_rate: 48000,
                    input: 2,
                    output: 2,
                }],
                input: vec![48000],
                output: vec![48000],
                common: vec![48000],
            });
            m.publish_host(cx);
        });
        cx.notify();
    });
    navigate(&model, window, Section::Devices, cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            for id in [
                "input-channel:1",
                "input-channel:2",
                "input-channel:4",
                "output-channel:1",
                "output-channel:2",
                "output-channel:3",
                "output-channel:4",
            ] {
                assert!(w.try_find(id).is_some(), "{id}");
            }
            w.click("input-channel:1", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(view.read_with(cx, |v, cx| v.draft(cx).input_channel), 1);
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn asio_unselected_shows_rate_hint_and_preview_device_change_skips_rediscovery(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.draft.backend = BackendKind::Asio;
            m.draft.device.clear();
            m.publish_host(cx);
        });
        cx.notify();
    });
    navigate(&model, window, Section::Devices, cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            assert!(w.try_find("device-select-hint").is_some());
        })
        .unwrap();

    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.draft.backend = BackendKind::Cpal;
            m.rates = Some(DeviceSampleRates {
                channels: vec![DeviceChannels {
                    sample_rate: 48000,
                    input: 2,
                    output: 2,
                }],
                input: vec![48000],
                output: vec![48000],
                common: vec![48000],
            });
            m.publish_host(cx);
        });
        cx.notify();
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, "Headphones".into(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert!(!v.pending(cx));
        assert!(v.vm.read(cx).rates.is_some());
        assert_eq!(v.draft(cx).device(DeviceSlot::Preview), "Headphones");
    });
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn unsaved_settings_draft_blocks_audio_start(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open_with_options(
        cx,
        &dir,
        Options {
            backend: crate::backend::BackendKind::Cpal,
            pitch_unit: "percent".into(),
            pitch: crate::pitch::PitchSettings {
                semitones: 3.,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    assert!(model.read_with(cx, |m, cx| m.can_start(cx)));
    set_number(&view, window, NumberField::Pitch, "200", cx);
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, cx| {
        m.has_unsaved_audio_draft() && !m.can_start(cx)
    }));
    view.update(cx, |v, cx| v.save(CloseTarget::None, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, cx| {
        !m.has_unsaved_audio_draft() && m.can_start(cx) && m.saved.pitch.semitones == 12.
    }));
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn percent_pitch_unmodified_open_does_not_block_audio_start(cx: &mut TestAppContext) {
    let dir = directory();
    let options = Options {
        backend: BackendKind::Cpal,
        pitch_unit: "percent".into(),
        pitch: crate::pitch::PitchSettings {
            semitones: 7.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let (model, window, _view) = open_with_options(cx, &dir, options);
    assert!(model.read_with(cx, |m, cx| {
        !m.has_unsaved_audio_draft() && m.can_start(cx)
    }));
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn asio_unsupported_sample_rate_rejects_options(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.draft.backend = BackendKind::Asio;
            m.draft.sample_rate = 44100;
            m.rates = Some(DeviceSampleRates {
                channels: vec![DeviceChannels {
                    sample_rate: 48000,
                    input: 2,
                    output: 2,
                }],
                input: vec![48000],
                output: vec![48000],
                common: vec![48000],
            });
            m.rate_source = Some(crate::gui::model::DiscoveredRates {
                backend: BackendKind::Asio,
                input: m.draft.device.clone(),
                output: m.draft.output_device.clone(),
                resolved: BackendKind::Asio,
                rates: m.rates.clone().unwrap(),
            });
            m.publish_host(cx);
        });
        cx.notify();
    });
    let error = view.read_with(cx, |v, cx| v.options(cx).unwrap_err());
    assert_eq!(error.field, Some(ErrorField::SampleRate));
    assert_eq!(
        model.read_with(cx, |m, cx| m.start_blocked_message(cx)),
        Some("選択中のサンプルレートには対応していません。")
    );
    assert!(model.read_with(cx, |m, cx| {
        m.has_unsaved_audio_draft() && !m.can_start(cx)
    }));

    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    assert!(view.read_with(cx, |v, cx| v.vm.read(cx).discard_target
        == CloseTarget::Settings));

    let saved = view.read_with(cx, |v, cx| v.draft(cx).to_options().unwrap());
    model.update(cx, |m, _| {
        m.saved = saved.clone();
        m.persisted = Some(crate::gui::model::PersistedSnapshot::new(
            saved,
            m.preferences,
        ));
    });
    assert_eq!(
        model.read_with(cx, |m, cx| m.start_blocked_message(cx)),
        Some("選択中のサンプルレートには対応していません。")
    );
    view.update(cx, |v, cx| v.save(CloseTarget::Settings, cx));
    cx.run_until_parked();
    assert!(model.read_with(cx, |m, _| m.settings.is_none()));
    assert!(!dir.exists());
    assert!(window.update(cx, |_, _, _| ()).is_err());
}

#[gpui_kit::test]
fn opening_details_clears_discard_target_and_notice_when_switching_mode(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(
        &view,
        window,
        ToggleField::EqEnabled(EqKind::Input),
        true,
        cx,
    );
    navigate(&model, window, Section::InputEq, cx);
    view.update(cx, |v, cx| {
        v.vm.update(cx, |m, cx| {
            m.discard_target = CloseTarget::Settings;
            m.notice = "設定を保存しました。".into();
            m.publish_host(cx);
        });
        cx.notify();
    });
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:inputEq", cx))
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |v, cx| {
        assert_eq!(v.draft(cx).eq(EqKind::Input).mode, UiMode::Pro);
        assert!(v.vm.read(cx).discard_target == CloseTarget::None);
        assert!(v.vm.read(cx).notice.is_empty());
    });
    window
        .update(cx, |_, w, cx| click_in_content(w, "details:inputEq", cx))
        .unwrap();
    cx.run_until_parked();
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn simple_slider_is_reachable_by_tab_and_arrows_change_value(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    navigate(&model, window, Section::Deesser, cx);
    let field = NumberField::DeesserRangeDb;
    let before = view.read_with(cx, |v, cx| {
        v.draft(cx).number_text(field).parse::<f64>().unwrap()
    });
    let focus = view.read_with(cx, |v, _| {
        v.numbers[&field]
            .slider_focus
            .clone()
            .expect("simple slider focus")
    });
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.focus_next(cx);
            w.render_frame(cx);
            let mut reached = focus.is_focused(w);
            for _ in 0..64 {
                if reached {
                    break;
                }
                w.press("tab", cx);
                w.render_frame(cx);
                reached = focus.is_focused(w);
            }
            assert!(reached, "SimpleSlider should be a Tab stop");
            w.press("right", cx);
        })
        .unwrap();
    cx.run_until_parked();
    let after = view.read_with(cx, |v, cx| {
        v.draft(cx).number_text(field).parse::<f64>().unwrap()
    });
    assert!(after > before, "before={before} after={after}");

    set_number(&view, window, field, "-", cx);
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            focus.focus(w, cx);
            w.render_frame(cx);
            assert!(focus.is_focused(w));
            w.press("right", cx);
            w.press("left", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).number_text(field).to_string()),
        "-"
    );
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn simple_slider_thumb_click_focuses_and_arrows_change_value(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    navigate(&model, window, Section::Deesser, cx);
    let field = NumberField::DeesserRangeDb;
    let before = view.read_with(cx, |v, cx| {
        v.draft(cx).number_text(field).parse::<f64>().unwrap()
    });
    let focus = view.read_with(cx, |v, _| {
        v.numbers[&field]
            .slider_focus
            .clone()
            .expect("simple slider focus")
    });
    let slider_id = SharedString::from(format!("slider:{}", field.id()));
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.focus_next(cx);
            w.render_frame(cx);
            if focus.is_focused(w) {
                w.press("tab", cx);
                w.render_frame(cx);
            }
            assert!(!focus.is_focused(w), "focus must start off the slider");
            w.within(slider_id).click(("slider-thumb", 0u32), cx);
            w.render_frame(cx);
            assert!(
                focus.is_focused(w),
                "clicking SliderThumb should focus SimpleSlider"
            );
            w.press("right", cx);
        })
        .unwrap();
    cx.run_until_parked();
    let after = view.read_with(cx, |v, cx| {
        v.draft(cx).number_text(field).parse::<f64>().unwrap()
    });
    assert!(after > before, "before={before} after={after}");
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn blocked_simple_slider_skips_tab_allows_leave_and_ignores_click(cx: &mut TestAppContext) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    set_toggle(&view, window, ToggleField::DeesserEnabled, true, cx);
    navigate(&model, window, Section::Deesser, cx);
    let field = NumberField::DeesserRangeDb;
    set_number(&view, window, field, "-", cx);
    let focus = view.read_with(cx, |v, _| {
        v.numbers[&field]
            .slider_focus
            .clone()
            .expect("simple slider focus")
    });
    let slider_id = SharedString::from(format!("slider:{}", field.id()));
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            w.focus_next(cx);
            w.render_frame(cx);
            for _ in 0..64 {
                assert!(
                    !focus.is_focused(w),
                    "blocked SimpleSlider must not be a Tab stop"
                );
                w.press("tab", cx);
                w.render_frame(cx);
            }
            focus.focus(w, cx);
            w.render_frame(cx);
            assert!(focus.is_focused(w));
            w.press("tab", cx);
            w.render_frame(cx);
            assert!(
                !focus.is_focused(w),
                "blocked && focused SimpleSlider must leave on Tab"
            );
            // Disabled SliderThumb is not hittable; click the tracked wrapper instead.
            w.click(slider_id, cx);
            w.render_frame(cx);
            assert!(
                !focus.is_focused(w),
                "click must not refocus a blocked SimpleSlider"
            );
            w.press("right", cx);
            w.press("left", cx);
        })
        .unwrap();
    cx.run_until_parked();
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).number_text(field).to_string()),
        "-"
    );
    drag_slider(window, field, 0.9, cx);
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).number_text(field).to_string()),
        "-"
    );
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn set_device_missing_detection_uses_discovered_across_alias_and_missing_round_trips(
    cx: &mut TestAppContext,
) {
    let dir = directory();
    let (model, window, view) = open(cx, &dir);
    let labeled = "Headphones [out-2]";
    let missing_msg = DeviceWarning::Missing.message();
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.vm.update(cx, |m, cx| {
                    m.draft.backend = BackendKind::Cpal;
                    m.publish_host(cx);
                });

                v.apply_discovery(
                    Ok((
                        DeviceChoices {
                            inputs: vec!["Mic [in-1]".into()],
                            outputs: vec![labeled.into()],
                            resolved: BackendKind::Cpal,
                        },
                        Ok(None),
                    )),
                    w,
                    cx,
                );
            });
        })
        .unwrap();
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, "Headphones".into(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        let select = v.selects.device(DeviceSlot::Preview);
        assert_eq!(select.discovered.as_slice(), &[labeled.to_string()]);
        assert_eq!(select.missing, None);
        assert!(v.vm.read(cx).device_error.is_empty());
        assert_eq!(
            select.items.as_slice(),
            &[String::new(), labeled.into(), "Headphones".into()]
        );
    });
    // Reselecting the CPAL alias must not flip the device to missing.
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, "Headphones".into(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert_eq!(v.selects.device(DeviceSlot::Preview).missing, None);
        assert!(v.vm.read(cx).device_error.is_empty());
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, "Speaker [out-1]".into(), w, cx);
                v.set_device(DeviceSlot::Preview, "Headphones".into(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert_eq!(v.selects.device(DeviceSlot::Preview).missing, None);
        assert!(v.vm.read(cx).device_error.is_empty());
    });

    // Missing preview must leave items after switching away, and stay missing if reselected.
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, "OldHeadphones".into(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        let select = v.selects.device(DeviceSlot::Preview);
        assert_eq!(select.missing.as_deref(), Some("OldHeadphones"));
        assert_eq!(v.vm.read(cx).device_error, missing_msg);
        assert_eq!(
            select.items.as_slice(),
            &[String::new(), labeled.into(), "OldHeadphones".into()]
        );
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, String::new(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        let select = v.selects.device(DeviceSlot::Preview);
        assert_eq!(select.missing, None);
        assert!(v.vm.read(cx).device_error.is_empty());
        assert_eq!(select.items.as_slice(), &[String::new(), labeled.into()]);
        assert!(!select.items.iter().any(|item| item == "OldHeadphones"));
    });
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_device(DeviceSlot::Preview, "OldHeadphones".into(), w, cx);
            });
        })
        .unwrap();
    view.read_with(cx, |v, cx| {
        assert_eq!(
            v.selects.device(DeviceSlot::Preview).missing.as_deref(),
            Some("OldHeadphones")
        );
        assert_eq!(v.vm.read(cx).device_error, missing_msg);
    });
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn chain_navigation_follows_processing_order_and_can_toggle_another_section(
    cx: &mut TestAppContext,
) {
    let (model, window, view) = open(cx, &directory());
    let field = ToggleField::NoiseGateEnabled;
    let initial = view.read_with(cx, |v, cx| v.draft(cx).toggle(field));
    let toggle = SharedString::from(format!("chain-toggle:{}", field.id()));
    window
        .update(cx, |_, w, cx| {
            w.render_frame(cx);
            let mut previous = w.find("nav-overview").bounds().top();
            for section in std::iter::once(Section::Devices).chain(Section::CHAIN) {
                let button = SharedString::from(format!("nav-{}", section.id()));
                let next = w.find(button).bounds().top();
                assert!(next > previous, "{} appears out of order", section.id());
                previous = next;
            }
            w.click(toggle.clone(), cx);
        })
        .unwrap();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::Voice
    );
    assert_ne!(
        view.read_with(cx, |v, cx| v.draft(cx).toggle(field)),
        initial
    );
    model.update(cx, |m, cx| {
        m.saving = true;
        cx.notify();
    });
    window
        .update(cx, |_, w, cx| {
            w.click(toggle.clone(), cx);
            w.click("nav-devices", cx);
        })
        .unwrap();
    assert_eq!(
        model.read_with(cx, |m, _| m.preferences.section),
        Section::Voice
    );
    assert_ne!(
        view.read_with(cx, |v, cx| v.draft(cx).toggle(field)),
        initial
    );
    model.update(cx, |m, cx| {
        m.saving = false;
        cx.notify();
    });
    window.update(cx, |_, w, cx| w.click(toggle, cx)).unwrap();
    assert_eq!(
        view.read_with(cx, |v, cx| v.draft(cx).toggle(field)),
        initial
    );
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn every_filter_preview_reacts_to_its_edits_and_isolates_invalid_inputs(cx: &mut TestAppContext) {
    let (model, window, view) = open(cx, &directory());
    let cases = [
        (
            Section::InputEq,
            NumberField::EqBand(EqKind::Input, 0, EqBandField::GainDb),
            "6",
        ),
        (Section::Limiter, NumberField::LimiterCeilingDb, "-6"),
        (Section::NoiseGate, NumberField::GateAttackMs, "45"),
        (Section::Dereverb, NumberField::DereverbAmount, "0.85"),
        (Section::Deesser, NumberField::DeesserRangeDb, "9"),
        (Section::Compressor, NumberField::CompressorRatio, "8"),
        (
            Section::PreConversionEq,
            NumberField::EqBand(EqKind::PreConversion, 0, EqBandField::GainDb),
            "6",
        ),
        (Section::Voice, NumberField::Pitch, "5"),
        (
            Section::PostConversionEq,
            NumberField::EqBand(EqKind::PostConversion, 0, EqBandField::GainDb),
            "6",
        ),
        (Section::AutoLevel, NumberField::LevelTargetDb, "-16"),
        (
            Section::PostCompressor,
            NumberField::PostCompressorThresholdDb,
            "-18",
        ),
        (Section::Reverb, NumberField::ReverbMix, "0.6"),
    ];
    for (section, field, valid) in cases {
        navigate(&model, window, section, cx);
        let plot = SharedString::from(format!("section-plot:{}:0", section.id()));
        let invalid = SharedString::from(format!("section-preview-invalid:{}", section.id()));
        window
            .update(cx, |_, w, _| assert!(w.find(plot.clone()).visible()))
            .unwrap();
        let before = view.read_with(cx, |v, cx| v.section_preview(section, cx).unwrap());
        set_number(&view, window, field, valid, cx);
        let after = view.read_with(cx, |v, cx| v.section_preview(section, cx).unwrap());
        assert_ne!(after.graphs, before.graphs, "{}", section.id());

        set_number(&view, window, field, "-", cx);
        window
            .update(cx, |_, w, cx| {
                w.render_frame(cx);
                assert!(w.try_find(plot.clone()).is_none());
                assert!(w.find(invalid.clone()).visible());
            })
            .unwrap();
        let neighbor = if section == Section::AutoLevel {
            Section::PostCompressor
        } else {
            Section::AutoLevel
        };
        navigate(&model, window, neighbor, cx);
        window
            .update(cx, |_, w, _| {
                assert!(w
                    .find(SharedString::from(format!(
                        "section-plot:{}:0",
                        neighbor.id()
                    )))
                    .visible());
            })
            .unwrap();
        set_number(&view, window, field, valid, cx);
        navigate(&model, window, section, cx);
        window
            .update(cx, |_, w, _| {
                assert!(w.try_find(invalid).is_none());
                assert!(w.find(plot).visible());
            })
            .unwrap();
    }
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn inline_details_scroll_below_the_fixed_preview_and_collapse_when_disabled(
    cx: &mut TestAppContext,
) {
    let (model, window, view) = open(cx, &directory());
    for (section, detail_field) in [
        (Section::Voice, "field:/voice/pitchAlgorithm"),
        (Section::InputEq, "field:/inputEq/bands/0/frequency"),
        (Section::Deesser, "field:/deesser/frequencyHz"),
        (Section::Devices, "field:/devices/backend"),
    ] {
        if section != Section::Devices {
            set_toggle(&view, window, super::primary_toggle(section), true, cx);
        }
        navigate(&model, window, section, cx);
        let button = SharedString::from(format!("details:{}", section.id()));
        let plot = SharedString::from(format!("section-plot:{}:0", section.id()));
        window
            .update(cx, |_, w, cx| {
                assert!(w.try_find("details-content").is_none());
                let plot_before = section
                    .filter_stage()
                    .map(|_| w.find(plot.clone()).bounds());
                click_in_content(w, button.clone(), cx);
                scroll_in_content(w, detail_field, cx);
                assert!(w.find(detail_field).visible());
                assert!(w.find("details-content").visible());
                if let Some(bounds) = plot_before {
                    assert!(w.find(plot.clone()).visible());
                    assert_eq!(w.find(plot.clone()).bounds(), bounds);
                }
                if section == Section::InputEq {
                    let original = view.read(cx).draft(cx).input_eq.bands.len();
                    click_in_content(w, "add-band", cx);
                    assert_eq!(view.read(cx).draft(cx).input_eq.bands.len(), original + 1);
                    click_in_content(w, "remove-band", cx);
                    assert_eq!(view.read(cx).draft(cx).input_eq.bands.len(), original);
                }
                click_in_content(w, button.clone(), cx);
                w.render_frame(cx);
                assert!(w.try_find("details-content").is_none());
            })
            .unwrap();
    }
    navigate(&model, window, Section::Deesser, cx);
    window
        .update(cx, |_, w, cx| {
            click_in_content(w, "details:deesser", cx);
            w.click("chain-toggle:/deesser/enabled", cx);
            w.render_frame(cx);
            assert!(w.try_find("details-content").is_none());
            assert!(w.find("section-plot:deesser:0").visible());
        })
        .unwrap();
    assert!(!view.read_with(cx, |v, cx| v
        .vm
        .read(cx)
        .expanded_details
        .contains(&Section::Deesser)));
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn unsaved_sample_rate_and_pitch_changes_keep_every_section_preview_visible(
    cx: &mut TestAppContext,
) {
    let mut options = Options::default();
    options.pitch.algorithm = PitchAlgorithm::StftAsym;
    let (model, window, view) = open_with_options(cx, &directory(), options);
    window
        .update(cx, |_, w, cx| {
            view.update(cx, |v, cx| {
                v.set_sample_rate(44_100, w, cx);
                assert!(v.section_preview(Section::Voice, cx).is_err());
                v.set_pitch_algorithm(PitchAlgorithm::TdPsola, w, cx);
                assert_eq!(v.vm.read(cx).base.sample_rate, 48_000);
                assert_eq!(v.vm.read(cx).base.pitch.algorithm, PitchAlgorithm::StftAsym);
                assert_eq!(v.draft(cx).sample_rate, 44_100);
                assert_eq!(v.draft(cx).pitch_algorithm, PitchAlgorithm::TdPsola);
            })
        })
        .unwrap();

    for section in Section::CHAIN {
        navigate(&model, window, section, cx);
        window
            .update(cx, |_, w, _| {
                assert!(w
                    .find(SharedString::from(format!(
                        "section-plot:{}:0",
                        section.id()
                    )))
                    .visible());
            })
            .unwrap();
    }
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn minimum_size_keeps_preview_and_english_chain_visible_with_keyboard_editable_eq(
    cx: &mut TestAppContext,
) {
    use gpui_kit::{px, size, Focusable};
    let (model, window, view) = open(cx, &directory());
    cx.simulate_window_resize(window, size(px(820.), px(520.)));
    set_toggle(
        &view,
        window,
        ToggleField::EqEnabled(EqKind::Input),
        true,
        cx,
    );
    navigate(&model, window, Section::InputEq, cx);

    let gain = NumberField::EqBand(EqKind::Input, 0, EqBandField::GainDb);
    let frequency = NumberField::EqBand(EqKind::Input, 0, EqBandField::Frequency);
    let (slider, number) = view.read_with(cx, |v, cx| {
        (
            v.numbers[&gain].slider_focus.clone().unwrap(),
            v.numbers[&frequency].input.read(cx).focus_handle(cx),
        )
    });
    window
        .update(cx, |_, w, cx| {
            assert_eq!(w.viewport_size(), size(px(820.), px(520.)));
            w.render_frame(cx);
            assert!(gpui_kit::base::test_support::texts(w)
                .iter()
                .any(|text| text.text() == "Signal chain (in ↓ out)" && text.visible()));
            for (id, expected) in [
                ("nav-inputEq", "1  Input EQ"),
                ("nav-postCompressor", "11  Post-conversion compressor"),
            ] {
                let button = w.find(id);
                assert!(button.visible());
                assert_eq!(button.label(), Some(expected));
            }

            let original = w.find("section-preview:inputEq").bounds();
            click_in_content(w, "details:inputEq", cx);
            scroll_in_content(w, "field:/inputEq/bands/0/frequency", cx);
            assert!(w.find("field:/inputEq/bands/0/frequency").visible());
            assert!(w.find("section-preview:inputEq").visible());
            assert_eq!(w.find("section-preview:inputEq").bounds(), original);

            for (focus, key) in [(&slider, "right"), (&number, "up")] {
                for _ in 0..64 {
                    if focus.is_focused(w) {
                        break;
                    }
                    w.press("tab", cx);
                    w.render_frame(cx);
                }
                assert!(focus.is_focused(w), "expected a Tab stop for {key}");
                w.press(key, cx);
            }
        })
        .unwrap();
    cx.run_until_parked();
    view.read_with(cx, |v, cx| {
        assert!(v.draft(cx).number_text(gain).parse::<f64>().unwrap() > 0.);
        assert!(v.draft(cx).number_text(frequency).parse::<f64>().unwrap() > 250.);
        assert!(v.vm.read(cx).expanded_details.contains(&Section::InputEq));
    });
    cleanup(model, window, cx);
}

#[gpui_kit::test]
fn hpf_preview_ignores_incomplete_inactive_eq_while_save_still_validates_it(
    cx: &mut TestAppContext,
) {
    let (model, window, view) = open(cx, &directory());
    let field = NumberField::EqBand(EqKind::Input, 0, EqBandField::GainDb);
    set_toggle(
        &view,
        window,
        ToggleField::EqEnabled(EqKind::Input),
        false,
        cx,
    );
    set_toggle(&view, window, ToggleField::RumbleFilter, true, cx);
    set_number(&view, window, field, "-", cx);
    navigate(&model, window, Section::InputEq, cx);

    view.read_with(cx, |v, cx| {
        let options = v
            .draft(cx)
            .to_stage_options(crate::audio::FilterStage::InputEq)
            .unwrap();
        assert!(options.rumble_filter);
        assert!(!options.input_eq.enabled);
        assert!(!v.section_preview(Section::InputEq, cx).unwrap().graphs[0].dimmed);
        assert_eq!(
            v.draft(cx).to_options().unwrap_err().field,
            Some(ErrorField::Number(field))
        );
    });
    window
        .update(cx, |_, w, _| {
            assert!(w.find("section-plot:inputEq:0").visible());
            assert!(w.try_find("section-preview-invalid:inputEq").is_none());
        })
        .unwrap();
    cleanup(model, window, cx);
}
