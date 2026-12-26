//! Global shortcuts for mute and the censor tone.
use crate::mute::Mute;
use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::Duration,
};

pub const MUTE_HOTKEY_LABEL: &str = "Ctrl+Shift+M";
pub const CENSOR_HOTKEY_LABEL: &str = "Ctrl+Shift+B";

struct HotkeyState {
    _manager: GlobalHotKeyManager,
}

/// Keeps the platform hotkey registration alive for the app lifetime.
pub struct AudioHotkeys {
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    events: Mutex<Option<JoinHandle<()>>>,
    /// Held on macOS where the manager must live on the main thread.
    _main_thread: Option<HotkeyState>,
    censor_id: Option<u32>,
}

impl AudioHotkeys {
    /// Registers the shortcuts and applies their events to `output` as they arrive,
    /// so a short hold is never collapsed by UI polling.
    pub fn start(output: Arc<Mute>) -> Result<Self, String> {
        let modifiers = Some(Modifiers::CONTROL | Modifiers::SHIFT);
        let mute = HotKey::new(modifiers, Code::KeyM);
        let censor = HotKey::new(modifiers, Code::KeyB);
        let mute_id = mute.id();
        #[cfg(target_os = "macos")]
        {
            let (state, censor_id) = register(mute, censor)?;
            let stop = Arc::new(AtomicBool::new(false));
            let events = spawn_event_thread(&stop, output, mute_id, censor_id)?;
            return Ok(Self {
                stop,
                worker: Mutex::new(None),
                events: Mutex::new(Some(events)),
                _main_thread: Some(state),
                censor_id,
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            let stop = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let stop_flag = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("audio-hotkeys".into())
                .spawn(move || match register(mute, censor) {
                    Ok((state, censor_id)) => {
                        let _ = ready_tx.send(Ok(censor_id));
                        pump_hotkey_messages(&stop_flag);
                        drop(state);
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                })
                .map_err(|error| format!("Mute hotkey thread: {error}"))?;
            match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(censor_id)) => {
                    let events = match spawn_event_thread(&stop, output, mute_id, censor_id) {
                        Ok(events) => events,
                        Err(error) => {
                            stop.store(true, Ordering::Release);
                            let _ = worker.join();
                            return Err(error);
                        }
                    };
                    Ok(Self {
                        stop,
                        worker: Mutex::new(Some(worker)),
                        events: Mutex::new(Some(events)),
                        _main_thread: None,
                        censor_id,
                    })
                }
                Ok(Err(error)) => {
                    let _ = worker.join();
                    Err(error)
                }
                Err(_) => {
                    stop.store(true, Ordering::Release);
                    let _ = worker.join();
                    Err("Mute hotkey registration timed out".into())
                }
            }
        }
    }

    pub fn censor_available(&self) -> bool {
        self.censor_id.is_some()
    }
}

impl Drop for AudioHotkeys {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for handle in [&self.worker, &self.events] {
            if let Some(thread) = handle.lock().expect("hotkey thread lock").take() {
                let _ = thread.join();
            }
        }
    }
}

fn spawn_event_thread(
    stop: &Arc<AtomicBool>,
    output: Arc<Mute>,
    mute_id: u32,
    censor_id: Option<u32>,
) -> Result<JoinHandle<()>, String> {
    let stop = Arc::clone(stop);
    thread::Builder::new()
        .name("audio-hotkey-events".into())
        .spawn(move || {
            let receiver = GlobalHotKeyEvent::receiver();
            while !stop.load(Ordering::Acquire) {
                if let Ok(event) = receiver.recv_timeout(Duration::from_millis(50)) {
                    apply_event(&output, event, mute_id, censor_id);
                }
            }
        })
        .map_err(|error| format!("Hotkey event thread: {error}"))
}

fn apply_event(output: &Mute, event: GlobalHotKeyEvent, mute_id: u32, censor_id: Option<u32>) {
    if event.id == mute_id && event.state == HotKeyState::Pressed {
        output.toggle();
    } else if Some(event.id) == censor_id {
        output
            .censor_key_held
            .store(event.state == HotKeyState::Pressed, Ordering::Relaxed);
    }
}

fn register(mute: HotKey, censor: HotKey) -> Result<(HotkeyState, Option<u32>), String> {
    let manager = GlobalHotKeyManager::new().map_err(|error| format!("Mute hotkey: {error}"))?;
    manager
        .register(mute)
        .map_err(|error| format!("Mute hotkey register failed: {error}"))?;
    let censor_id = manager.register(censor).ok().map(|()| censor.id());
    Ok((HotkeyState { _manager: manager }, censor_id))
}

#[cfg(windows)]
fn pump_hotkey_messages(stop: &AtomicBool) {
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, PeekMessageW, TranslateMessage, MSG, PM_REMOVE, WM_QUIT,
    };
    while !stop.load(Ordering::Acquire) {
        // SAFETY: drains this thread's queue so RegisterHotKey callbacks can fire.
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    return;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn pump_hotkey_messages(stop: &AtomicBool) {
    while !stop.load(Ordering::Acquire) {
        thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MUTE: u32 = 1;
    const CENSOR: u32 = 2;

    fn event(id: u32, state: HotKeyState) -> GlobalHotKeyEvent {
        GlobalHotKeyEvent { id, state }
    }

    #[test]
    fn short_censor_hold_reaches_output_before_release() {
        let output = Mute::shared();
        apply_event(
            &output,
            event(CENSOR, HotKeyState::Pressed),
            MUTE,
            Some(CENSOR),
        );
        assert!(output.censor_key_held.load(Ordering::Relaxed));
        apply_event(
            &output,
            event(CENSOR, HotKeyState::Released),
            MUTE,
            Some(CENSOR),
        );
        assert!(!output.censor_key_held.load(Ordering::Relaxed));
    }

    #[test]
    fn mute_toggles_on_press_only() {
        let output = Mute::shared();
        apply_event(
            &output,
            event(MUTE, HotKeyState::Pressed),
            MUTE,
            Some(CENSOR),
        );
        assert!(output.muted());
        apply_event(
            &output,
            event(MUTE, HotKeyState::Released),
            MUTE,
            Some(CENSOR),
        );
        assert!(output.muted());
        apply_event(
            &output,
            event(MUTE, HotKeyState::Pressed),
            MUTE,
            Some(CENSOR),
        );
        assert!(!output.muted());
    }

    #[test]
    fn unregistered_censor_and_foreign_ids_are_ignored() {
        let output = Mute::shared();
        apply_event(&output, event(CENSOR, HotKeyState::Pressed), MUTE, None);
        apply_event(&output, event(99, HotKeyState::Pressed), MUTE, Some(CENSOR));
        assert!(!output.censor_key_held.load(Ordering::Relaxed));
        assert!(!output.muted());
    }
}
