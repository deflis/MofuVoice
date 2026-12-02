//! Global mute hotkey. Ctrl+Shift+M toggles output mute while audio keeps running.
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

struct HotkeyState {
    _manager: GlobalHotKeyManager,
    _hotkey: HotKey,
}

/// Keeps the platform hotkey registration alive for the app lifetime.
pub struct MuteHotkey {
    stop: Arc<AtomicBool>,
    worker: Mutex<Option<JoinHandle<()>>>,
    /// Held on macOS where the manager must live on the main thread.
    _main_thread: Option<HotkeyState>,
    id: u32,
}

impl MuteHotkey {
    pub fn start() -> Result<Self, String> {
        let hotkey = HotKey::new(Some(Modifiers::CONTROL | Modifiers::SHIFT), Code::KeyM);
        let id = hotkey.id();
        #[cfg(target_os = "macos")]
        {
            let manager =
                GlobalHotKeyManager::new().map_err(|error| format!("Mute hotkey: {error}"))?;
            manager
                .register(hotkey)
                .map_err(|error| format!("Mute hotkey register failed: {error}"))?;
            return Ok(Self {
                stop: Arc::new(AtomicBool::new(false)),
                worker: Mutex::new(None),
                _main_thread: Some(HotkeyState {
                    _manager: manager,
                    _hotkey: hotkey,
                }),
                id,
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            let stop = Arc::new(AtomicBool::new(false));
            let (ready_tx, ready_rx) = std::sync::mpsc::channel();
            let stop_flag = Arc::clone(&stop);
            let worker = thread::Builder::new()
                .name("mute-hotkey".into())
                .spawn(move || match register(hotkey) {
                    Ok(state) => {
                        let _ = ready_tx.send(Ok(()));
                        pump_hotkey_messages(&stop_flag);
                        drop(state);
                    }
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                    }
                })
                .map_err(|error| format!("Mute hotkey thread: {error}"))?;
            match ready_rx.recv_timeout(Duration::from_secs(2)) {
                Ok(Ok(())) => Ok(Self {
                    stop,
                    worker: Mutex::new(Some(worker)),
                    _main_thread: None,
                    id,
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

    pub fn poll_toggle(&self) -> bool {
        let mut pressed = false;
        while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
            if event.id == self.id && event.state == HotKeyState::Pressed {
                pressed = true;
            }
        }
        pressed
    }
}

impl Drop for MuteHotkey {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.lock().expect("hotkey worker lock").take() {
            let _ = worker.join();
        }
    }
}

fn register(hotkey: HotKey) -> Result<HotkeyState, String> {
    let manager = GlobalHotKeyManager::new().map_err(|error| format!("Mute hotkey: {error}"))?;
    manager
        .register(hotkey)
        .map_err(|error| format!("Mute hotkey register failed: {error}"))?;
    Ok(HotkeyState {
        _manager: manager,
        _hotkey: hotkey,
    })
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
