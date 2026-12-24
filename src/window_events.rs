// Event-driven ad-block reapplication for KakaoTalk window restore/show.

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use log::{debug, warn};
use windows::Win32::Foundation::{HWND, LPARAM, WAIT_FAILED, WAIT_TIMEOUT, WPARAM};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    CHILDID_SELF, DispatchMessageW, EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_SHOW, EVENT_SYSTEM_FOREGROUND,
    EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND,
    EVENT_SYSTEM_MOVESIZESTART, MSG, MsgWaitForMultipleObjects, OBJID_WINDOW, PM_REMOVE,
    PeekMessageW, PostThreadMessageW, QS_ALLINPUT, TranslateMessage, WINEVENT_OUTOFCONTEXT,
    WINEVENT_SKIPOWNPROCESS, WM_NULL,
};

use crate::adblocker::AdBlocker;
use crate::win32::{
    class_name_wide, is_qt6_window_class_wide, wide_eq_ascii, wide_starts_with_ascii,
    window_text_wide,
};

const PID_REFRESH_INTERVAL: Duration = Duration::from_millis(5000);
const RESTORE_BURST_DURATION: Duration = Duration::from_millis(400);
const RESTORE_BURST_INTERVAL: Duration = Duration::from_millis(150);

const PENDING_NONE: u8 = 0;
const PENDING_SYNC: u8 = 1;
const PENDING_BURST: u8 = 2;

thread_local! {
    static EVENT_PENDING: Cell<u8> = const { Cell::new(PENDING_NONE) };
}

pub fn start_reapply_worker(
    adblocker: Arc<Mutex<AdBlocker>>,
    blocking_enabled: Arc<AtomicBool>,
    kakaotalk_pid: Arc<Mutex<Option<u32>>>,
    app_running: Arc<AtomicBool>,
    tray_thread: u32,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name("window-event-reapply".into())
        .spawn(move || {
            let sync = || {
                if sync_adblocker_state(&adblocker, &blocking_enabled, &kakaotalk_pid) {
                    // SAFETY: This posts a no-op to wake the tray GUI thread so its outline follows the crop.
                    let _ = unsafe { PostThreadMessageW(tray_thread, WM_NULL, WPARAM(0), LPARAM(0)) };
                }
            };
            let mut hooks: Option<WinEventHooks> = None;
            let mut last_pid_refresh = Instant::now() - PID_REFRESH_INTERVAL;
            let mut burst_until: Option<Instant> = None;

            while app_running.load(Ordering::Acquire) {
                let now = Instant::now();
                if now.duration_since(last_pid_refresh) >= PID_REFRESH_INTERVAL {
                    last_pid_refresh = now;
                    let desired_pid = if blocking_enabled.load(Ordering::Acquire)
                        || adblocker
                            .lock()
                            .is_ok_and(|blocker| blocker.has_pending_restore())
                    {
                        *kakaotalk_pid.lock().unwrap()
                    } else {
                        None
                    };

                    if hooks.as_ref().map(|h| h.pid) != desired_pid {
                        hooks = desired_pid.and_then(install_hooks);
                        clear_event_pending();
                        if desired_pid.is_some() {
                            sync();
                        }
                        burst_until = hooks
                            .as_ref()
                            .map(|_| Instant::now() + RESTORE_BURST_DURATION);
                    }
                }

                let wait_for = if burst_until.is_some_and(|deadline| now < deadline) {
                    RESTORE_BURST_INTERVAL
                } else {
                    // Messages wake immediately. With no recovery burst, the next
                    // PID refresh is the only reason to wake on a timeout.
                    (last_pid_refresh + PID_REFRESH_INTERVAL)
                        .saturating_duration_since(Instant::now())
                };

                pump_messages(wait_for);

                match take_event_pending() {
                    PENDING_BURST => {
                        debug!("KakaoTalk window event observed; syncing ad blocker state (burst)");
                        sync();
                        burst_until = Some(Instant::now() + RESTORE_BURST_DURATION);
                        continue;
                    }
                    PENDING_SYNC => {
                        debug!("KakaoTalk window event observed; syncing ad blocker state");
                        sync();
                        continue;
                    }
                    _ => {}
                }

                if burst_until.is_some_and(|deadline| Instant::now() < deadline) {
                    sync();
                } else {
                    burst_until = None;
                }
            }
        })
        .expect("failed to spawn window-event-reapply thread")
}

fn sync_adblocker_state(
    adblocker: &Arc<Mutex<AdBlocker>>,
    blocking_enabled: &Arc<AtomicBool>,
    kakaotalk_pid: &Mutex<Option<u32>>,
) -> bool {
    if let Ok(mut adblocker) = adblocker.lock() {
        if blocking_enabled.load(Ordering::Acquire) {
            let pid = *kakaotalk_pid.lock().unwrap();
            if let Some(pid) = pid {
                adblocker.apply_for_pid(pid);
            }
        } else {
            adblocker.restore_all();
        }
        return adblocker.is_qt_frame_dirty();
    }
    false
}

fn pump_messages(wait_for: Duration) {
    // SAFETY: We wait for any queued GUI message, with no object handles.
    let timeout_ms = (wait_for.as_millis() as u32).max(1);
    let wait = unsafe { MsgWaitForMultipleObjects(None, false, timeout_ms, QS_ALLINPUT) };
    if wait == WAIT_FAILED {
        warn!("window event MsgWaitForMultipleObjects failed");
        return;
    }
    if wait == WAIT_TIMEOUT {
        return;
    }

    let mut message = MSG::default();
    // SAFETY: `message` is a valid out pointer. We remove and dispatch all
    // messages on this hook thread so out-of-context WinEvent callbacks fire.
    while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
        // SAFETY: `message` was produced by PeekMessageW for this thread.
        let _ = unsafe { TranslateMessage(&message) };
        unsafe { DispatchMessageW(&message) };
    }
}

fn clear_event_pending() {
    EVENT_PENDING.with(|pending| pending.set(PENDING_NONE));
}

fn upgrade_event_pending(level: u8) {
    EVENT_PENDING.with(|pending| {
        if level > pending.get() {
            pending.set(level);
        }
    });
}

fn take_event_pending() -> u8 {
    EVENT_PENDING.with(|pending| pending.replace(PENDING_NONE))
}

struct WinEventHooks {
    pid: u32,
    hooks: Vec<HWINEVENTHOOK>,
}

impl Drop for WinEventHooks {
    fn drop(&mut self) {
        for hook in self.hooks.drain(..) {
            // SAFETY: Each hook in this vec was returned by SetWinEventHook
            // and is unhooked exactly once when the target PID changes or the
            // worker exits.
            let _ = unsafe { UnhookWinEvent(hook) };
        }
    }
}

fn install_hooks(pid: u32) -> Option<WinEventHooks> {
    let ranges = [
        (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
        (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
        (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
        (EVENT_OBJECT_CREATE, EVENT_OBJECT_HIDE),
        (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_LOCATIONCHANGE),
    ];
    let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;
    let mut hooks = Vec::new();

    for (event_min, event_max) in ranges {
        // SAFETY: We install an out-of-context WinEvent hook for a specific
        // KakaoTalk PID. The callback is a static function and this worker
        // thread pumps messages until the hook is removed.
        let hook = unsafe {
            SetWinEventHook(
                event_min,
                event_max,
                None,
                Some(win_event_proc),
                pid,
                0,
                flags,
            )
        };
        if hook.is_invalid() {
            warn!("failed to install WinEvent hook {event_min}-{event_max} for pid {pid}");
        } else {
            hooks.push(hook);
        }
    }

    if hooks.is_empty() {
        None
    } else {
        debug!(
            "installed {} WinEvent hooks for KakaoTalk pid {pid}",
            hooks.len()
        );
        Some(WinEventHooks { pid, hooks })
    }
}

unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    idobject: i32,
    idchild: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    if hwnd.is_invalid() {
        return;
    }
    if idobject != OBJID_WINDOW.0 || idchild != CHILDID_SELF as i32 {
        return;
    }
    let current = EVENT_PENDING.get();
    if current == PENDING_BURST {
        return;
    }
    let level = pending_level_for_event(event, hwnd);
    if level > current {
        upgrade_event_pending(level);
    }
}

fn pending_level_for_event(event: u32, hwnd: HWND) -> u8 {
    if matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MINIMIZEEND) {
        return PENDING_BURST;
    }
    if event == EVENT_SYSTEM_MINIMIZESTART {
        return PENDING_SYNC;
    }
    if matches!(event, EVENT_SYSTEM_MOVESIZESTART | EVENT_SYSTEM_MOVESIZEEND) {
        let mut buf = [0u16; 256];
        if is_qt6_window_class_wide(class_name_wide(hwnd, &mut buf)) {
            return if event == EVENT_SYSTEM_MOVESIZEEND {
                PENDING_BURST
            } else {
                PENDING_SYNC
            };
        }
        return PENDING_NONE;
    }

    if !matches!(
        event,
        EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW | EVENT_OBJECT_HIDE | EVENT_OBJECT_LOCATIONCHANGE
    ) {
        return PENDING_NONE;
    }

    if event == EVENT_OBJECT_LOCATIONCHANGE {
        let mut buf = [0u16; 256];
        let class = class_name_wide(hwnd, &mut buf);
        return if wide_eq_ascii(class, "EVA_Window")
            || wide_eq_ascii(class, "EVA_Window_Dblclk")
            || wide_eq_ascii(class, "EVA_ChildWindow")
            || is_qt6_window_class_wide(class)
        {
            PENDING_BURST
        } else {
            PENDING_NONE
        };
    }

    if is_relevant_kakaotalk_window(hwnd) {
        if matches!(event, EVENT_OBJECT_CREATE | EVENT_OBJECT_SHOW) {
            PENDING_BURST
        } else {
            PENDING_SYNC
        }
    } else {
        PENDING_NONE
    }
}

fn is_relevant_kakaotalk_window(hwnd: HWND) -> bool {
    let mut class_buf = [0u16; 256];
    let class = class_name_wide(hwnd, &mut class_buf);
    if wide_eq_ascii(class, "EVA_Window")
        || wide_eq_ascii(class, "EVA_Window_Dblclk")
        || wide_eq_ascii(class, "EVA_ChildWindow")
        || is_qt6_window_class_wide(class)
        || wide_starts_with_ascii(class, "Chrome_RenderWidgetHost")
        || wide_starts_with_ascii(class, "Chrome_WidgetWin")
        || wide_eq_ascii(class, "Chrome Legacy Window")
    {
        return true;
    }

    let mut text_buf = [0u16; 512];
    wide_eq_ascii(window_text_wide(hwnd, &mut text_buf), "Chrome Legacy Window")
}
