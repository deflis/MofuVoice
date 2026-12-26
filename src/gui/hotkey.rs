//! Global shortcuts for mute and the censor tone.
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
    /// Held on macOS where the manager must live on the main thread.
    _main_thread: Option<HotkeyState>,
    mute_id: u32,
    censor_id: Option<u32>,
}

impl AudioHotkeys {
    pub fn start() -> Result<Self, String> {
        let modifiers = Some(Modifiers::CONTROL | Modifiers::SHIFT);
        let mute = HotKey::new(modifiers, Code::KeyM);
        let censor = HotKey::new(modifiers, Code::KeyB);
        let mute_id = mute.id();
        #[cfg(target_os = "macos")]
        {
            let (state, censor_id) = register(mute, censor)?;
            return Ok(Self {
                stop: Arc::new(AtomicBool::new(false)),
                worker: Mutex::new(None),
                _main_thread: Some(state),
                mute_id,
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
                Ok(Ok(censor_id)) => Ok(Self {
                    stop,
                    worker: Mutex::new(Some(worker)),
                    _main_thread: None,
                    mute_id,
                    censor_id,
                }),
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

    pub fn poll(&self) -> (bool, Option<bool>) {
        let mut mute = false;
        let mut censor = None;
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.state == HotKeyState::Pressed {
                mute |= event.id == self.mute_id;
            }
            if Some(event.id) == self.censor_id {
                censor = Some(event.state == HotKeyState::Pressed);
            }
        }
        (mute, censor)
    }
}

impl Drop for AudioHotkeys {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.lock().expect("hotkey worker lock").take() {
            let _ = worker.join();
        }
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
