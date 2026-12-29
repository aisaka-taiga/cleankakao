// Core ad-blocking logic for KakaoTalk windows.
//
// The KakaoTalk main window exposes named EVA_ChildWindow panes such as
// OnlineMainView and LockModeView. Resize those known panes to cover the
// bottom ad strip, and hide only narrow, well-scoped ad windows. Avoid
// SetWindowRgn on KakaoTalk/CEF windows: clipping those compositor-backed
// children can leave the main client area black until KakaoTalk repaints or
// restarts.

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use log::{debug, info};

use windows::Win32::Foundation::{COLORREF, CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WAIT_TIMEOUT};
use windows::Win32::Graphics::Dwm::{
    DWM_WINDOW_CORNER_PREFERENCE, DWMNCRENDERINGPOLICY, DWMNCRP_DISABLED, DWMNCRP_USEWINDOWSTYLE,
    DWMWA_NCRENDERING_ENABLED, DWMWA_NCRENDERING_POLICY, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_DEFAULT, DWMWCP_DONOTROUND, DWMWCP_ROUND, DWMWCP_ROUNDSMALL, DwmGetWindowAttribute,
    DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    COMPLEXREGION, ClientToScreen, CreateRectRgn, CreateRoundRectRgn, DeleteObject,
    GDI_REGION_TYPE, GetMonitorInfoW, GetWindowRgnBox, MONITOR_DEFAULTTONEAREST, MONITORINFO,
    MonitorFromWindow, RDW_ALLCHILDREN, RDW_ERASE, RDW_INVALIDATE, RDW_UPDATENOW,
    REDRAW_WINDOW_FLAGS, RGN_ERROR, RedrawWindow, SIMPLEREGION, SetWindowRgn,
};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumChildWindows, EnumThreadWindows, EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE,
    GetClientRect, GetMenu, GetParent, GetWindow, GetWindowLongW, GetWindowPlacement,
    GetWindowRect, GetWindowThreadProcessId, HWND_TOP, IsIconic, IsWindow, IsZoomed, LWA_ALPHA,
    SHOW_WINDOW_CMD, SW_HIDE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINIMIZED, SW_SHOWNOACTIVATE,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOREDRAW, SWP_NOSIZE,
    SWP_NOZORDER, SetLayeredWindowAttributes, SetWindowLongW, SetWindowPlacement, SetWindowPos,
    ShowWindow, ShowWindowAsync, WINDOW_EX_STYLE, WINDOW_STYLE, WINDOWPLACEMENT, WS_DLGFRAME,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT, WS_MAXIMIZE, WS_POPUP, WS_THICKFRAME,
};
use windows::core::BOOL;

use crate::config::Config;
use crate::constants::KakaoTalkClient;
use crate::process_watcher::{
    find_kakaotalk_main_hwnd, find_kakaotalk_process, kakaotalk_process_image,
};
use crate::win32::{
    PhysicalCoordinates, class_name, class_name_wide, is_hung_app_window, is_in_modal_loop,
    is_qt6_window_class, is_window_cloaked, is_window_visible, wide_eq_ascii,
    wide_starts_with_ascii, window_text, window_text_wide,
};

// The bottom ad strip is covered by shrinking the main-view height by 31 px;
// the lock-screen view only needs the 2 px shadow compensation on width.
const LAYOUT_SHADOW_PADDING: i32 = 2;
const MAIN_VIEW_BOTTOM_PADDING: i32 = 31;

// Conservative fallback for a direct empty EVA_ChildWindow ad slot. Retain
// the legacy 91 px height and accept the observed 100 logical px slot
// (150 physical px at 150% scaling). Keep both height bands tight to avoid
// hiding legitimate KakaoTalk panes that merely look like small empty windows.
const DIRECT_BANNER_HEIGHTS: [i32; 2] = [91, 100];
const DIRECT_BANNER_HEIGHT_TOLERANCE_PX: i32 = 2;
const DIRECT_BANNER_MIN_WIDTH_RATIO: f32 = 0.70;
const DIRECT_BANNER_BOTTOM_TOLERANCE_PX: i32 = 12;
const QT_BANNER_LAYOUT_GRACE: Duration = Duration::from_secs(3);
const QT_CROP_MIN_LOGICAL_DIM: i32 = 160;
// Default launch and minimum client sizes (logical px) for the Qt6 KakaoTalk
// main window. Only windows matching one of these stock sizes are auto-expanded
// vertically by the removed banner height; custom user-resized windows are left
// untouched.
const QT_DEFAULT_CLIENT_SIZES: [(i32, i32); 2] = [(400, 654), (400, 500)];
const QT_DEFAULT_SIZE_TOLERANCE_PX: i32 = 2;

const POPUP_MIN_DIM: i32 = 80;
const POPUP_MAX_DIM: i32 = 900;

// Rich-pop ads are rendered natively (no CEF child) as a card anchored to the
// bottom-right corner of the work area, where KakaoTalk message alerts also
// appear. Alerts are short strips, so the card-like aspect ratio of the single
// content pane (observed 300x189) is what separates the two.
const RICH_POP_CORNER_TOLERANCE_PX: i32 = 64;
const RICH_POP_MIN_ASPECT: f32 = 1.5;
const RICH_POP_MAX_ASPECT: f32 = 1.7;
const RICH_POP_MIN_CONTENT_WIDTH_RATIO: f32 = 0.8;

#[derive(Debug, Clone, Copy)]
struct WindowState {
    pid: u32,
    rect: RECT,
    visible: bool,
    ex_style: Option<u32>,
    kind: RestoreKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RestoreKind {
    ResizedPane,
    HiddenWindow,
    HiddenPopup,
    QtBanner,
}

#[derive(Clone, Copy)]
struct QtWindowCrop {
    hwnd: HWND,
    pid: u32,
    banner_hwnd: HWND,
    bounds: RECT,
    corner_diameter: i32,
    dpi: u32,
    last_window_rect: Option<RECT>,
    last_banner_seen: Instant,
    caption: Option<QtCaptionAdjustment>,
    normal_expansion: Option<QtNormalHeightExpansion>,
    maximized_layout: Option<QtMaximizedLayout>,
    restore_dwm_frame: bool,
    restore_dwm_corner: Option<DWM_WINDOW_CORNER_PREFERENCE>,
}

#[derive(Clone, Copy)]
struct QtNormalHeightExpansion {
    added_height: i32,
    expanded_height: i32,
    dpi: u32,
}

#[derive(Clone, Copy)]
struct QtCaptionAdjustment {
    top_shift: i32,
    dpi: u32,
}

#[derive(Clone, Copy)]
struct QtMaximizedLayout {
    native_window: RECT,
    window: RECT,
    target_client: RECT,
    expanded: bool,
}

impl QtWindowCrop {
    fn region(self) -> (GDI_REGION_TYPE, RECT) {
        let kind = if self.corner_diameter == 0 {
            SIMPLEREGION
        } else {
            COMPLEXREGION
        };
        (kind, self.bounds)
    }
}

struct QtBannerGeometry {
    hwnd: HWND,
    crop: RECT,
    client_screen: RECT,
    height: i32,
    #[cfg(test)]
    full_window: RECT,
    dpi: u32,
    aligned: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub struct QtVisibleFrame {
    pub owner: HWND,
    pub bounds: RECT,
    pub corner_diameter: i32,
    pub dpi: u32,
    pub can_resize: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum AdWindow {
    MainView { hwnd: HWND, width: i32, height: i32 },
    BannerSlot { hwnd: HWND },
    Popup { hwnd: HWND },
    QtBanner { hwnd: HWND },
}

impl AdWindow {
    pub fn hwnd(&self) -> HWND {
        match *self {
            AdWindow::MainView { hwnd, .. }
            | AdWindow::BannerSlot { hwnd }
            | AdWindow::Popup { hwnd }
            | AdWindow::QtBanner { hwnd } => hwnd,
        }
    }
}

struct VerifiedProcess {
    pid: u32,
    client: KakaoTalkClient,
    handle: HANDLE,
}

impl VerifiedProcess {
    fn open(pid: u32) -> Option<Self> {
        let client = kakaotalk_process_image(pid)?;
        // SAFETY: OpenProcess returns an owned handle with only query and wait access.
        let handle = unsafe {
            OpenProcess(
                PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
                false,
                pid,
            )
        }
        .ok()?;
        let process = Self {
            pid,
            client,
            handle,
        };
        // Re-verify liveness and image identity on the cached handle to guard
        // against PID reuse between the check above and OpenProcess.
        if !process.is_alive() || kakaotalk_process_image(pid) != Some(client) {
            return None;
        }
        Some(process)
    }

    fn is_alive(&self) -> bool {
        // SAFETY: The handle stays open for this zero-timeout liveness check.
        unsafe { WaitForSingleObject(self.handle, 0) == WAIT_TIMEOUT }
    }
}

impl Drop for VerifiedProcess {
    fn drop(&mut self) {
        // SAFETY: This struct owns `handle` and closes it exactly once.
        let _ = unsafe { CloseHandle(self.handle) };
    }
}

pub struct AdBlocker {
    config: Arc<RwLock<Config>>,
    main_hwnd: Option<HWND>,
    verified_process: Option<VerifiedProcess>,
    original: HashMap<isize, WindowState>,
    qt_crop: Option<QtWindowCrop>,
    qt_default_size_handled: HashSet<(isize, u32)>,
    qt_frame_dirty: bool,
}

// SAFETY: HWND values are opaque Win32 handles that may be passed between
// threads. AdBlocker mutates its cached handles and restore state only through
// external synchronization (`Mutex<AdBlocker>` in main), so moving it to the
// watcher/reapply worker threads is sound.
unsafe impl Send for AdBlocker {}

impl AdBlocker {
    pub fn new(config: Arc<RwLock<Config>>) -> Self {
        Self {
            config,
            main_hwnd: None,
            verified_process: None,
            original: HashMap::new(),
            qt_crop: None,
            qt_default_size_handled: HashSet::new(),
            qt_frame_dirty: true,
        }
    }

    fn resolve_client(&mut self, pid: u32) -> Option<KakaoTalkClient> {
        if let Some(cached) = self.verified_process.as_ref()
            && cached.pid == pid
            && cached.is_alive()
        {
            return Some(cached.client);
        }
        if let Some(process) = VerifiedProcess::open(pid) {
            let client = process.client;
            self.verified_process = Some(process);
            return Some(client);
        }
        self.verified_process = None;
        kakaotalk_process_image(pid)
    }

    pub fn main_hwnd(&self) -> Option<HWND> {
        self.main_hwnd.filter(|h| is_window(*h))
    }

    pub fn reset(&mut self) {
        self.qt_frame_dirty = true;
        self.restore_qt_crop();
        self.main_hwnd = None;
        self.verified_process = None;
        self.original.clear();
        self.qt_default_size_handled.clear();
    }

    pub fn has_pending_restore(&self) -> bool {
        self.qt_crop.is_some() || !self.original.is_empty()
    }

    pub fn is_qt_frame_dirty(&self) -> bool {
        self.qt_frame_dirty
    }

    pub fn take_qt_frame_dirty(&mut self) -> bool {
        std::mem::take(&mut self.qt_frame_dirty)
    }

    pub fn qt_visible_frame(&self) -> Option<QtVisibleFrame> {
        let crop = self.qt_crop?;
        let owner = self.main_hwnd()?;
        if owner != crop.hwnd
            || window_pid(owner) != crop.pid
            || !is_window_visible(owner)
            || is_iconic(owner)
            || is_window_cloaked(owner)
            || is_hung_app_window(owner)
        {
            return None;
        }
        // SAFETY: These APIs read the state of the verified Qt main HWND.
        let dpi = unsafe {
            if IsZoomed(owner).as_bool() {
                return None;
            }
            GetDpiForWindow(owner)
        };
        if dpi == 0 || window_region(owner) != crop.region() {
            return None;
        }
        let _physical_coordinates = PhysicalCoordinates::enter()?;
        let window = window_rect(owner)?;
        Some(QtVisibleFrame {
            owner,
            bounds: RECT {
                left: window.left + crop.bounds.left,
                top: window.top + crop.bounds.top,
                right: window.left + crop.bounds.right,
                bottom: window.top + crop.bounds.bottom,
            },
            corner_diameter: crop.corner_diameter,
            dpi,
            can_resize: get_style(owner) as u32 & WS_THICKFRAME.0 != 0,
        })
    }

    pub fn apply_all(&mut self) {
        let prev_main = self.main_hwnd;
        if let Some(main) = self.locate_main_window() {
            if self.main_hwnd != prev_main {
                self.qt_frame_dirty = true;
            }
            self.apply(Some(main), window_pid(main));
        } else if prev_main.is_some() {
            self.qt_frame_dirty = true;
        }
    }

    pub fn apply_for_pid(&mut self, pid: u32) {
        let prev_main = self.main_hwnd;
        let main = self
            .main_hwnd()
            .filter(|hwnd| window_pid(*hwnd) == pid)
            .or_else(|| find_kakaotalk_main_hwnd(pid));
        self.main_hwnd = main;
        if self.main_hwnd != prev_main {
            self.qt_frame_dirty = true;
        }
        self.apply(main, pid);
    }

    fn prune_dead_original(&mut self) {
        self.original.retain(|&raw, state| {
            let hwnd = HWND(raw as *mut c_void);
            is_window(hwnd) && window_pid(hwnd) == state.pid
        });
        self.qt_default_size_handled.retain(|&(raw, pid)| {
            let hwnd = HWND(raw as *mut c_void);
            is_window(hwnd) && window_pid(hwnd) == pid
        });
    }

    fn apply(&mut self, main: Option<HWND>, pid: u32) {
        let Some(client) = self.resolve_client(pid) else {
            return;
        };

        self.prune_dead_original();
        let (ad_block_banner, ad_block_popup) = {
            let cfg = self.config.read().unwrap();
            (cfg.ad_block_banner, cfg.ad_block_popup)
        };

        if client == KakaoTalkClient::Qt6 {
            if ad_block_popup {
                for ad in find_popup_ads(main, pid) {
                    self.remove_ad(&ad, pid);
                }
            } else {
                self.restore_matching(|kind| kind == RestoreKind::HiddenPopup);
            }

            if !ad_block_banner {
                self.restore_qt_crop();
                self.restore_matching(|kind| kind == RestoreKind::QtBanner);
            } else if let Some(main) = main {
                if !is_window_visible(main) || is_iconic(main) || is_window_cloaked(main) {
                    // Keep the grace window fresh across hide/minimize/virtual-desktop
                    // transitions so restoring the window does not immediately thrash
                    // the crop before Qt finishes repositioning the banner.
                    if let Some(crop) = self
                        .qt_crop
                        .as_mut()
                        .filter(|crop| crop.hwnd == main && crop.pid == pid)
                    {
                        crop.last_banner_seen = Instant::now();
                    }
                    return;
                }
                if is_hung_app_window(main) {
                    return;
                }
                if is_in_modal_loop(main)
                    && let Some(crop) = self
                        .qt_crop
                        .as_mut()
                        .filter(|crop| crop.hwnd == main && crop.pid == pid)
                {
                    // Keep the grace window fresh while resizing diagonally via
                    // the native modal loop, and continue updating SetWindowRgn
                    // so the bottom ad area stays clipped.
                    crop.last_banner_seen = Instant::now();
                }
                self.apply_qt_banner(main, pid);
            }
            return;
        }

        if ad_block_popup {
            for ad in find_popup_ads(main, pid) {
                self.remove_ad(&ad, pid);
            }
        }

        // Resizing a hidden CEF pane leaves it black on restore. Defer
        // changes to the main layout until KakaoTalk shows the window.
        let Some(main) = main.filter(|hwnd| {
            !is_iconic(*hwnd)
                && is_window_visible(*hwnd)
                && !is_window_cloaked(*hwnd)
                && !is_hung_app_window(*hwnd)
        }) else {
            return;
        };

        if ad_block_banner {
            for ad in self.find_main_window_ads(main, pid) {
                self.remove_ad(&ad, pid);
            }
        }

        if ad_block_popup
            && let Some(main_rect) = window_rect(main)
        {
            let dpi = window_dpi(main);
            for hwnd in enum_related_process_windows(main, pid) {
                if is_bottom_banner_frame(hwnd, main, &main_rect, dpi) {
                    self.remove_ad(&AdWindow::BannerSlot { hwnd }, pid);
                }
            }
        }
    }

    pub fn restore_all(&mut self) {
        if !self.has_pending_restore() {
            return;
        }
        self.qt_frame_dirty = true;
        self.restore_qt_crop();
        self.restore_matching(|_| true);
    }

    pub fn resize_qt_frame(&mut self, hwnd: HWND, desired: RECT) {
        let Some(mut crop) = self.qt_crop.filter(|crop| crop.hwnd == hwnd) else {
            return;
        };
        let Some(_coordinates) = PhysicalCoordinates::enter() else {
            return;
        };
        let Some(current) = window_rect(hwnd).filter(|rect| *rect != desired) else {
            return;
        };
        if window_pid(hwnd) != crop.pid
            || self.resolve_client(crop.pid) != Some(KakaoTalkClient::Qt6)
            || !self.config.read().is_ok_and(|config| config.ad_block_banner)
            || !is_window_visible(hwnd)
            || is_iconic(hwnd)
            || is_window_cloaked(hwnd)
            || is_hung_app_window(hwnd)
            || is_in_modal_loop(hwnd)
            // SAFETY: IsZoomed only reads the verified main window's state.
            || unsafe { IsZoomed(hwnd).as_bool() }
        {
            return;
        }

        // SAFETY: GetDpiForWindow reads the verified Qt main HWND's DPI.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        // Before shrinking, clip to the intersection of the old and new client areas.
        // Growing can keep the old clip until the actual new banner position is known.
        let before = crop.bounds;
        let safe = qt_resize_preview(before, current, desired);
        if !is_valid_qt_crop(&safe, dpi) {
            return;
        }
        if safe != before {
            if !set_qt_window_region(hwnd, safe, crop.corner_diameter, false) {
                return;
            }
            crop.bounds = safe;
            self.qt_crop = Some(crop);
        }

        // SAFETY: The target is a verified Qt main HWND. Defer drawing until its clip
        // is synchronized, and leave activation and owner/Z order unchanged.
        let resized = unsafe {
            SetWindowPos(
                hwnd,
                None,
                desired.left,
                desired.top,
                desired.right - desired.left,
                desired.bottom - desired.top,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_NOREDRAW,
            )
        };
        if resized.is_err()
            && safe != before
            && set_qt_window_region(hwnd, before, crop.corner_diameter, false)
        {
            crop.bounds = before;
            self.qt_crop = Some(crop);
        } else if resized.is_ok() {
            // The user explicitly resized the window, so keep their size on restore.
            crop.normal_expansion = None;
            self.qt_crop = Some(crop);
        }
        self.apply_qt_banner(hwnd, crop.pid);
        // SAFETY: Invalidate the resized main window and its children after clipping.
        unsafe {
            let _ = RedrawWindow(Some(hwnd), None, None, RDW_INVALIDATE | RDW_ALLCHILDREN);
        }
    }

    fn apply_qt_banner(&mut self, main: HWND, pid: u32) {
        // Fast path: when our crop is already applied at the same DPI, the
        // banner is still hidden, and the main window region still matches our
        // crop, skip enumerating all thread windows, descendants, and DWM
        // attributes. If the window only moved (same size), just record the
        // new rect and mark the overlay dirty so outline/grips follow cleanly.
        if let Some(mut crop) = self.qt_crop
            && crop.hwnd == main
            && crop.pid == pid
            && is_window(crop.banner_hwnd)
            && window_pid(crop.banner_hwnd) == pid
            && !is_window_visible(crop.banner_hwnd)
            // SAFETY: GetDpiForWindow reads the verified Qt main HWND's DPI.
            && unsafe { GetDpiForWindow(main) } == crop.dpi
            && window_region(main) == crop.region()
        {
            let current_rect = {
                let _coords = PhysicalCoordinates::enter();
                window_rect(main)
            };
            if current_rect == crop.last_window_rect {
                return;
            }
            if let (Some(prev), Some(curr)) = (crop.last_window_rect, current_rect)
                && (prev.right - prev.left) == (curr.right - curr.left)
                && (prev.bottom - prev.top) == (curr.bottom - curr.top)
            {
                crop.last_window_rect = Some(curr);
                self.qt_crop = Some(crop);
                self.qt_frame_dirty = true;
                return;
            }
        }

        let recent = self.qt_crop.filter(|crop| {
            crop.hwnd == main
                && crop.pid == pid
                && crop.last_banner_seen.elapsed() < QT_BANNER_LAYOUT_GRACE
        });
        let banner = find_qt_banner(main, pid, recent.map(|crop| crop.banner_hwnd), |hwnd| {
            self.original
                .get(&(hwnd.0 as isize))
                .is_some_and(|state| state.pid == pid && state.kind == RestoreKind::QtBanner)
        });
        let Some(banner) = banner else {
            if recent.is_some() {
                return;
            }
            self.restore_qt_crop();
            return;
        };
        self.remove_ad(&AdWindow::QtBanner { hwnd: banner.hwnd }, pid);
        if !is_window_visible(banner.hwnd) {
            self.apply_qt_crop(main, pid, banner);
        }
    }

    fn apply_qt_crop(&mut self, hwnd: HWND, pid: u32, mut banner: QtBannerGeometry) {
        if self
            .qt_crop
            .is_some_and(|saved| saved.hwnd != hwnd || saved.pid != pid)
        {
            self.restore_qt_crop();
            if self.qt_crop.is_some() {
                return;
            }
        }

        let (kind, bounds) = window_region(hwnd);
        let owns_crop = self
            .qt_crop
            .is_some_and(|saved| saved.hwnd == hwnd && saved.pid == pid);
        let owns_region = self
            .qt_crop
            .is_some_and(|saved| saved.region() == (kind, bounds));
        // Only skip a pre-existing region on a window we have never cropped.
        // Once we own the crop, always re-sync if Windows scaled, emptied
        // (NULLREGION), or reset our region (e.g., on DPI change or DWM reset).
        if !owns_crop && kind != RGN_ERROR {
            debug!("skipping unknown Qt region {kind:?}/{bounds:?}");
            return;
        }

        let Some(dwm_frame_enabled) = dwm_frame_enabled(hwnd) else {
            return;
        };
        let current_window_rect = {
            let _coords = PhysicalCoordinates::enter();
            window_rect(hwnd)
        };
        let mut crop = self.qt_crop.unwrap_or(QtWindowCrop {
            hwnd,
            pid,
            banner_hwnd: banner.hwnd,
            bounds: banner.crop,
            corner_diameter: 0,
            dpi: banner.dpi,
            last_window_rect: current_window_rect,
            last_banner_seen: Instant::now(),
            caption: None,
            normal_expansion: None,
            maximized_layout: None,
            restore_dwm_frame: false,
            restore_dwm_corner: None,
        });
        let moved_or_dpi_changed =
            crop.dpi != banner.dpi || crop.last_window_rect != current_window_rect;
        crop.dpi = banner.dpi;
        crop.last_window_rect = current_window_rect;
        if banner.aligned {
            crop.banner_hwnd = banner.hwnd;
            crop.last_banner_seen = Instant::now();
        }
        if let Some(previous) = self.qt_crop.as_mut() {
            previous.banner_hwnd = crop.banner_hwnd;
            previous.last_banner_seen = crop.last_banner_seen;
            previous.dpi = crop.dpi;
            previous.last_window_rect = crop.last_window_rect;
        }
        let current_corner = dwm_corner_preference(hwnd);
        let corner_to_disable = current_corner.filter(|pref| *pref != DWMWCP_DONOTROUND);
        // SAFETY: IsZoomed reads the state of the verified Qt main window.
        let maximized = unsafe { IsZoomed(hwnd) }.as_bool();
        if !maximized {
            crop.maximized_layout = None;
        }
        let in_modal_loop = is_in_modal_loop(hwnd);
        let adjust_caption =
            !maximized && !in_modal_loop && get_style(hwnd) as u32 & WS_DLGFRAME.0 != 0;
        let corner_diameter = if maximized {
            0
        } else {
            let logical_diameter = match crop.restore_dwm_corner.or(current_corner) {
                Some(DWMWCP_DEFAULT | DWMWCP_ROUND) => 16,
                Some(DWMWCP_ROUNDSMALL) => 8,
                _ => 0,
            };
            ((logical_diameter * banner.dpi + 48) / 96) as i32
        };
        let hwnd_key = (hwnd.0 as isize, pid);
        let should_check_default_size = !maximized
            && !in_modal_loop
            && crop.normal_expansion.is_none()
            && !self.qt_default_size_handled.contains(&hwnd_key);
        if !maximized
            && !dwm_frame_enabled
            && corner_to_disable.is_none()
            && !adjust_caption
            && !should_check_default_size
            && owns_region
            && bounds == banner.crop
            && crop.corner_diameter == corner_diameter
        {
            if moved_or_dpi_changed {
                self.qt_frame_dirty = true;
            }
            self.qt_crop = Some(crop);
            return;
        }

        // Native DWM rendering can retain the original outline after clipping.
        // Disable that outline before setting the region of the visible client.
        if dwm_frame_enabled {
            if !set_dwm_frame_policy(hwnd, DWMNCRP_DISABLED) {
                return;
            }
            crop.restore_dwm_frame = true;
            self.qt_crop = Some(crop);
        }

        // The theme engine can reset the region while WS_DLGFRAME is present.
        // Preserve the normal-window adjustment across maximize/restore so a
        // frame-style or placement refresh cannot replace the maximized clip.
        if adjust_caption {
            if let Some(top_shift) = adjust_qt_caption(hwnd, None, banner.dpi) {
                crop.caption = Some(QtCaptionAdjustment {
                    top_shift,
                    dpi: banner.dpi,
                });
                self.qt_crop = Some(crop);
                if let Some(updated) = find_qt_banner(hwnd, pid, Some(banner.hwnd), |candidate| {
                    candidate == banner.hwnd
                }) {
                    banner = updated;
                } else {
                    banner.crop.top = (banner.crop.top + top_shift).max(0);
                    banner.crop.bottom += top_shift;
                }
            }
        }
        if !is_valid_qt_crop(&banner.crop, banner.dpi) {
            self.restore_qt_crop();
            return;
        }
        if let Some(preference) = corner_to_disable {
            if !set_dwm_corner_preference(hwnd, DWMWCP_DONOTROUND) {
                self.restore_qt_crop();
                return;
            }
            crop.restore_dwm_corner.get_or_insert(preference);
            self.qt_crop = Some(crop);
        }

        if should_check_default_size {
            self.qt_default_size_handled.insert(hwnd_key);
            if is_qt_default_client_size(&banner.client_screen, banner.dpi)
                && let Some(expansion) = expand_qt_normal_height(hwnd, banner.height, banner.dpi)
            {
                crop.normal_expansion = Some(expansion);
                crop.last_banner_seen = Instant::now();
                self.qt_crop = Some(crop);
                banner.crop.bottom += expansion.added_height;
            }
        }

        if maximized
            && !in_modal_loop
            && let Some((layout, bounds)) =
                fit_qt_maximized_client(hwnd, &banner, crop.maximized_layout)
        {
            crop.maximized_layout = layout;
            self.qt_crop = Some(crop);
            banner.crop = bounds;
            if window_region(hwnd) == (SIMPLEREGION, bounds)
                && bounds == crop.bounds
                && crop.corner_diameter == corner_diameter
            {
                return;
            }
        }

        if set_qt_window_region(hwnd, banner.crop, corner_diameter, true) {
            debug!(
                "applied Qt window region {:?} (maximized={maximized})",
                banner.crop
            );
            crop.bounds = banner.crop;
            crop.corner_diameter = corner_diameter;
            crop.dpi = banner.dpi;
            crop.last_window_rect = {
                let _coords = PhysicalCoordinates::enter();
                window_rect(hwnd)
            };
            self.qt_crop = Some(crop);
            self.qt_frame_dirty = true;
        } else {
            debug!(
                "could not set Qt window region {:?} (maximized={maximized})",
                banner.crop
            );
            self.restore_qt_crop();
        }
    }

    fn restore_qt_crop(&mut self) {
        let Some(mut crop) = self.qt_crop else { return };
        if window_pid(crop.hwnd) == crop.pid
            && self.resolve_client(crop.pid) == Some(KakaoTalkClient::Qt6)
        {
            if is_hung_app_window(crop.hwnd) {
                return;
            }
            let mut failed = false;

            if let Some(layout) = crop.maximized_layout.filter(|layout| layout.expanded) {
                if restore_qt_maximized_bounds(crop.hwnd, layout) {
                    crop.maximized_layout = None;
                } else {
                    failed = true;
                }
            }

            if let Some(expansion) = crop.normal_expansion {
                match restore_qt_normal_height(crop.hwnd, expansion) {
                    NormalHeightRestore::Restored => {
                        crop.normal_expansion = None;
                        self.qt_default_size_handled
                            .remove(&(crop.hwnd.0 as isize, crop.pid));
                    }
                    NormalHeightRestore::UserResized => {
                        crop.normal_expansion = None;
                    }
                    NormalHeightRestore::Failed => {
                        failed = true;
                    }
                }
            }

            if let Some(caption) = crop.caption {
                // SAFETY: GetDpiForWindow reads the verified Qt main HWND's current DPI.
                let current_dpi = unsafe { GetDpiForWindow(crop.hwnd) };
                let dpi = if current_dpi != 0 {
                    current_dpi
                } else {
                    caption.dpi
                };
                if adjust_qt_caption(crop.hwnd, Some(caption), dpi).is_some() {
                    crop.caption = None;
                } else {
                    failed = true;
                }
            }

            // Always clear any active region on a window we cropped, even if Windows
            // scaled or replaced it (e.g., NULLREGION or DPI change).
            if window_region(crop.hwnd).0 != RGN_ERROR {
                // SAFETY: We previously installed a region on this Qt main window; a null
                // region restores its full bounds, including while the window is hidden.
                if unsafe { SetWindowRgn(crop.hwnd, None, is_window_visible(crop.hwnd)) } == 0 {
                    failed = true;
                }
            }

            if crop.restore_dwm_frame {
                if set_dwm_frame_policy(crop.hwnd, DWMNCRP_USEWINDOWSTYLE) {
                    crop.restore_dwm_frame = false;
                } else {
                    failed = true;
                }
            }

            if let Some(preference) = crop.restore_dwm_corner {
                if set_dwm_corner_preference(crop.hwnd, preference) {
                    crop.restore_dwm_corner = None;
                } else {
                    failed = true;
                }
            }

            if failed {
                self.qt_crop = Some(crop);
                return;
            }
        }
        self.qt_crop = None;
        self.qt_frame_dirty = true;
    }

    fn restore_matching(&mut self, matches: impl Fn(RestoreKind) -> bool) {
        if self.original.is_empty() {
            return;
        }

        let restore_layout = self
            .main_hwnd()
            .or_else(|| self.locate_main_window())
            .is_none_or(|main| !is_iconic(main) && is_window_visible(main));

        let mut states: Vec<_> = self
            .original
            .extract_if(|_, state| {
                matches(state.kind) && (restore_layout || state.kind == RestoreKind::HiddenPopup)
            })
            .collect();
        states.sort_by_key(|(_, state)| state.kind != RestoreKind::ResizedPane);

        let mut redraw_main_for_pid = None;
        for (raw, state) in states {
            let hwnd = HWND(raw as *mut c_void);
            if window_pid(hwnd) != state.pid || kakaotalk_process_image(state.pid).is_none() {
                continue;
            }

            if matches!(
                state.kind,
                RestoreKind::ResizedPane | RestoreKind::HiddenWindow
            ) {
                redraw_main_for_pid = Some(state.pid);
            }

            match state.kind {
                RestoreKind::ResizedPane => {
                    let width = state.rect.right - state.rect.left;
                    let height = state.rect.bottom - state.rect.top;
                    if width > 0 && height > 0 {
                        // SAFETY: `hwnd` is live. We only restore the saved
                        // size because child-window x/y values from
                        // GetWindowRect are in screen coordinates, while
                        // SetWindowPos expects parent client coordinates for
                        // children.
                        let _ = unsafe {
                            SetWindowPos(
                                hwnd,
                                Some(HWND_TOP),
                                0,
                                0,
                                width,
                                height,
                                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
                            )
                        };
                    }
                }
                RestoreKind::HiddenWindow => {
                    let cmd = if state.visible { SW_SHOW } else { SW_HIDE };
                    show_window_safe(hwnd, state.pid, cmd);
                    update_window(hwnd);
                }
                RestoreKind::HiddenPopup => {
                    show_window_safe(hwnd, state.pid, SW_SHOWNOACTIVATE);
                }
                RestoreKind::QtBanner => {
                    if let Some(ex_style) = state.ex_style {
                        uncloak_qt_banner(hwnd, ex_style);
                    }
                    let command = if state.visible {
                        SW_SHOWNOACTIVATE
                    } else {
                        SW_HIDE
                    };
                    show_window_safe(hwnd, state.pid, command);
                }
            }
        }

        if let Some(main) = self.main_hwnd()
            && redraw_main_for_pid == Some(window_pid(main))
        {
            update_window(main);
        }
    }

    fn locate_main_window(&mut self) -> Option<HWND> {
        if let Some(h) = self.main_hwnd {
            if is_window(h) && self.resolve_client(window_pid(h)).is_some() {
                return Some(h);
            }
        }

        let h = find_kakaotalk_window();
        self.main_hwnd = h;
        if let Some(h) = h {
            info!("acquired KakaoTalk main hwnd: {:?}", h.0);
        }
        h
    }

    fn find_main_window_ads(&self, main: HWND, pid: u32) -> Vec<AdWindow> {
        let main_rect = match window_rect(main) {
            Some(r) => r,
            None => return Vec::new(),
        };
        let main_width = main_rect.right - main_rect.left;
        let main_height = main_rect.bottom - main_rect.top;
        if main_width <= 0 || main_height <= 0 {
            return Vec::new();
        }
        let dpi = window_dpi(main);
        let shadow_pad = scale_for_dpi(LAYOUT_SHADOW_PADDING, dpi);
        let bottom_pad = scale_for_dpi(MAIN_VIEW_BOTTOM_PADDING, dpi);

        let children = enum_direct_children(main);
        let mut out = Vec::new();
        let mut has_known_main_view = false;

        for &child in &children {
            if window_pid(child) != pid {
                continue;
            }

            let class = class_name(child);
            if class != "EVA_ChildWindow" {
                continue;
            }

            let text = window_text(child);
            if text.starts_with("OnlineMainView") {
                has_known_main_view = true;
                out.push(AdWindow::MainView {
                    hwnd: child,
                    width: main_width - shadow_pad,
                    height: main_height - bottom_pad,
                });
            } else if text.starts_with("LockModeView") {
                has_known_main_view = true;
                out.push(AdWindow::MainView {
                    hwnd: child,
                    width: main_width - shadow_pad,
                    height: main_height,
                });
            }
        }

        if has_known_main_view {
            for child in children {
                if self.is_direct_banner_slot(main, child, pid, &main_rect, dpi) {
                    out.push(AdWindow::BannerSlot { hwnd: child });
                }
            }
        }

        out
    }

    fn is_direct_banner_slot(
        &self,
        main: HWND,
        child: HWND,
        pid: u32,
        main_rect: &RECT,
        dpi: u32,
    ) -> bool {
        if window_pid(child) != pid || !is_window_visible(child) {
            return false;
        }
        if parent_hwnd(child).map(|p| p.0) != Some(main.0) {
            return false;
        }
        let class = class_name(child);
        let is_banner_class = class == "EVA_ChildWindow" || class == "EVA_Window_Dblclk";
        if !is_banner_class || !window_text(child).is_empty() {
            return false;
        }
        // KakaoTalk uses _EVA_ descendants for custom scroll surfaces. The
        // reference implementation avoids closing these, and we avoid hiding
        // them for the same false-positive reason.
        if has_descendant_class_prefix(child, "_EVA_") {
            return false;
        }

        let rect = match window_rect(child) {
            Some(r) => r,
            None => return false,
        };
        is_bottom_banner_rect(main_rect, &rect, dpi)
    }

    fn remove_ad(&mut self, ad: &AdWindow, pid: u32) {
        if window_pid(ad.hwnd()) != pid {
            return;
        }

        match *ad {
            AdWindow::MainView {
                hwnd,
                width,
                height,
            } => {
                if !is_window(hwnd) || width <= 0 || height <= 0 {
                    return;
                }

                let current = match window_rect(hwnd) {
                    Some(r) => r,
                    None => return,
                };
                let current_w = current.right - current.left;
                let current_h = current.bottom - current.top;
                if current_w == width && current_h == height {
                    return;
                }

                self.save_state(hwnd, pid, RestoreKind::ResizedPane);
                update_window(hwnd);
                // SAFETY: `hwnd` is live. SWP_NOMOVE avoids mixing screen
                // and parent-client coordinates. This is a child main-view
                // window, so moving it to the top of its sibling stack lets
                // the expanded content cover the old banner slot without
                // affecting top-level KakaoTalk/chat-window ordering.
                let _ = unsafe {
                    SetWindowPos(
                        hwnd,
                        Some(HWND_TOP),
                        0,
                        0,
                        width,
                        height,
                        SWP_NOACTIVATE | SWP_NOMOVE,
                    )
                };
                if let Some(main) = self.main_hwnd {
                    update_window(main);
                }
            }
            AdWindow::QtBanner { hwnd } => {
                if !is_window(hwnd) {
                    return;
                }
                self.save_state(hwnd, pid, RestoreKind::QtBanner);
                cloak_qt_banner(hwnd);
                if is_window_visible(hwnd) {
                    debug!("hiding Qt6 banner hwnd={:?}", hwnd.0);
                    show_window_safe(hwnd, pid, SW_HIDE);
                }
            }
            AdWindow::BannerSlot { hwnd } | AdWindow::Popup { hwnd } => {
                if !is_window(hwnd) || !is_window_visible(hwnd) {
                    return;
                }
                let kind = match ad {
                    AdWindow::Popup { .. } => RestoreKind::HiddenPopup,
                    _ => RestoreKind::HiddenWindow,
                };
                self.save_state(hwnd, pid, kind);
                show_window_safe(hwnd, pid, SW_HIDE);
                if kind == RestoreKind::HiddenWindow
                    && let Some(main) = self.main_hwnd
                {
                    update_window(main);
                }
            }
        }
    }

    fn save_state(&mut self, hwnd: HWND, pid: u32, kind: RestoreKind) {
        let key = hwnd.0 as isize;
        if self.original.contains_key(&key) {
            return;
        }

        if let Some(rect) = window_rect(hwnd) {
            self.original.insert(
                key,
                WindowState {
                    pid,
                    rect,
                    visible: is_window_visible(hwnd),
                    ex_style: (kind == RestoreKind::QtBanner).then(|| get_ex_style(hwnd)),
                    kind,
                },
            );
        }
    }
}

pub fn find_kakaotalk_window() -> Option<HWND> {
    let pid = find_kakaotalk_process()?;
    if let Some(main) = find_kakaotalk_main_hwnd(pid) {
        return Some(main);
    }
    if kakaotalk_process_image(pid)? == KakaoTalkClient::Qt6 {
        return None;
    }

    // Preserve the legacy fallback for main windows with a nonstandard title.
    enum_top_level_windows(None).into_iter().find(|&hwnd| {
        window_pid(hwnd) == pid
            && is_window_visible(hwnd)
            && (get_style(hwnd) as u32) & WS_POPUP.0 == 0
            && !window_text(hwnd).is_empty()
    })
}

fn find_qt_banner(
    main: HWND,
    pid: u32,
    recent_banner: Option<HWND>,
    was_hidden_by_us: impl Fn(HWND) -> bool,
) -> Option<QtBannerGeometry> {
    let qt_class = class_name(main);
    if !is_qt6_window_class(&qt_class) {
        return None;
    }

    let _physical_coordinates = PhysicalCoordinates::enter()?;
    // SAFETY: Both queries read state from the verified Qt main HWND.
    let (dpi, maximized) = unsafe { (GetDpiForWindow(main), IsZoomed(main).as_bool()) };
    window_rect(main).and_then(|main_rect| {
        let client_screen = qt_client_screen_rect(main)?;
        // A maximized outer frame can extend behind the taskbar and beyond the
        // monitor. The banner is anchored to Qt's client area in that state.
        let banner_frame = if maximized {
            &client_screen
        } else {
            &main_rect
        };
        let candidates = enum_top_level_windows(Some(window_thread_id(main)));
        let mut matches = candidates.into_iter().filter_map(|hwnd| {
            if hwnd == main || window_pid(hwnd) != pid {
                return None;
            }
            let hidden_by_us = was_hidden_by_us(hwnd);
            if !is_window_visible(hwnd) && !hidden_by_us {
                return None;
            }
            // SAFETY: GetWindow and GetWindowLongW read attributes of a live HWND.
            let (owner, ex_style) = unsafe {
                (
                    GetWindow(hwnd, GW_OWNER).ok(),
                    GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
                )
            };
            if owner != Some(main)
                || get_style(hwnd) as u32 & WS_POPUP.0 == 0
                || ex_style & WS_EX_NOACTIVATE.0 == 0
                || class_name(hwnd) != qt_class
            {
                return None;
            }
            let ad_rect = window_rect(hwnd)?;
            let aligned = is_qt_banner_rect(banner_frame, &ad_rect, dpi);
            let recent = recent_banner == Some(hwnd)
                && hidden_by_us
                && is_qt_banner_height(ad_rect.bottom - ad_rect.top, dpi);
            if !(aligned || recent)
                || !enum_descendants(hwnd).into_iter().any(|child| {
                    window_pid(child) == pid && class_name(child) == "Chrome_WidgetWin_0"
                })
            {
                return None;
            }
            Some((hwnd, ad_rect, aligned))
        });
        let (hwnd, ad_rect, aligned) = matches.next()?;
        if matches.next().is_some() {
            return None;
        }

        let full_window = RECT {
            left: 0,
            top: 0,
            right: main_rect.right - main_rect.left,
            bottom: main_rect.bottom - main_rect.top,
        };
        // With DWM frame rendering disabled, the native left and right frame
        // become visible. Use the actual Qt client edges at this monitor's DPI.
        let client = relative_rect(client_screen, main_rect);
        let left = client.left.clamp(0, full_window.right);
        let right = client.right.clamp(0, full_window.right);
        let top = client.top.max(0);
        let bottom = qt_banner_cutoff(client_screen.bottom, &ad_rect, aligned) - main_rect.top;
        let crop = RECT {
            left,
            top,
            right,
            bottom,
        };
        is_valid_qt_crop(&crop, dpi).then_some(QtBannerGeometry {
            hwnd,
            crop,
            client_screen,
            height: ad_rect.bottom - ad_rect.top,
            #[cfg(test)]
            full_window,
            dpi,
            aligned,
        })
    })
}

fn qt_client_screen_rect(hwnd: HWND) -> Option<RECT> {
    let mut client = RECT::default();
    let mut origin = POINT::default();
    // SAFETY: Both pointers are writable stack values for the verified Qt HWND.
    unsafe {
        GetClientRect(hwnd, &mut client).ok()?;
        if !ClientToScreen(hwnd, &mut origin).as_bool() {
            return None;
        }
    }
    Some(RECT {
        left: origin.x,
        top: origin.y,
        right: origin.x + client.right,
        bottom: origin.y + client.bottom,
    })
}

fn fit_qt_maximized_client(
    hwnd: HWND,
    banner: &QtBannerGeometry,
    previous: Option<QtMaximizedLayout>,
) -> Option<(Option<QtMaximizedLayout>, RECT)> {
    let _coordinates = PhysicalCoordinates::enter()?;
    let work = monitor_work_area(hwnd)?;
    let window = window_rect(hwnd)?;
    let target = RECT {
        bottom: work.bottom + banner.height,
        ..work
    };
    let previous = previous.filter(|layout| layout.window == window);
    if banner.client_screen == target {
        return Some((previous, relative_rect(work, window)));
    }
    if previous.is_some_and(|layout| !layout.expanded && layout.target_client == target) {
        return Some((previous, banner.crop));
    }

    let native_window = previous.map_or(window, |layout| layout.native_window);
    let expanded = expand_qt_maximized_client(hwnd, target, native_window, banner.dpi);
    let actual = window_rect(hwnd)?;
    let layout = QtMaximizedLayout {
        native_window,
        window: actual,
        target_client: target,
        expanded,
    };
    Some((
        Some(layout),
        if expanded {
            relative_rect(work, actual)
        } else {
            banner.crop
        },
    ))
}

fn relative_rect(screen: RECT, window: RECT) -> RECT {
    RECT {
        left: screen.left - window.left,
        top: screen.top - window.top,
        right: screen.right - window.left,
        bottom: screen.bottom - window.top,
    }
}

fn expand_qt_maximized_client(hwnd: HWND, target: RECT, native_window: RECT, dpi: u32) -> bool {
    if !is_window_visible(hwnd) || is_iconic(hwnd) || is_hung_app_window(hwnd) {
        return false;
    }
    let style = get_style(hwnd) as u32;
    if style & WS_MAXIMIZE.0 == 0 {
        return false;
    }
    let normal_style = style & !WS_MAXIMIZE.0;
    let mut bounds = target;
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    // SAFETY: The HWND belongs to the verified Qt main window. The frame and
    // placement APIs use live stack values under the caller's physical DPI context.
    unsafe {
        let ex_style = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
        if AdjustWindowRectExForDpi(
            &mut bounds,
            WINDOW_STYLE(normal_style),
            !GetMenu(hwnd).is_invalid(),
            ex_style,
            dpi,
        )
        .is_err()
            || GetWindowPlacement(hwnd, &mut placement).is_err()
            || placement.showCmd != SW_SHOWMAXIMIZED.0 as u32
            || SetWindowLongW(hwnd, GWL_STYLE, normal_style as i32) == 0
        {
            return false;
        }

        // Windows clamps a maximized client to the work area when recalculating
        // its frame. Lay out the extra banner height without that clamp, then
        // restore the zoom flag and the original normal-window placement.
        let positioned = place_qt_maximized_window(hwnd, bounds);
        let zoom_style = get_style(hwnd) as u32 | WS_MAXIMIZE.0;
        let zoomed = SetWindowLongW(hwnd, GWL_STYLE, zoom_style as i32) != 0;
        let placed = is_window_visible(hwnd)
            && IsZoomed(hwnd).as_bool()
            && SetWindowPlacement(hwnd, &placement).is_ok();
        if positioned && zoomed && placed && qt_client_screen_rect(hwnd) == Some(target) {
            return true;
        }

        let _ = SetWindowLongW(hwnd, GWL_STYLE, (get_style(hwnd) as u32 | WS_MAXIMIZE.0) as i32);
        let _ = place_qt_maximized_window(hwnd, native_window);
        if is_window_visible(hwnd) && IsZoomed(hwnd).as_bool() {
            let _ = SetWindowPlacement(hwnd, &placement);
        }
        false
    }
}

fn restore_qt_maximized_bounds(hwnd: HWND, layout: QtMaximizedLayout) -> bool {
    let Some(_coordinates) = PhysicalCoordinates::enter() else {
        return false;
    };
    // SAFETY: IsZoomed only reads the state of the verified Qt main window.
    if !unsafe { IsZoomed(hwnd).as_bool() }
        || is_iconic(hwnd)
        || window_rect(hwnd) != Some(layout.window)
    {
        return true;
    }
    place_qt_maximized_window(hwnd, layout.native_window)
}

fn place_qt_maximized_window(hwnd: HWND, bounds: RECT) -> bool {
    // SAFETY: The target is the verified Qt main window. Move it in physical
    // coordinates without changing focus or its place in the window stack.
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            bounds.left,
            bounds.top,
            bounds.right - bounds.left,
            bounds.bottom - bounds.top,
            SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
        )
    }
    .is_ok()
}

fn qt_banner_cutoff(client_bottom: i32, banner: &RECT, aligned: bool) -> i32 {
    // Qt may place the WebView one frame after the native client resized.
    // Reserve the banner's actual height, with no extra drag-time margin.
    let projected_top = client_bottom - (banner.bottom - banner.top);
    if aligned {
        projected_top.min(banner.top)
    } else {
        projected_top
    }
}

fn is_qt_banner_height(height: i32, dpi: u32) -> bool {
    dpi != 0
        && (97..=103).contains(&((i64::from(height) * 96 + i64::from(dpi / 2)) / i64::from(dpi)))
}

fn is_qt_banner_rect(main: &RECT, banner: &RECT, dpi: u32) -> bool {
    if dpi == 0 {
        return false;
    }
    let to_logical = |pixels: i32| {
        let pixels = i64::from(pixels);
        (pixels * 96 + i64::from(dpi / 2)) / i64::from(dpi)
    };
    let left = banner.left - main.left;
    let right = main.right - banner.right;
    let bottom = main.bottom - banner.bottom;
    if banner.top <= main.top || left < 0 || right < 0 || bottom < 0 {
        return false;
    }
    let width = to_logical(banner.right - banner.left);
    let nearly_full_width = to_logical(left) <= 16 && to_logical(right) <= 16;
    let centered_fixed_width =
        (397..=403).contains(&width) && to_logical((left - right).abs()) <= 4;
    is_qt_banner_height(banner.bottom - banner.top, dpi)
        && width >= 300
        && to_logical(bottom) <= 16
        && (nearly_full_width || centered_fixed_width)
}

fn window_region(hwnd: HWND) -> (GDI_REGION_TYPE, RECT) {
    // GetWindowRgnBox virtualizes its result for a DPI-unaware worker. Compare
    // regions in the same physical coordinates used for the banner geometry.
    let _physical_coordinates = PhysicalCoordinates::enter();
    let mut bounds = RECT::default();
    // SAFETY: `bounds` is a valid output buffer for the region's bounding box.
    let kind = unsafe { GetWindowRgnBox(hwnd, &mut bounds) };
    (kind, bounds)
}

fn qt_client_top(hwnd: HWND) -> Option<i32> {
    let mut origin = POINT::default();
    // SAFETY: `origin` is an initialized client point and a valid output buffer.
    unsafe { ClientToScreen(hwnd, &mut origin) }
        .as_bool()
        .then_some(origin.y)
}

fn adjust_qt_caption(hwnd: HWND, restore: Option<QtCaptionAdjustment>, dpi: u32) -> Option<i32> {
    let _physical_coordinates = PhysicalCoordinates::enter()?;
    let current = get_style(hwnd) as u32;
    let desired = if restore.is_some() {
        current | WS_DLGFRAME.0
    } else {
        current & !WS_DLGFRAME.0
    };
    if current == desired {
        return Some(0);
    }

    let outer = window_rect(hwnd)?;
    // SAFETY: Both queries read the verified Qt main window's state.
    let normal = unsafe { !IsIconic(hwnd).as_bool() && !IsZoomed(hwnd).as_bool() };
    let client_top = if normal {
        Some(qt_client_top(hwnd)?)
    } else {
        None
    };
    let mut placement = WINDOWPLACEMENT {
        length: size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    if !normal && restore.is_some() {
        // SAFETY: `placement` is a writable, correctly sized output structure.
        unsafe { GetWindowPlacement(hwnd, &mut placement) }.ok()?;
    }

    let frame_flags = SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_FRAMECHANGED;
    let refresh = || {
        // SAFETY: The arguments request a frame recalculation at the current position and size.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                frame_flags | SWP_NOMOVE | SWP_NOSIZE,
            )
        }
    };
    let position = |top_shift| {
        // SAFETY: These are screen coordinates under the per-monitor DPI context.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                outer.left,
                outer.top - top_shift,
                outer.right - outer.left,
                outer.bottom - outer.top + top_shift,
                frame_flags,
            )
        }
    };
    // SAFETY: Only the dialog-frame bit is written on the verified Qt HWND.
    if unsafe { SetWindowLongW(hwnd, GWL_STYLE, desired as i32) } == 0 {
        return None;
    }
    let adjusted = (|| {
        refresh().ok()?;
        if let Some(top) = client_top {
            let shift = qt_client_top(hwnd)? - top;
            if !(-64..=64).contains(&shift) {
                return None;
            }
            if shift != 0 {
                position(shift).ok()?;
                if (qt_client_top(hwnd)? - top).abs() > 1 {
                    return None;
                }
            }
            return Some(shift);
        }
        if let Some(saved) = restore
            && saved.top_shift != 0
            && saved.dpi != 0
            && is_window_visible(hwnd)
        {
            // SAFETY: Both queries read the verified Qt main window's state.
            let matches_show_cmd = unsafe {
                (IsZoomed(hwnd).as_bool() && placement.showCmd == SW_SHOWMAXIMIZED.0 as u32)
                    || (IsIconic(hwnd).as_bool() && placement.showCmd == SW_SHOWMINIMIZED.0 as u32)
            };
            if matches_show_cmd {
                // The saved normal placement still includes the earlier compensation.
                placement.rcNormalPosition.top += (saved.top_shift * dpi as i32) / saved.dpi as i32;
                // SAFETY: `placement` came from GetWindowPlacement for this HWND and its showCmd matches.
                unsafe { SetWindowPlacement(hwnd, &placement) }.ok()?;
            }
        }
        Some(0)
    })();
    if adjusted.is_none() {
        // SAFETY: Restore the original style after an unsuccessful adjustment.
        let _ = unsafe { SetWindowLongW(hwnd, GWL_STYLE, current as i32) };
        if normal {
            let _ = position(0);
        } else {
            let _ = refresh();
        }
    }
    adjusted
}

fn dwm_frame_enabled(hwnd: HWND) -> Option<bool> {
    let mut enabled = BOOL(0);
    // SAFETY: DWM writes a BOOL into this stack slot for this attribute.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_ENABLED,
            (&mut enabled as *mut BOOL).cast(),
            size_of::<BOOL>() as u32,
        )
    }
    .ok()
    .map(|_| enabled.as_bool())
}

fn set_dwm_frame_policy(hwnd: HWND, policy: DWMNCRENDERINGPOLICY) -> bool {
    // SAFETY: This attribute expects a DWMNCRENDERINGPOLICY passed by pointer.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_NCRENDERING_POLICY,
            (&policy as *const DWMNCRENDERINGPOLICY).cast(),
            size_of::<DWMNCRENDERINGPOLICY>() as u32,
        )
    }
    .is_ok()
}

fn dwm_corner_preference(hwnd: HWND) -> Option<DWM_WINDOW_CORNER_PREFERENCE> {
    let mut preference = DWMWCP_DEFAULT;
    // SAFETY: DWM writes a DWM_WINDOW_CORNER_PREFERENCE into this stack slot.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&mut preference as *mut DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
    }
    .ok()
    .map(|_| preference)
}

fn set_dwm_corner_preference(hwnd: HWND, preference: DWM_WINDOW_CORNER_PREFERENCE) -> bool {
    // SAFETY: This attribute expects a DWM_WINDOW_CORNER_PREFERENCE passed by pointer.
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&preference as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        )
    }
    .is_ok()
}

fn is_qt_default_client_size(client: &RECT, dpi: u32) -> bool {
    if dpi == 0 {
        return false;
    }
    let to_logical = |pixels: i32| {
        let pixels = i64::from(pixels);
        (pixels * 96 + i64::from(dpi / 2)) / i64::from(dpi)
    };
    let width = to_logical(client.right - client.left);
    let height = to_logical(client.bottom - client.top);
    QT_DEFAULT_CLIENT_SIZES.iter().any(|&(default_w, default_h)| {
        (width - i64::from(default_w)).abs() <= i64::from(QT_DEFAULT_SIZE_TOLERANCE_PX)
            && (height - i64::from(default_h)).abs() <= i64::from(QT_DEFAULT_SIZE_TOLERANCE_PX)
    })
}

fn expand_qt_normal_height(
    hwnd: HWND,
    banner_height: i32,
    dpi: u32,
) -> Option<QtNormalHeightExpansion> {
    if banner_height <= 0 || dpi == 0 {
        return None;
    }
    let _coordinates = PhysicalCoordinates::enter()?;
    // SAFETY: Both queries read the verified Qt main window's state.
    if !is_window_visible(hwnd)
        || is_iconic(hwnd)
        || unsafe { IsZoomed(hwnd).as_bool() }
        || is_hung_app_window(hwnd)
    {
        return None;
    }
    let outer = window_rect(hwnd)?;
    let outer_width = outer.right - outer.left;
    let outer_height = outer.bottom - outer.top;
    if outer_width <= 0 || outer_height <= 0 {
        return None;
    }
    let mut target_height = outer_height + banner_height;
    if let Some(work) = monitor_work_area(hwnd) {
        let max_height = (work.bottom - work.top) + banner_height;
        target_height = target_height.min(max_height);
    }
    if target_height <= outer_height {
        return None;
    }
    // SAFETY: Expand the verified Qt main window vertically by the removed banner height
    // without moving it or changing activation/Z-order.
    unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            outer_width,
            target_height,
            SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
        )
    }
    .ok()?;
    let actual = window_rect(hwnd)?;
    let actual_height = actual.bottom - actual.top;
    let added_height = actual_height - outer_height;
    (added_height > 0).then_some(QtNormalHeightExpansion {
        added_height,
        expanded_height: actual_height,
        dpi,
    })
}

enum NormalHeightRestore {
    Restored,
    UserResized,
    Failed,
}

fn restore_qt_normal_height(
    hwnd: HWND,
    expansion: QtNormalHeightExpansion,
) -> NormalHeightRestore {
    let Some(_coordinates) = PhysicalCoordinates::enter() else {
        return NormalHeightRestore::Failed;
    };
    // SAFETY: Both queries read the verified Qt main window's state.
    if unsafe { IsZoomed(hwnd).as_bool() } || is_iconic(hwnd) {
        return NormalHeightRestore::UserResized;
    }
    let Some(outer) = window_rect(hwnd) else {
        return NormalHeightRestore::Failed;
    };
    let current_width = outer.right - outer.left;
    let current_height = outer.bottom - outer.top;
    // SAFETY: GetDpiForWindow reads the verified Qt main HWND's current DPI.
    let current_dpi = unsafe { GetDpiForWindow(hwnd) };
    let dpi = if current_dpi != 0 {
        current_dpi
    } else {
        expansion.dpi
    };
    let scale = |pixels: i32| -> i32 {
        if expansion.dpi == 0 {
            pixels
        } else {
            ((i64::from(pixels) * i64::from(dpi) + i64::from(expansion.dpi / 2))
                / i64::from(expansion.dpi)) as i32
        }
    };
    let expected_height = scale(expansion.expanded_height);
    let tolerance = scale(QT_DEFAULT_SIZE_TOLERANCE_PX).max(2);
    if (current_height - expected_height).abs() > tolerance {
        return NormalHeightRestore::UserResized;
    }
    let restored_height = current_height - scale(expansion.added_height);
    if current_width <= 0 || restored_height <= 0 {
        return NormalHeightRestore::UserResized;
    }
    // SAFETY: Restore only the height added for the removed banner without changing
    // position, activation, or Z-order.
    if unsafe {
        SetWindowPos(
            hwnd,
            None,
            0,
            0,
            current_width,
            restored_height,
            SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER,
        )
    }
    .is_ok()
    {
        NormalHeightRestore::Restored
    } else {
        NormalHeightRestore::Failed
    }
}

fn is_valid_qt_crop(crop: &RECT, dpi: u32) -> bool {
    if dpi == 0 || crop.left < 0 || crop.top < 0 {
        return false;
    }
    let width = crop.right - crop.left;
    let height = crop.bottom - crop.top;
    if width <= 0 || height <= 0 {
        return false;
    }
    let to_logical = |pixels: i32| (i64::from(pixels) * 96 + i64::from(dpi / 2)) / i64::from(dpi);
    to_logical(width) >= i64::from(QT_CROP_MIN_LOGICAL_DIM)
        && to_logical(height) >= i64::from(QT_CROP_MIN_LOGICAL_DIM)
}

fn cloak_qt_banner(hwnd: HWND) {
    let current = get_ex_style(hwnd);
    let desired = current | WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0;
    if current != desired {
        // SAFETY: Adding layered + transparent ex-styles to the verified Qt banner popup
        // keeps it invisible and click-through even if KakaoTalk calls ShowWindow(SW_SHOW)
        // when restoring from Esc/tray before our WinEvent hook re-hides it.
        let _ = unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, desired as i32) };
    }
    // SAFETY: `hwnd` has WS_EX_LAYERED set above; alpha 0 prevents any single-frame ad flash.
    let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA) };
}

fn uncloak_qt_banner(hwnd: HWND, original_ex_style: u32) {
    if original_ex_style & WS_EX_LAYERED.0 != 0 {
        // SAFETY: Restore full opacity on a banner that was originally layered.
        let _ = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA) };
    }
    if get_ex_style(hwnd) != original_ex_style {
        // SAFETY: Restore the original extended style of the verified Qt banner popup.
        let _ = unsafe { SetWindowLongW(hwnd, GWL_EXSTYLE, original_ex_style as i32) };
    }
}

fn show_window_safe(hwnd: HWND, pid: u32, cmd: SHOW_WINDOW_CMD) {
    if pid == std::process::id() {
        // SAFETY: Same-process window (e.g., unit tests); ShowWindow applies synchronously.
        let _ = unsafe { ShowWindow(hwnd, cmd) };
    } else {
        // SAFETY: ShowWindowAsync posts the visibility change without blocking on the
        // target process's UI thread, avoiding cross-process deadlocks.
        let _ = unsafe { ShowWindowAsync(hwnd, cmd) };
    }
}

fn qt_resize_preview(mut clip: RECT, current: RECT, desired: RECT) -> RECT {
    clip.right += ((desired.right - desired.left) - (current.right - current.left)).min(0);
    clip.bottom += ((desired.bottom - desired.top) - (current.bottom - current.top)).min(0);
    clip
}

fn set_qt_window_region(hwnd: HWND, bounds: RECT, corner_diameter: i32, redraw: bool) -> bool {
    let Some(_physical_coordinates) = PhysicalCoordinates::enter() else {
        return false;
    };
    // SAFETY: The region uses coordinates relative to the verified Qt main HWND.
    // Windows takes ownership of the region only if SetWindowRgn succeeds.
    unsafe {
        let region = if corner_diameter == 0 {
            CreateRectRgn(bounds.left, bounds.top, bounds.right, bounds.bottom)
        } else {
            // GDI's rounded region ends one pixel before the rectangular bounds.
            CreateRoundRectRgn(
                bounds.left,
                bounds.top,
                bounds.right + 1,
                bounds.bottom + 1,
                corner_diameter,
                corner_diameter,
            )
        };
        if region.is_invalid() {
            return false;
        }
        if SetWindowRgn(hwnd, Some(region), redraw) != 0 {
            return true;
        }
        let _ = DeleteObject(region.into());
        false
    }
}

fn enum_top_level_windows(thread: Option<u32>) -> Vec<HWND> {
    let mut windows = Vec::new();
    let lparam = LPARAM(&mut windows as *mut Vec<HWND> as isize);
    // SAFETY: Both enumerators call back synchronously while `windows` is live.
    unsafe {
        match thread {
            Some(id) => {
                let _ = EnumThreadWindows(id, Some(collect_descendant), lparam);
            }
            None => {
                let _ = EnumWindows(Some(collect_descendant), lparam);
            }
        }
    }
    windows
}

fn enum_descendants(parent: HWND) -> Vec<HWND> {
    let mut buf: Vec<HWND> = Vec::new();
    let lparam = LPARAM(&mut buf as *mut Vec<HWND> as isize);
    // SAFETY: `buf` outlives this synchronous EnumChildWindows call; the
    // callback writes into the live Vec via `lparam`.
    let _ = unsafe { EnumChildWindows(Some(parent), Some(collect_descendant), lparam) };
    buf
}

unsafe extern "system" fn collect_descendant(hwnd: HWND, lparam: LPARAM) -> BOOL {
    let buf = lparam.0 as *mut Vec<HWND>;
    // SAFETY: `buf` points to the live Vec passed by enum_descendants.
    unsafe { (*buf).push(hwnd) };
    BOOL(1)
}

fn enum_direct_children(parent: HWND) -> Vec<HWND> {
    enum_descendants(parent)
        .into_iter()
        .filter(|h| parent_hwnd(*h).map(|p| p.0) == Some(parent.0))
        .collect()
}

fn has_descendant_class_prefix(hwnd: HWND, prefix: &str) -> bool {
    struct Search<'a> {
        prefix: &'a str,
        found: bool,
    }

    unsafe extern "system" fn check(child: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to the live `Search` on the caller's stack.
        let search = unsafe { &mut *(lparam.0 as *mut Search<'_>) };
        let mut buf = [0u16; 256];
        if wide_starts_with_ascii(class_name_wide(child, &mut buf), search.prefix) {
            search.found = true;
            return BOOL(0);
        }
        BOOL(1)
    }

    let mut search = Search {
        prefix,
        found: false,
    };
    let lparam = LPARAM(&mut search as *mut Search<'_> as isize);
    // SAFETY: `search` outlives this synchronous EnumChildWindows call.
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(check), lparam) };
    search.found
}

fn has_chrome_descendant(hwnd: HWND) -> bool {
    let mut found = false;

    unsafe extern "system" fn check(child: HWND, lparam: LPARAM) -> BOOL {
        let mut buf = [0u16; 512];
        if wide_eq_ascii(window_text_wide(child, &mut buf), "Chrome Legacy Window") {
            // SAFETY: `lparam` points to the live `bool` on the caller's stack.
            unsafe { *(lparam.0 as *mut bool) = true };
            return BOOL(0);
        }
        BOOL(1)
    }

    let lparam = LPARAM(&mut found as *mut bool as isize);
    // SAFETY: `found` outlives this synchronous EnumChildWindows call.
    let _ = unsafe { EnumChildWindows(Some(hwnd), Some(check), lparam) };
    found
}

fn window_dpi(hwnd: HWND) -> u32 {
    // SAFETY: GetDpiForWindow reads the DPI of a live HWND and returns 0 on failure.
    let dpi = unsafe { GetDpiForWindow(hwnd) };
    if dpi == 0 { 96 } else { dpi }
}

fn scale_for_dpi(logical_px: i32, dpi: u32) -> i32 {
    if dpi == 0 {
        return logical_px;
    }
    ((i64::from(logical_px) * i64::from(dpi) + 48) / 96) as i32
}

fn to_logical_px(physical_px: i32, dpi: u32) -> i32 {
    if dpi == 0 {
        return physical_px;
    }
    ((i64::from(physical_px) * 96 + i64::from(dpi / 2)) / i64::from(dpi)) as i32
}

fn is_bottom_banner_rect(main_rect: &RECT, rect: &RECT, dpi: u32) -> bool {
    let main_width = main_rect.right - main_rect.left;
    let width = rect.right - rect.left;
    let height = to_logical_px(rect.bottom - rect.top, dpi);
    let bottom_gap = to_logical_px((main_rect.bottom - rect.bottom).abs(), dpi);
    let near_bottom = bottom_gap <= DIRECT_BANNER_BOTTOM_TOLERANCE_PX;
    let wide_enough = (width as f32) >= (main_width as f32) * DIRECT_BANNER_MIN_WIDTH_RATIO;
    let exact_height = DIRECT_BANNER_HEIGHTS
        .iter()
        .any(|expected| (height - expected).abs() <= DIRECT_BANNER_HEIGHT_TOLERANCE_PX);

    near_bottom && wide_enough && exact_height
}

struct PopupCtx {
    main: Option<HWND>,
    main_rect: Option<RECT>,
    main_dpi: u32,
    pid: u32,
    seen: HashSet<isize>,
    out: Vec<AdWindow>,
}

fn find_popup_ads(main: Option<HWND>, pid: u32) -> Vec<AdWindow> {
    let mut ctx = PopupCtx {
        main,
        main_rect: main.and_then(window_rect),
        main_dpi: main.map_or(96, window_dpi),
        pid,
        seen: HashSet::new(),
        out: Vec::new(),
    };
    let lparam = LPARAM(&mut ctx as *mut PopupCtx as isize);
    // SAFETY: ctx outlives this synchronous EnumWindows call.
    let _ = unsafe { EnumWindows(Some(collect_popup), lparam) };
    if let Some(thread_id) = main.map(window_thread_id).filter(|id| *id != 0) {
        // SAFETY: ctx still outlives this synchronous EnumThreadWindows call.
        let _ = unsafe { EnumThreadWindows(thread_id, Some(collect_popup), lparam) };
    }
    ctx.out
}

fn enum_related_process_windows(main_hwnd: HWND, pid: u32) -> Vec<HWND> {
    struct Ctx {
        pid: u32,
        out: Vec<HWND>,
    }

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: lparam points at the live Ctx created in
        // enum_related_process_windows.
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        if window_pid(hwnd) == ctx.pid {
            ctx.out.push(hwnd);
        }
        BOOL(1)
    }

    let mut ctx = Ctx {
        pid,
        out: Vec::new(),
    };
    let lparam = LPARAM(&mut ctx as *mut Ctx as isize);
    // SAFETY: ctx outlives this synchronous EnumWindows call.
    let _ = unsafe { EnumWindows(Some(collect), lparam) };
    let thread_id = window_thread_id(main_hwnd);
    if thread_id != 0 {
        // SAFETY: ctx outlives this synchronous EnumThreadWindows call.
        let _ = unsafe { EnumThreadWindows(thread_id, Some(collect), lparam) };
    }
    let parents = ctx.out.clone();
    for parent in parents {
        for child in enum_descendants(parent) {
            if window_pid(child) == pid {
                ctx.out.push(child);
            }
        }
    }
    ctx.out.sort_by_key(|h| h.0 as isize);
    ctx.out.dedup_by_key(|h| h.0 as isize);
    ctx.out
}

fn is_bottom_banner_frame(hwnd: HWND, main: HWND, main_rect: &RECT, dpi: u32) -> bool {
    if !is_window_visible(hwnd) || parent_hwnd(hwnd) != Some(main) {
        return false;
    }
    let mut class_buf = [0u16; 256];
    let mut text_buf = [0u16; 512];
    if !wide_eq_ascii(class_name_wide(hwnd, &mut class_buf), "EVA_Window_Dblclk")
        || !window_text_wide(hwnd, &mut text_buf).is_empty()
    {
        return false;
    }
    let rect = match window_rect(hwnd) {
        Some(r) => r,
        None => return false,
    };
    is_bottom_banner_rect(main_rect, &rect, dpi)
}

unsafe extern "system" fn collect_popup(hwnd: HWND, lparam: LPARAM) -> BOOL {
    // SAFETY: `lparam` points at the live PopupCtx on find_popup_ads's
    // stack frame; the callback runs synchronously.
    let ctx = unsafe { &mut *(lparam.0 as *mut PopupCtx) };
    let key = hwnd.0 as isize;

    if Some(hwnd) == ctx.main || !ctx.seen.insert(key) {
        return BOOL(1);
    }
    if !is_window_visible(hwnd) {
        return BOOL(1);
    }
    if window_pid(hwnd) != ctx.pid {
        return BOOL(1);
    }
    if (get_style(hwnd) as u32) & WS_POPUP.0 == 0 {
        return BOOL(1);
    }

    let rect = match window_rect(hwnd) {
        Some(r) => r,
        None => return BOOL(1),
    };
    let popup_dpi = window_dpi(hwnd);
    let w = to_logical_px(rect.right - rect.left, popup_dpi);
    let h = to_logical_px(rect.bottom - rect.top, popup_dpi);
    if !(POPUP_MIN_DIM..=POPUP_MAX_DIM).contains(&w)
        || !(POPUP_MIN_DIM..=POPUP_MAX_DIM).contains(&h)
    {
        return BOOL(1);
    }

    let title = window_text(hwnd);
    let class = class_name(hwnd);
    let parent = parent_hwnd(hwnd);
    let owned_by_main = parent.is_some() && parent == ctx.main;
    if owned_by_main
        && class == "EVA_Window_Dblclk"
        && ctx
            .main_rect
            .as_ref()
            .is_some_and(|main| is_bottom_banner_rect(main, &rect, ctx.main_dpi))
    {
        return BOOL(1);
    }

    let is_kakaotalk_ad_popup_shape = match class.as_str() {
        "EVA_Window" => title.is_empty() && parent.is_none(),
        "EVA_Window_Dblclk" => title.is_empty() && owned_by_main,
        _ if is_qt6_window_class(&class) => title.is_empty(),
        _ => false,
    };
    let is_ad = (is_kakaotalk_ad_popup_shape && has_chrome_descendant(hwnd))
        || is_corner_rich_popup(hwnd, &class, &title, &rect, popup_dpi)
        || is_qt6_corner_rich_popup(hwnd, &class, &title, &rect, popup_dpi);
    if !is_ad {
        return BOOL(1);
    }

    debug!(
        "popup candidate hwnd={:?} class={} size={}x{} title={:?}",
        hwnd.0, class, w, h, title
    );
    ctx.out.push(AdWindow::Popup { hwnd });
    BOOL(1)
}

fn is_corner_rich_popup(hwnd: HWND, class: &str, title: &str, rect: &RECT, dpi: u32) -> bool {
    if !matches!(class, "EVA_Window" | "EVA_Window_Dblclk") || !title.is_empty() {
        return false;
    }
    if !monitor_work_area(hwnd).is_some_and(|work| is_corner_anchored(&work, rect, dpi)) {
        return false;
    }
    enum_direct_children(hwnd).into_iter().any(|child| {
        is_window_visible(child)
            && class_name(child) == "EVA_ChildWindow"
            && window_text(child).is_empty()
            && window_rect(child).is_some_and(|content| is_rich_pop_content_rect(rect, &content))
    })
}

fn is_qt6_corner_rich_popup(hwnd: HWND, class: &str, title: &str, rect: &RECT, dpi: u32) -> bool {
    if !is_qt6_window_class(class) || !title.is_empty() {
        return false;
    }
    if !monitor_work_area(hwnd).is_some_and(|work| is_corner_anchored(&work, rect, dpi)) {
        return false;
    }
    is_qt6_rich_pop_rect(rect, dpi)
}

fn is_qt6_rich_pop_rect(rect: &RECT, dpi: u32) -> bool {
    let scale = dpi.max(96) as f32 / 96.0;
    let logical_w = (rect.right - rect.left) as f32 / scale;
    let logical_h = (rect.bottom - rect.top) as f32 / scale;
    if logical_w <= 0.0 || logical_h <= 0.0 {
        return false;
    }
    let aspect = logical_w / logical_h;
    (220.0..=450.0).contains(&logical_w)
        && (150.0..=360.0).contains(&logical_h)
        && (1.2..=1.8).contains(&aspect)
}

fn is_corner_anchored(work: &RECT, rect: &RECT, dpi: u32) -> bool {
    to_logical_px((work.right - rect.right).abs(), dpi) <= RICH_POP_CORNER_TOLERANCE_PX
        && to_logical_px((work.bottom - rect.bottom).abs(), dpi) <= RICH_POP_CORNER_TOLERANCE_PX
}

fn is_rich_pop_content_rect(frame: &RECT, content: &RECT) -> bool {
    let frame_width = frame.right - frame.left;
    let width = content.right - content.left;
    let height = content.bottom - content.top;
    if frame_width <= 0 || width <= 0 || height <= 0 {
        return false;
    }
    let aspect = width as f32 / height as f32;
    (width as f32) >= (frame_width as f32) * RICH_POP_MIN_CONTENT_WIDTH_RATIO
        && (RICH_POP_MIN_ASPECT..=RICH_POP_MAX_ASPECT).contains(&aspect)
}

fn monitor_work_area(hwnd: HWND) -> Option<RECT> {
    // SAFETY: MonitorFromWindow accepts any HWND; MONITOR_DEFAULTTONEAREST
    // always yields a monitor handle for a live window.
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: `info` is a live stack MONITORINFO with cbSize initialized as
    // GetMonitorInfoW requires.
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

fn window_pid(hwnd: HWND) -> u32 {
    let mut pid: u32 = 0;
    // SAFETY: `pid` is a live stack u32. GetWindowThreadProcessId accepts a
    // HWND and writes the owning process id when available.
    let _ = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    pid
}

fn window_thread_id(hwnd: HWND) -> u32 {
    // SAFETY: Passing None for the PID out parameter is documented; the
    // return value is the owning thread id or 0 for invalid HWNDs.
    unsafe { GetWindowThreadProcessId(hwnd, None) }
}

fn window_rect(hwnd: HWND) -> Option<RECT> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a live stack RECT. GetWindowRect either fills it
    // and returns Ok or leaves it untouched and returns Err.
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok().map(|_| rect)
}

fn is_window(hwnd: HWND) -> bool {
    // SAFETY: IsWindow accepts any handle value and returns FALSE for
    // invalid handles.
    unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

fn is_iconic(hwnd: HWND) -> bool {
    // SAFETY: IsIconic accepts any HWND value.
    unsafe { IsIconic(hwnd) }.as_bool()
}

fn get_style(hwnd: HWND) -> i32 {
    // SAFETY: GetWindowLongW reads a 32-bit per-window slot.
    unsafe { GetWindowLongW(hwnd, GWL_STYLE) }
}

fn get_ex_style(hwnd: HWND) -> u32 {
    // SAFETY: GetWindowLongW reads a 32-bit per-window extended style slot.
    unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) as u32 }
}

fn parent_hwnd(hwnd: HWND) -> Option<HWND> {
    // SAFETY: GetParent accepts any HWND and returns no parent/invalid via
    // Err or an invalid HWND.
    match unsafe { GetParent(hwnd) } {
        Ok(p) if !p.is_invalid() => Some(p),
        _ => None,
    }
}

fn update_window(hwnd: HWND) {
    if !is_window(hwnd) {
        return;
    }
    const FLAGS: REDRAW_WINDOW_FLAGS =
        REDRAW_WINDOW_FLAGS(RDW_INVALIDATE.0 | RDW_ERASE.0 | RDW_ALLCHILDREN.0 | RDW_UPDATENOW.0);
    // SAFETY: `hwnd` was verified live; None update-rect and update-region
    // mean "the entire window".
    let _ = unsafe { RedrawWindow(Some(hwnd), None, None, FLAGS) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::core::{PCWSTR, w};

    #[test]
    fn qt_banner_geometry_matches_the_bottom_slot_across_dpi() {
        assert!(is_qt_banner_rect(
            &rect(710, 258, 1126, 767),
            &rect(718, 659, 1118, 759),
            96
        ));
        let main = rect(-1800, 200, -900, 1000);
        assert!(is_qt_banner_rect(&main, &rect(-1788, 838, -912, 988), 144));
        assert!(is_qt_banner_rect(&main, &rect(-1650, 838, -1050, 988), 144));
        assert!(!is_qt_banner_rect(
            &main,
            &rect(-1650, 820, -1050, 970),
            144
        ));
        assert!(!is_qt_banner_rect(
            &main,
            &rect(-1690, 838, -1090, 988),
            144
        ));
        assert!(!is_qt_banner_rect(
            &main,
            &rect(-1650, 910, -1050, 988),
            144
        ));
    }

    #[test]
    fn qt_banner_matches_maximized_client_above_taskbar() {
        let outer = rect(-8, -8, 2568, 1448);
        let client = rect(0, 0, 2560, 1392);
        let banner = rect(0, 1292, 2560, 1392);
        assert!(!is_qt_banner_rect(&outer, &banner, 96));
        assert!(is_qt_banner_rect(&client, &banner, 96));
        assert_eq!(qt_banner_cutoff(client.bottom, &banner, true), 1292);
    }

    #[test]
    fn expanded_maximized_clip_ends_at_the_work_area() {
        let work = rect(-3840, 0, 0, 2088);
        let outer = rect(-3851, -11, 11, 2249);
        let ad = rect(-3840, 2088, 0, 2238);
        assert_eq!(qt_banner_cutoff(2238, &ad, true), work.bottom);
        assert_eq!(relative_rect(work, outer), rect(11, 11, 3851, 2099));
    }

    /// Exercises the blocker against the real Qt6 banner and restores the
    /// original visibility before asserting. Run with KakaoTalk open.
    #[test]
    #[ignore]
    fn qt_banner_live() {
        let pid = find_kakaotalk_process().expect("KakaoTalk is not running");
        assert!(kakaotalk_process_image(pid) == Some(KakaoTalkClient::Qt6));
        let main = find_kakaotalk_main_hwnd(pid).expect("KakaoTalk main window missing");
        assert!(is_window_visible(main), "open the KakaoTalk main window");
        let geometry = find_qt_banner(main, pid, None, |_| true).expect("no Qt6 banner found");
        let banner = geometry.hwnd;
        let was_visible = is_window_visible(banner);
        let original_style = get_style(main) as u32;
        let before = window_region(main);
        let original_dwm_frame = dwm_frame_enabled(main).expect("DWM frame state unavailable");
        let original_dwm_corner = dwm_corner_preference(main);
        assert_eq!(before.0, RGN_ERROR, "the main window already has a region");
        let config = Arc::new(RwLock::new(Config::default()));
        let mut blocker = AdBlocker::new(Arc::clone(&config));
        if !was_visible {
            // Allow testing an already hidden banner without showing it first.
            blocker.save_state(banner, pid, RestoreKind::QtBanner);
        }

        blocker.apply_all();
        for _ in 0..20 {
            if !is_window_visible(banner) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        blocker.apply_all();
        let hidden_with_main_visible = !is_window_visible(banner) && is_window_visible(main);
        let applied = window_region(main);
        let applied_style = get_style(main) as u32;
        let applied_geometry = find_qt_banner(main, pid, None, |hwnd| hwnd == banner);
        let applied_dwm_frame = dwm_frame_enabled(main);
        let applied_dwm_corner = dwm_corner_preference(main);
        blocker.apply_for_pid(pid);
        let reapplied = window_region(main);
        let frame_reset = applied_geometry
            .as_ref()
            .is_some_and(|geometry| set_qt_window_region(main, geometry.full_window, 0, true));
        blocker.apply_for_pid(pid);
        let after_frame_reset = window_region(main);
        config.write().unwrap().ad_block_banner = false;
        blocker.apply_for_pid(pid);
        for _ in 0..20 {
            if is_window_visible(banner) == was_visible {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let restored = window_region(main);
        let restored_dwm_frame = dwm_frame_enabled(main);
        let restored_dwm_corner = dwm_corner_preference(main);
        let restored_style = get_style(main) as u32;
        let banner_restored = is_window_visible(banner) == was_visible;
        blocker.restore_all();

        assert!(hidden_with_main_visible, "the Qt6 banner should be hidden");
        assert_eq!(
            applied_dwm_frame,
            Some(false),
            "DWM can paint outside the region while its frame is enabled"
        );
        assert_eq!(
            Some(applied.1),
            applied_geometry.map(|geometry| geometry.crop),
            "crop should end at the banner top"
        );
        // SAFETY: `main` is the verified KakaoTalk test HWND.
        if !unsafe { IsZoomed(main) }.as_bool() {
            assert_eq!(
                applied_style & WS_DLGFRAME.0,
                0,
                "the native frame should not reset the clipped region during resizing"
            );
        }
        assert_eq!(
            restored_style & WS_DLGFRAME.0,
            original_style & WS_DLGFRAME.0,
            "the original caption style should return"
        );
        assert_eq!(
            applied_dwm_corner,
            original_dwm_corner.map(|_| DWMWCP_DONOTROUND),
            "DWM should stop drawing the old rounded outline"
        );
        assert_eq!(
            reapplied, applied,
            "crop should stay in place after the banner is hidden"
        );
        assert!(
            frame_reset,
            "test could not simulate the system restoring the full region"
        );
        assert_eq!(
            after_frame_reset, applied,
            "crop should return when the system resets the region"
        );
        assert_eq!(
            restored, before,
            "crop should clear when banner blocking is disabled"
        );
        assert!(
            banner_restored,
            "the original banner visibility should be restored"
        );
        assert_eq!(
            restored_dwm_frame,
            Some(original_dwm_frame),
            "the original DWM frame state should return"
        );
        assert_eq!(
            restored_dwm_corner, original_dwm_corner,
            "the original DWM corner preference should return"
        );
    }

    #[test]
    fn qt_default_client_size_matches_stock_and_minimum_sizes_across_dpi() {
        // Stock default (400x654) and minimum (400x500) at 96 DPI (100%).
        assert!(is_qt_default_client_size(&rect(1080, 446, 1480, 1100), 96));
        assert!(is_qt_default_client_size(&rect(1080, 446, 1480, 946), 96));
        // Within +/-2 logical px rounding tolerance.
        assert!(is_qt_default_client_size(&rect(0, 0, 401, 655), 96));
        assert!(is_qt_default_client_size(&rect(0, 0, 399, 499), 96));
        // 120 DPI (125%) and 144 DPI (150%).
        assert!(is_qt_default_client_size(&rect(0, 0, 500, 818), 120));
        assert!(is_qt_default_client_size(&rect(0, 0, 600, 981), 144));
        assert!(is_qt_default_client_size(&rect(0, 0, 600, 750), 144));
        // Already expanded (+100 logical px) or custom user-resized sizes must not match.
        assert!(!is_qt_default_client_size(&rect(0, 0, 400, 754), 96));
        assert!(!is_qt_default_client_size(&rect(0, 0, 400, 600), 96));
        assert!(!is_qt_default_client_size(&rect(0, 0, 450, 654), 96));
        assert!(!is_qt_default_client_size(&rect(0, 0, 500, 800), 96));
        assert!(!is_qt_default_client_size(&rect(0, 0, 600, 1131), 144));
        assert!(!is_qt_default_client_size(&rect(0, 0, 400, 654), 0));
    }

    #[test]
    fn qt_crop_rejects_degenerate_and_tiny_regions_across_dpi() {
        assert!(is_valid_qt_crop(&rect(8, 8, 408, 562), 96));
        assert!(is_valid_qt_crop(&rect(12, 12, 612, 843), 144));
        assert!(!is_valid_qt_crop(&rect(8, 8, 9, 562), 96));
        assert!(!is_valid_qt_crop(&rect(8, 8, 408, 9), 96));
        assert!(!is_valid_qt_crop(&rect(8, 8, 100, 100), 96));
        assert!(!is_valid_qt_crop(&rect(12, 12, 200, 200), 144));
        assert!(!is_valid_qt_crop(&rect(-1, 8, 408, 562), 96));
        assert!(!is_valid_qt_crop(&rect(8, 8, 408, 562), 0));
    }

    #[test]
    fn qt_resize_cutoff_tracks_the_client_with_no_extra_margin() {
        let banner = rect(0, 500, 400, 600);
        assert_eq!(qt_banner_cutoff(600, &banner, true), 500);
        assert_eq!(qt_banner_cutoff(575, &banner, false), 475);
        assert_eq!(qt_banner_cutoff(625, &banner, false), 525);
    }

    #[test]
    fn qt_resize_preview_keeps_the_intersection_of_old_and_requested_bounds() {
        let frame = rect(100, 100, 516, 716);
        let clip = rect(8, 8, 408, 508);
        assert_eq!(
            qt_resize_preview(clip, frame, rect(100, 100, 600, 750)),
            clip
        );
        assert_eq!(
            qt_resize_preview(clip, frame, rect(116, 132, 516, 716)),
            rect(8, 8, 392, 476)
        );
    }

    #[test]
    fn bottom_banner_rect_matches_expected_geometry() {
        let main = rect(100, 100, 700, 900);
        let banner = rect(120, 809, 680, 900);

        assert!(is_bottom_banner_rect(&main, &banner, 96));
    }

    #[test]
    fn bottom_banner_rect_allows_small_height_and_bottom_tolerance() {
        let main = rect(0, 0, 600, 800);

        assert!(is_bottom_banner_rect(&main, &rect(0, 707, 600, 798), 96));
        assert!(is_bottom_banner_rect(&main, &rect(0, 709, 600, 802), 96));
    }

    #[test]
    fn bottom_banner_rect_rejects_wrong_height_bottom_or_width() {
        let main = rect(0, 0, 600, 800);

        assert!(!is_bottom_banner_rect(&main, &rect(0, 680, 600, 800), 96));
        assert!(!is_bottom_banner_rect(&main, &rect(0, 709, 600, 780), 96));
        assert!(!is_bottom_banner_rect(&main, &rect(0, 709, 419, 800), 96));
    }

    #[test]
    fn bottom_banner_rect_accepts_only_supported_height_bands() {
        let main = rect(0, 0, 600, 800);

        for height in [89, 91, 93, 98, 100, 102] {
            assert!(is_bottom_banner_rect(
                &main,
                &rect(0, 800 - height, 600, 800),
                96
            ));
        }
        for height in [88, 94, 97, 103, 120, 150] {
            assert!(!is_bottom_banner_rect(
                &main,
                &rect(0, 800 - height, 600, 800),
                96
            ));
        }
        assert!(!is_bottom_banner_rect(&main, &rect(0, 650, 419, 800), 96));
        assert!(!is_bottom_banner_rect(&main, &rect(0, 630, 600, 780), 96));
    }

    #[test]
    fn bottom_banner_rect_scales_across_hidpi() {
        // 125% (120 DPI): 100 logical px -> 125 physical px.
        let main_125 = rect(0, 0, 750, 1000);
        assert!(is_bottom_banner_rect(
            &main_125,
            &rect(0, 875, 750, 1000),
            120
        ));
        assert!(!is_bottom_banner_rect(
            &main_125,
            &rect(0, 850, 750, 1000),
            120
        ));

        // 150% (144 DPI): 100 logical px -> 150 physical px.
        let main_150 = rect(0, 0, 900, 1200);
        assert!(is_bottom_banner_rect(
            &main_150,
            &rect(0, 1050, 900, 1200),
            144
        ));
        assert!(!is_bottom_banner_rect(
            &main_150,
            &rect(0, 1000, 900, 1200),
            144
        ));
    }

    #[test]
    fn rich_pop_matches_reported_corner_card() {
        // Reported rich pop on a 2560x1440 screen with a 48 px taskbar.
        let work = rect(0, 0, 2560, 1392);
        let card = rect(2250, 1180, 2550, 1369);

        assert!(is_corner_anchored(&work, &card, 96));
        assert!(is_rich_pop_content_rect(&card, &card));
    }

    #[test]
    fn rich_pop_corner_anchor_scales_at_hidpi() {
        // At 150% (144 DPI), 64 logical px tolerance -> 96 physical px.
        let work = rect(0, 0, 3840, 2088);
        assert!(is_corner_anchored(
            &work,
            &rect(3300, 1716, 3750, 1998),
            144
        ));
        assert!(!is_corner_anchored(
            &work,
            &rect(3200, 1600, 3650, 1882),
            144
        ));
    }

    #[test]
    fn rich_pop_rejects_off_corner_or_alert_strip() {
        let work = rect(0, 0, 2560, 1392);

        // Centered dialog of the same size.
        assert!(!is_corner_anchored(&work, &rect(1130, 600, 1430, 789), 96));
        // Bottom-left corner.
        assert!(!is_corner_anchored(&work, &rect(10, 1180, 310, 1369), 96));
        // Short message-alert strip in the same corner.
        let alert = rect(2250, 1279, 2550, 1369);
        assert!(!is_rich_pop_content_rect(&alert, &alert));
        // Content pane much narrower than its frame.
        assert!(!is_rich_pop_content_rect(
            &rect(2150, 1180, 2550, 1369),
            &rect(2250, 1180, 2550, 1369)
        ));
    }

    /// Spawns real top-level windows that mimic the reported rich pop (and
    /// near-miss shapes) in this test process, then runs the popup detector
    /// and hider against them. The KakaoTalk image check lives in `apply`, so
    /// the detector can be pointed at this process's PID. Windows briefly
    /// appear in the bottom-right corner. Run with:
    ///     cargo test -- --ignored --nocapture rich_pop_fake_windows
    #[test]
    #[ignore]
    fn rich_pop_fake_windows() {
        use windows::Win32::Foundation::{LRESULT, POINT, WPARAM};
        use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTOPRIMARY, MonitorFromPoint};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, WINDOW_EX_STYLE,
            WNDCLASSW, WS_CHILD, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_VISIBLE,
        };

        unsafe extern "system" fn wndproc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            // SAFETY: Forwards the unmodified message to the default handler.
            unsafe { DefWindowProcW(h, m, w, l) }
        }

        const FAKE: PCWSTR = w!("CleanKakao_FakeWindow");
        for class in [
            w!("EVA_Window"),
            w!("EVA_Window_Dblclk"),
            w!("EVA_ChildWindow"),
            FAKE,
        ] {
            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                lpszClassName: class,
                ..Default::default()
            };
            // SAFETY: `wc` is fully initialized and `class` is a static literal.
            unsafe { RegisterClassW(&wc) };
        }

        // SAFETY: MonitorFromPoint accepts any point; DEFAULTTOPRIMARY always
        // returns a monitor.
        let primary = unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY) };
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        // SAFETY: `info` is a live MONITORINFO with cbSize set.
        assert!(unsafe { GetMonitorInfoW(primary, &mut info) }.as_bool());
        let work = info.rcWork;

        struct Case {
            name: &'static str,
            class: PCWSTR,
            title: PCWSTR,
            frame: RECT,
            content: RECT,
            content_title: PCWSTR,
            expect: bool,
        }

        let mut seed: u64 = 0x5eed_c1ea_4ca0;
        let mut next = |lo: i32, hi: i32| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            lo + ((seed >> 33) as i32).rem_euclid(hi - lo + 1)
        };

        let pid = std::process::id();
        let rounds = 30;
        let mut checked = 0;
        let mut failures = Vec::new();

        for round in 0..rounds {
            let mr = next(0, 40);
            let mb = next(0, 40);
            let card_h = next(178, 198);
            // Frame anchored at the bottom-right corner, `w` x `h`.
            let corner = |w: i32, h: i32| {
                rect(
                    work.right - mr - w,
                    work.bottom - mb - h,
                    work.right - mr,
                    work.bottom - mb,
                )
            };
            let full = |w: i32, h: i32| rect(0, 0, w, h);
            let center_x = (work.left + work.right) / 2;
            let center_y = (work.top + work.bottom) / 2;

            let cases = [
                Case {
                    name: "corner card EVA_Window",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: true,
                },
                Case {
                    name: "corner card EVA_Window_Dblclk",
                    class: w!("EVA_Window_Dblclk"),
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: true,
                },
                Case {
                    name: "corner alert strip",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, 90),
                    content: full(300, 90),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "corner too wide (1.76)",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, 170),
                    content: full(300, 170),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "corner too tall (1.43)",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, 210),
                    content: full(300, 210),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "centered card",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: rect(center_x - 150, center_y - 95, center_x + 150, center_y + 94),
                    content: full(300, 189),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "bottom-left card",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: rect(
                        work.left + mr,
                        work.bottom - mb - card_h,
                        work.left + mr + 300,
                        work.bottom - mb,
                    ),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "card above corner",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: rect(
                        work.right - mr - 300,
                        work.bottom - 150 - card_h,
                        work.right - mr,
                        work.bottom - 150,
                    ),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "titled frame",
                    class: w!("EVA_Window"),
                    title: w!("Notice"),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "titled content",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!("NotificationView"),
                    expect: false,
                },
                Case {
                    name: "narrow content in wide frame",
                    class: w!("EVA_Window"),
                    title: w!(""),
                    frame: corner(400, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
                Case {
                    name: "non-EVA class",
                    class: FAKE,
                    title: w!(""),
                    frame: corner(300, card_h),
                    content: full(300, card_h),
                    content_title: w!(""),
                    expect: false,
                },
            ];

            for case in cases {
                let f = case.frame;
                let c = case.content;
                // SAFETY: Classes are registered above; all strings are static.
                let frame = unsafe {
                    CreateWindowExW(
                        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                        case.class,
                        case.title,
                        WS_POPUP | WS_VISIBLE,
                        f.left,
                        f.top,
                        f.right - f.left,
                        f.bottom - f.top,
                        None,
                        None,
                        None,
                        None,
                    )
                }
                .expect("create frame");
                // SAFETY: `frame` is a live window owned by this thread.
                let _ = unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        w!("EVA_ChildWindow"),
                        case.content_title,
                        WS_CHILD | WS_VISIBLE,
                        c.left,
                        c.top,
                        c.right - c.left,
                        c.bottom - c.top,
                        Some(frame),
                        None,
                        None,
                        None,
                    )
                }
                .expect("create content");

                let detected = find_popup_ads(None, pid)
                    .iter()
                    .any(|ad| ad.hwnd() == frame);
                let mut ok = detected == case.expect;
                if detected {
                    let mut blocker = AdBlocker::new(Arc::new(RwLock::new(Config::default())));
                    blocker.remove_ad(&AdWindow::Popup { hwnd: frame }, pid);
                    ok &= !is_window_visible(frame);
                }
                if !ok {
                    failures.push(format!(
                        "round {round} '{}': expected {}, detected {detected}, frame={:?}",
                        case.name, case.expect, f
                    ));
                }
                checked += 1;
                // SAFETY: `frame` is owned by this thread; destroying it also
                // destroys its child.
                let _ = unsafe { DestroyWindow(frame) };
            }
        }

        println!(
            "work area {work:?}: {checked} cases, {} failures",
            failures.len()
        );
        for failure in &failures {
            println!("  {failure}");
        }
        assert!(failures.is_empty());
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    /// Ignored by default; meaningful only when KakaoTalk is running on the
    /// host. Run with:
    ///     cargo test -- --ignored --nocapture adblocker_live
    #[test]
    #[ignore]
    fn adblocker_live() {
        let _ = env_logger::builder()
            .filter_module("cleankakao", log::LevelFilter::Debug)
            .is_test(true)
            .try_init();

        let cfg = Arc::new(RwLock::new(Config::default()));
        let mut blocker = AdBlocker::new(cfg);

        let hwnd = find_kakaotalk_window();
        println!("find_kakaotalk_window() = {hwnd:?}");
        let hwnd = hwnd.expect("KakaoTalk main window not found - is it running?");

        let pid = window_pid(hwnd);
        println!("main hwnd pid = {pid}");
        assert!(pid != 0);

        blocker.apply_all();
        println!("saved {} window states:", blocker.original.len());
        for (raw, state) in &blocker.original {
            let h = HWND(*raw as *mut c_void);
            println!(
                "  hwnd=0x{:X} class={} title={:?} rect={:?} visible_before={}",
                *raw,
                class_name(h),
                window_text(h),
                state.rect,
                state.visible
            );
        }

        blocker.restore_all();
        assert!(blocker.original.is_empty());
    }

    /// Diagnostic test that leaves the ad-blocked layout visible for a short
    /// window so it can be checked by eye.
    #[test]
    #[ignore]
    fn adblocker_live_hold() {
        let _ = env_logger::builder()
            .filter_module("cleankakao", log::LevelFilter::Debug)
            .is_test(true)
            .try_init();

        let cfg = Arc::new(RwLock::new(Config::default()));
        let mut blocker = AdBlocker::new(cfg);

        assert!(
            find_kakaotalk_window().is_some(),
            "KakaoTalk main window not found - is it running?"
        );

        blocker.apply_all();
        println!("saved {} window states:", blocker.original.len());
        for (raw, state) in &blocker.original {
            let h = HWND(*raw as *mut c_void);
            println!(
                "  before hwnd=0x{:X} class={} title={:?} rect={:?} visible={}",
                *raw,
                class_name(h),
                window_text(h),
                state.rect,
                state.visible
            );
            println!(
                "   after hwnd=0x{:X} rect={:?} visible={}",
                *raw,
                window_rect(h),
                is_window_visible(h)
            );
        }
        println!("ad-blocked layout is being held for 10 seconds");
        std::thread::sleep(std::time::Duration::from_secs(10));
        blocker.restore_all();
    }
}
