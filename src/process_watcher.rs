// KakaoTalk process discovery and lifecycle watching.

use crate::config::Config;
use crate::constants::KakaoTalkClient;
use log::{debug, info, warn};
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_TIMEOUT};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowExW, GetWindowThreadProcessId};
use windows::core::{PCWSTR, PWSTR, w};

const MAIN_HWND_WAIT_TIMEOUT: Duration = Duration::from_secs(10);
const MAIN_HWND_RETRY_INTERVAL: Duration = Duration::from_millis(500);
const STARTUP_APPLY_WINDOW: Duration = Duration::from_secs(15);
const STARTUP_APPLY_INTERVAL: Duration = Duration::from_millis(250);
const SHUTDOWN_CHECK_INTERVAL: Duration = Duration::from_secs(1);
const QT_WAIT_FOR_EXIT_MS: u32 = 5000;
const SNAPSHOT_FALLBACK_POLLS: u32 = 3;

type LifecycleCallback = Box<dyn FnMut() + Send + 'static>;
type CallbackSlot = Arc<Mutex<Option<LifecycleCallback>>>;

pub struct ProcessWatcher {
    poll_interval: Duration,
    is_running: Arc<AtomicBool>,
    kakaotalk_pid: Arc<Mutex<Option<u32>>>,
    on_start: CallbackSlot,
    on_stop: CallbackSlot,
}

impl ProcessWatcher {
    pub fn new(poll_interval: Duration, _startup_delay: Duration) -> Self {
        Self {
            poll_interval,
            is_running: Arc::new(AtomicBool::new(false)),
            kakaotalk_pid: Arc::new(Mutex::new(None)),
            on_start: Arc::new(Mutex::new(None)),
            on_stop: Arc::new(Mutex::new(None)),
        }
    }

    pub fn from_config(cfg: &Config) -> Self {
        Self::new(
            Duration::from_millis(cfg.poll_interval_ms),
            Duration::from_millis(cfg.startup_delay_ms),
        )
    }

    /// Shareable handle to the running flag — useful for the tray icon, which
    /// needs to observe state from another thread after `start` consumes self.
    pub fn is_running_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_running)
    }

    /// The discovered PID is available before the main window is ready.
    pub fn pid_handle(&self) -> Arc<Mutex<Option<u32>>> {
        Arc::clone(&self.kakaotalk_pid)
    }

    /// Register a callback fired when KakaoTalk transitions from "not running"
    /// to "running". Runs on the watcher thread repeatedly during the startup
    /// apply window so late-created ad surfaces are caught.
    pub fn on_kakaotalk_start<F>(&self, callback: F)
    where
        F: FnMut() + Send + 'static,
    {
        *self.on_start.lock().unwrap() = Some(Box::new(callback));
    }

    /// Register a callback fired when KakaoTalk exits. Use this to drop any
    /// cached HWND / WindowState / AdBlocker state; otherwise a relaunch under
    /// a new PID will reuse stale handles and silently fail to block ads.
    pub fn on_kakaotalk_stop<F>(&self, callback: F)
    where
        F: FnMut() + Send + 'static,
    {
        *self.on_stop.lock().unwrap() = Some(Box::new(callback));
    }

    pub fn start(self, app_running: Arc<AtomicBool>) -> JoinHandle<()> {
        let Self {
            poll_interval,
            is_running,
            kakaotalk_pid,
            on_start,
            on_stop,
        } = self;

        thread::Builder::new()
            .name("process-watcher".into())
            .spawn(move || {
                let mut qt_process = None::<WatchedQtProcess>;
                let mut snapshot_countdown: u32 = 0;
                while app_running.load(Ordering::Acquire) {
                    if is_running.load(Ordering::Acquire)
                        && let Some(process) = qt_process.as_ref()
                    {
                        if !process.wait_for_exit(QT_WAIT_FOR_EXIT_MS) {
                            continue;
                        }
                        qt_process = None;
                    }

                    let cached_pid = *kakaotalk_pid.lock().unwrap();
                    let pid_now = qt_process
                        .as_ref()
                        .filter(|process| {
                            process.is_running() && find_kakaotalk_main_hwnd(process.pid).is_some()
                        })
                        .map(|process| process.pid)
                        .or_else(|| {
                            let found = if let Some(found) = find_kakaotalk_client_by_window() {
                                snapshot_countdown = SNAPSHOT_FALLBACK_POLLS;
                                Some(found)
                            } else if cached_pid.is_some() || snapshot_countdown == 0 {
                                snapshot_countdown = SNAPSHOT_FALLBACK_POLLS;
                                find_kakaotalk_client()
                            } else {
                                snapshot_countdown -= 1;
                                None
                            };
                            qt_process = match found {
                                Some((pid, KakaoTalkClient::Qt6)) => WatchedQtProcess::open(pid),
                                _ => None,
                            };
                            found.map(|(pid, _)| pid)
                        });

                    if pid_now != cached_pid {
                        *kakaotalk_pid.lock().unwrap() = None;
                        is_running.store(false, Ordering::Release);
                        if cached_pid.is_some() {
                            info!("KakaoTalk exited (was pid={cached_pid:?})");
                            fire(&on_stop);
                        }
                        // Login popups can appear before the main HWND.
                        *kakaotalk_pid.lock().unwrap() = pid_now;
                    }

                    if let Some(pid) = pid_now
                        && !is_running.load(Ordering::Acquire)
                    {
                        if wait_for_kakaotalk_main_hwnd(pid, &app_running).is_some() {
                            info!("KakaoTalk ready (pid={pid})");
                            is_running.store(true, Ordering::Release);
                            fire_startup_apply_window(&on_start, &app_running);
                        } else {
                            debug!("KakaoTalk main window not ready for pid {pid}");
                        }
                    }

                    if !sleep_while_running(poll_interval, &app_running) {
                        break;
                    }
                }
            })
            .expect("failed to spawn process-watcher thread")
    }
}

// Only the preferred client can bypass discovery. A live legacy client must
// still yield to Qt6 when it starts.
struct WatchedQtProcess {
    pid: u32,
    handle: HANDLE,
}

impl WatchedQtProcess {
    fn open(pid: u32) -> Option<Self> {
        // SAFETY: OpenProcess returns an owned handle with only query and wait access.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .ok()?;
        let process = Self { pid, handle };
        // Check the image on the same handle in case the PID changed after discovery.
        (process_image(handle) == Some(KakaoTalkClient::Qt6)).then_some(process)
    }

    fn is_running(&self) -> bool {
        // SAFETY: The handle stays open for the zero-timeout liveness check.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
    }

    fn wait_for_exit(&self, timeout_ms: u32) -> bool {
        // SAFETY: The handle stays open while waiting for process exit or timeout.
        unsafe { WaitForSingleObject(self.handle, timeout_ms) != WAIT_TIMEOUT }
    }
}

impl Drop for WatchedQtProcess {
    fn drop(&mut self) {
        // SAFETY: This watcher owns the handle and closes it once.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

fn fire(slot: &CallbackSlot) {
    if let Some(cb) = slot.lock().unwrap().as_mut() {
        cb();
    }
}

fn fire_startup_apply_window(slot: &CallbackSlot, app_running: &AtomicBool) {
    let deadline = Instant::now() + STARTUP_APPLY_WINDOW;
    while app_running.load(Ordering::Acquire) {
        fire(slot);

        let now = Instant::now();
        if now >= deadline {
            break;
        }

        if !sleep_while_running((deadline - now).min(STARTUP_APPLY_INTERVAL), app_running) {
            break;
        }
    }
}

fn wait_for_kakaotalk_main_hwnd(pid: u32, app_running: &AtomicBool) -> Option<HWND> {
    let deadline = Instant::now() + MAIN_HWND_WAIT_TIMEOUT;
    while app_running.load(Ordering::Acquire) {
        if find_kakaotalk_process() != Some(pid) {
            return None;
        }

        if let Some(hwnd) = find_kakaotalk_main_hwnd(pid) {
            return Some(hwnd);
        }

        let now = Instant::now();
        if now >= deadline {
            return None;
        }

        if !sleep_while_running((deadline - now).min(MAIN_HWND_RETRY_INTERVAL), app_running) {
            return None;
        }
    }

    None
}

fn sleep_while_running(duration: Duration, app_running: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    loop {
        if !app_running.load(Ordering::Acquire) {
            return false;
        }

        let now = Instant::now();
        if now >= deadline {
            return true;
        }

        thread::sleep((deadline - now).min(SHUTDOWN_CHECK_INTERVAL));
    }
}

/// Locate the UI process, preferring Qt6 if both executable names are running.
pub fn find_kakaotalk_process() -> Option<u32> {
    find_kakaotalk_client().map(|(pid, _)| pid)
}

fn find_kakaotalk_client_by_window() -> Option<(u32, KakaoTalkClient)> {
    let titles: [PCWSTR; 3] = [w!("카카오톡"), w!("KakaoTalk"), w!("カカオトーク")];
    let mut legacy = None;

    for title in titles {
        let mut previous = None;
        // SAFETY: `title` is static UTF-16. With no parent or class, the
        // search walks top-level windows of any class with this title.
        while let Ok(hwnd) = unsafe { FindWindowExW(None, previous, PCWSTR::null(), title) } {
            let mut owner_pid: u32 = 0;
            // SAFETY: `hwnd` was just returned non-null by FindWindowExW and
            // `owner_pid` is a live stack u32.
            let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
            if owner_pid != 0 {
                match kakaotalk_process_image(owner_pid) {
                    Some(KakaoTalkClient::Qt6) => return Some((owner_pid, KakaoTalkClient::Qt6)),
                    Some(KakaoTalkClient::Legacy) if legacy.is_none() => {
                        legacy = Some((owner_pid, KakaoTalkClient::Legacy));
                    }
                    _ => {}
                }
            }
            previous = Some(hwnd);
        }
    }
    legacy
}

fn find_kakaotalk_client() -> Option<(u32, KakaoTalkClient)> {
    // SAFETY: `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)` is documented
    // to return a system-wide process snapshot HANDLE that the caller owns
    // and must release with CloseHandle. We close it unconditionally below
    // regardless of which path the function takes.
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(h) => h,
        Err(e) => {
            warn!("CreateToolhelp32Snapshot failed: {e}");
            return None;
        }
    };

    // SAFETY: PROCESSENTRY32W is a C plain-old-data struct; zero-initialising
    // it is valid. The Win32 contract requires `dwSize` to be set to the
    // struct size before Process32FirstW reads from `entry`, which we do
    // immediately on the next line.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut found = None;

    // SAFETY: `snapshot` is a valid HANDLE returned by
    // CreateToolhelp32Snapshot above and is not closed until after this
    // block. `entry` is fully initialised with the correct `dwSize`.
    if unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok() {
        loop {
            let len = entry
                .szExeFile
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(entry.szExeFile.len());
            match KakaoTalkClient::from_exe_name_wide(&entry.szExeFile[..len]) {
                Some(KakaoTalkClient::Qt6) => {
                    found = Some((entry.th32ProcessID, KakaoTalkClient::Qt6));
                    break;
                }
                Some(KakaoTalkClient::Legacy) if found.is_none() => {
                    found = Some((entry.th32ProcessID, KakaoTalkClient::Legacy))
                }
                _ => {}
            }
            // SAFETY: Same invariants as Process32FirstW. The iteration
            // terminates when Process32NextW returns Err (typically
            // ERROR_NO_MORE_FILES at the end of the snapshot).
            if unsafe { Process32NextW(snapshot, &mut entry) }.is_err() {
                break;
            }
        }
    }

    // SAFETY: `snapshot` was returned by CreateToolhelp32Snapshot and has not
    // been closed elsewhere; any CloseHandle error is non-recoverable and
    // does not affect the returned PID.
    let _ = unsafe { CloseHandle(snapshot) };

    found
}

pub fn kakaotalk_process_image(pid: u32) -> Option<KakaoTalkClient> {
    // SAFETY: This read-only handle is opened for the image query and closed below.
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
    let client = process_image(handle);
    // SAFETY: The handle was opened here and the image query has finished.
    let _ = unsafe { CloseHandle(handle) };
    client
}

fn process_image(handle: HANDLE) -> Option<KakaoTalkClient> {
    let mut buf = [0u16; 1024];
    let mut size = buf.len() as u32;
    // SAFETY: The caller owns a live process handle and `size` bounds the output buffer.
    unsafe {
        QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut size,
        )
    }
    .ok()?;
    let slice = &buf[..size as usize];
    let file_name = slice
        .rsplit(|&c| c == u16::from(b'\\') || c == u16::from(b'/'))
        .next()
        .unwrap_or(slice);
    KakaoTalkClient::from_exe_name_wide(file_name)
}

/// Find the KakaoTalk main window by one of its localised titles and confirm
/// it belongs to `pid`. Returns `None` if the window has not been created yet
/// (process exists, UI not up) or if the matching window belongs to some
/// other process that happens to share the title.
pub fn find_kakaotalk_main_hwnd(pid: u32) -> Option<HWND> {
    let titles: [PCWSTR; 3] = [w!("카카오톡"), w!("KakaoTalk"), w!("カカオトーク")];
    let mut fallback = None;

    for title in titles {
        let mut previous = None;
        // SAFETY: `title` is static UTF-16. With no parent or class, the
        // search walks top-level windows of any class with this title.
        while let Ok(hwnd) = unsafe { FindWindowExW(None, previous, PCWSTR::null(), title) } {
            let mut owner_pid: u32 = 0;
            // SAFETY: `hwnd` was just returned non-null by FindWindowExW and is
            // valid for the duration of this call. `owner_pid` is a live stack
            // u32 that GetWindowThreadProcessId writes through the optional out
            // pointer.
            let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };

            if owner_pid == pid {
                if crate::win32::is_window_visible(hwnd) {
                    return Some(hwnd);
                }
                fallback.get_or_insert(hwnd);
            }
            previous = Some(hwnd);
        }
    }
    fallback
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watched_process_handle_detects_exit() {
        use std::os::windows::process::CommandExt;
        use std::process::{Command, Stdio};

        let mut child = Command::new("cmd.exe")
            .args(["/d", "/c", "set /p CLEANKAKAO_TEST_INPUT="])
            .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        // SAFETY: The test owns the child and releases the handle through WatchedQtProcess.
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.unwrap();
        let process = WatchedQtProcess { pid, handle };
        assert!(process.is_running());
        drop(child.stdin.take());
        child.wait().unwrap();
        assert!(!process.is_running());
    }

    /// Ignored by default — only meaningful when KakaoTalk is actually
    /// running on the host. Run with:
    ///     cargo test -- --ignored --nocapture find_kakaotalk_process_live
    #[test]
    #[ignore]
    fn find_kakaotalk_process_live() {
        let pid = find_kakaotalk_process();
        println!("find_kakaotalk_process() = {pid:?}");
        let pid = pid.expect("KakaoTalk UI process not found — is it running?");

        let hwnd = find_kakaotalk_main_hwnd(pid);
        println!("find_kakaotalk_main_hwnd({pid}) = {hwnd:?}");
        assert!(hwnd.is_some(), "no main HWND for pid {pid}");
    }
}
