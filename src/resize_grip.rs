use std::cell::Cell;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColorBrush};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForWindow, GetSystemMetricsForDpi};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_ESCAPE, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GetCursorPos, GetSystemMetrics, GetWindowRect,
    IDC_SIZENS, IDC_SIZEWE, IsIconic, IsWindow, IsZoomed, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE,
    MINMAXINFO, RegisterClassW, SM_CXMAXTRACK, SM_CXMINTRACK, SM_CYMAXTRACK, SM_CYMINTRACK,
    SM_SWAPBUTTON, SMTO_ABORTIFHUNG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
    SWP_NOZORDER, SWP_SHOWWINDOW, SendMessageTimeoutW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowPos, WM_CANCELMODE, WM_GETMINMAXINFO, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_NCDESTROY, WNDCLASSW, WNDPROC, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{Error, PCWSTR, Result, w};

use crate::adblocker::QtVisibleFrame;
use crate::win32::{
    OverlayZOrder, PhysicalCoordinates, is_hung_app_window, is_window_cloaked, is_window_visible,
    overlay_z_order,
};

#[derive(Clone, Copy, Debug)]
pub enum ResizeEdge {
    Top,
    Bottom,
    Left,
    Right,
}

impl ResizeEdge {
    fn window_class(self) -> (PCWSTR, WNDPROC) {
        match self {
            Self::Top => (w!("CleanKakao.Qt6.TopResize"), Some(top_grip_proc)),
            Self::Bottom => (w!("CleanKakao.Qt6.BottomResize"), Some(bottom_grip_proc)),
            Self::Left => (w!("CleanKakao.Qt6.LeftResize"), Some(left_grip_proc)),
            Self::Right => (w!("CleanKakao.Qt6.RightResize"), Some(right_grip_proc)),
        }
    }

    fn cursor(self) -> PCWSTR {
        match self {
            Self::Top | Self::Bottom => IDC_SIZENS,
            Self::Left | Self::Right => IDC_SIZEWE,
        }
    }

    fn resized_bounds(self, bounds: RECT, dx: i32, dy: i32, limits: MINMAXINFO) -> RECT {
        let width = bounds.right - bounds.left;
        let height = bounds.bottom - bounds.top;
        let fit_width = |requested: i32| {
            requested.clamp(
                limits.ptMinTrackSize.x.min(width),
                limits.ptMaxTrackSize.x.max(width),
            )
        };
        let fit_height = |requested: i32| {
            requested.clamp(
                limits.ptMinTrackSize.y.min(height),
                limits.ptMaxTrackSize.y.max(height),
            )
        };
        match self {
            Self::Top => RECT {
                top: bounds.bottom - fit_height(height - dy),
                ..bounds
            },
            Self::Bottom => RECT {
                bottom: bounds.top + fit_height(height + dy),
                ..bounds
            },
            Self::Left => RECT {
                left: bounds.right - fit_width(width - dx),
                ..bounds
            },
            Self::Right => RECT {
                right: bounds.left + fit_width(width + dx),
                ..bounds
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
struct ResizeTarget {
    owner: HWND,
    hit_area: RECT,
}

impl ResizeTarget {
    fn from_frame(frame: QtVisibleFrame, edge: ResizeEdge) -> Self {
        let inset = frame.corner_diameter / 2;
        let inside = ((2 * frame.dpi + 48) / 96) as i32;
        let outside = ((4 * frame.dpi + 48) / 96) as i32;
        let RECT {
            left,
            top,
            right,
            bottom,
        } = frame.bounds;
        let hit_area = match edge {
            ResizeEdge::Top => RECT {
                left: left + inset,
                top: top - outside,
                right: right - inset,
                bottom: top + inside,
            },
            ResizeEdge::Bottom => RECT {
                left: left + inset,
                top: bottom - inside,
                right: right - inset,
                bottom: bottom + outside,
            },
            ResizeEdge::Left => RECT {
                left: left - outside,
                top: top + inset,
                right: left + inside,
                bottom: bottom - inset,
            },
            ResizeEdge::Right => RECT {
                left: right - inside,
                top: top + inset,
                right: right + outside,
                bottom: bottom - inset,
            },
        };
        Self {
            owner: frame.owner,
            hit_area,
        }
    }
}

pub struct ResizeGrip {
    instance: HINSTANCE,
    edge: ResizeEdge,
    window: Option<(HWND, ResizeTarget)>,
}

impl ResizeGrip {
    pub fn new(edge: ResizeEdge) -> Result<Self> {
        // SAFETY: We use the module for this executable and shared system resources.
        let (module, cursor, background) = unsafe {
            (
                GetModuleHandleW(PCWSTR::null())?,
                LoadCursorW(None, edge.cursor())?,
                GetSysColorBrush(COLOR_WINDOW),
            )
        };
        let instance = HINSTANCE(module.0);
        let (name, procedure) = edge.window_class();
        let class = WNDCLASSW {
            lpfnWndProc: procedure,
            hInstance: instance,
            hCursor: cursor,
            hbrBackground: background,
            lpszClassName: name,
            ..Default::default()
        };
        // SAFETY: The class and its static name and callback are valid for registration.
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(Error::from_thread());
        }
        Ok(Self {
            instance,
            edge,
            window: None,
        })
    }

    pub fn hwnd(&self) -> Option<HWND> {
        self.window.map(|(hwnd, _)| hwnd)
    }

    pub fn sync(&mut self, frame: Option<QtVisibleFrame>, own_overlays: &[HWND]) {
        let Some(target) = frame
            .filter(|frame| frame.can_resize)
            .map(|frame| ResizeTarget::from_frame(frame, self.edge))
        else {
            self.clear();
            return;
        };
        // The popup and its bounds use physical pixels on any monitor.
        let Some(_coordinates) = PhysicalCoordinates::enter() else {
            self.clear();
            return;
        };
        let (hwnd, target_changed) = if let Some((hwnd, old)) = self.window
            // SAFETY: IsWindow only checks whether our stored popup still exists.
            && old.owner == target.owner && unsafe { IsWindow(Some(hwnd)) }.as_bool()
        {
            (hwnd, old != target)
        } else {
            self.clear();
            let Ok(hwnd) = self.create() else {
                return;
            };
            self.window = Some((hwnd, target));
            set_edge_owner(self.edge, Some(target.owner));
            (hwnd, true)
        };

        let z_order = overlay_z_order(hwnd, target.owner, own_overlays);
        if !target_changed && z_order == OverlayZOrder::AlreadyAligned {
            return;
        }

        let bounds = target.hit_area;
        let (band_change, insert_after, mut flags) = match z_order {
            OverlayZOrder::AlreadyAligned => (None, None, SWP_NOZORDER),
            OverlayZOrder::InsertAfter { band_change, after } => {
                (band_change, Some(after), Default::default())
            }
        };
        if let Some(band) = band_change {
            // SAFETY: Promote or demote our unowned popup's topmost band before inserting after a sibling.
            let _ = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(band),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                )
            };
        }
        flags |= SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
        // SAFETY: The unowned popup belongs to this GUI thread, and `bounds` are in physical screen pixels.
        let placed = unsafe {
            SetWindowPos(
                hwnd,
                insert_after,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                flags,
            )
        };
        if placed.is_ok() {
            self.window = Some((hwnd, target));
            set_edge_owner(self.edge, Some(target.owner));
        } else {
            self.clear();
        }
    }

    fn create(&self) -> Result<HWND> {
        // SAFETY: Unowned popup on the tray thread avoids cross-process GW_OWNER coupling
        // that can deadlock KakaoTalk's UI thread during show/hide/restore transitions.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                self.edge.window_class().0,
                PCWSTR::null(),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(self.instance),
                None,
            )
        }?;
        // SAFETY: `hwnd` is our new layered popup. Alpha 1 keeps its mouse hit area active.
        if let Err(error) = unsafe { SetLayeredWindowAttributes(hwnd, COLORREF(0), 1, LWA_ALPHA) } {
            // SAFETY: Creation and destruction happen on the same GUI thread.
            let _ = unsafe { DestroyWindow(hwnd) };
            return Err(error);
        }
        Ok(hwnd)
    }

    fn clear(&mut self) {
        set_edge_owner(self.edge, None);
        if let Some((hwnd, _)) = self.window.take() {
            // SAFETY: This GUI thread owns the unowned popup.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }
}

impl Drop for ResizeGrip {
    fn drop(&mut self) {
        self.clear();
    }
}

unsafe extern "system" fn top_grip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    grip_proc(hwnd, msg, wp, lp, ResizeEdge::Top)
}

unsafe extern "system" fn bottom_grip_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    grip_proc(hwnd, msg, wp, lp, ResizeEdge::Bottom)
}

unsafe extern "system" fn left_grip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    grip_proc(hwnd, msg, wp, lp, ResizeEdge::Left)
}

unsafe extern "system" fn right_grip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    grip_proc(hwnd, msg, wp, lp, ResizeEdge::Right)
}

#[derive(Clone, Copy)]
struct ResizeDrag {
    grip: HWND,
    owner: HWND,
    edge: ResizeEdge,
    start: POINT,
    bounds: RECT,
    limits: MINMAXINFO,
    mouse_button: u16,
}

thread_local! {
    static DRAG: Cell<Option<ResizeDrag>> = const { Cell::new(None) };
    static EDGE_OWNERS: [Cell<Option<HWND>>; 4] = const { [Cell::new(None), Cell::new(None), Cell::new(None), Cell::new(None)] };
}

fn edge_index(edge: ResizeEdge) -> usize {
    match edge {
        ResizeEdge::Top => 0,
        ResizeEdge::Bottom => 1,
        ResizeEdge::Left => 2,
        ResizeEdge::Right => 3,
    }
}

fn set_edge_owner(edge: ResizeEdge, owner: Option<HWND>) {
    EDGE_OWNERS.with(|owners| owners[edge_index(edge)].set(owner));
}

fn edge_owner(edge: ResizeEdge) -> Option<HWND> {
    EDGE_OWNERS.with(|owners| owners[edge_index(edge)].get())
}

fn begin_drag(grip: HWND, edge: ResizeEdge) -> Option<ResizeDrag> {
    let _coordinates = PhysicalCoordinates::enter()?;
    let owner = edge_owner(edge)?;
    let mut start = POINT::default();
    let mut bounds = RECT::default();
    // SAFETY: Verify the tracked Qt main window is still live, visible, normal, and responsive.
    unsafe {
        if !IsWindow(Some(owner)).as_bool()
            || !is_window_visible(owner)
            || IsIconic(owner).as_bool()
            || IsZoomed(owner).as_bool()
            || is_window_cloaked(owner)
            || is_hung_app_window(owner)
        {
            return None;
        }
        GetCursorPos(&mut start).ok()?;
        GetWindowRect(owner, &mut bounds).ok()?;
        let dpi = GetDpiForWindow(owner);
        if dpi == 0 {
            return None;
        }
        let mut limits = MINMAXINFO {
            ptMinTrackSize: POINT {
                x: GetSystemMetricsForDpi(SM_CXMINTRACK, dpi),
                y: GetSystemMetricsForDpi(SM_CYMINTRACK, dpi),
            },
            ptMaxTrackSize: POINT {
                x: GetSystemMetricsForDpi(SM_CXMAXTRACK, dpi),
                y: GetSystemMetricsForDpi(SM_CYMAXTRACK, dpi),
            },
            ..Default::default()
        };
        SendMessageTimeoutW(
            owner,
            WM_GETMINMAXINFO,
            WPARAM(0),
            LPARAM((&mut limits as *mut MINMAXINFO) as isize),
            SMTO_ABORTIFHUNG,
            150,
            None,
        );
        let mouse_button = if GetSystemMetrics(SM_SWAPBUTTON) == 0 {
            VK_LBUTTON
        } else {
            VK_RBUTTON
        };
        let _ = SetForegroundWindow(owner);
        Some(ResizeDrag {
            grip,
            owner,
            edge,
            start,
            bounds,
            limits,
            mouse_button: mouse_button.0,
        })
    }
}

pub fn drag_active() -> bool {
    DRAG.get().is_some()
}

pub fn drag_target() -> Option<(HWND, RECT)> {
    let drag = DRAG.get()?;
    let _coordinates = PhysicalCoordinates::enter()?;
    let mut cursor = POINT::default();
    // SAFETY: These queries read input state and write a live stack POINT.
    unsafe {
        if GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0 {
            DRAG.set(None);
            return Some((drag.owner, drag.bounds));
        }
        if GetAsyncKeyState(i32::from(drag.mouse_button)) >= 0 {
            DRAG.set(None);
            return None;
        }
        GetCursorPos(&mut cursor).ok()?;
    }
    Some((
        drag.owner,
        drag.edge.resized_bounds(
            drag.bounds,
            cursor.x - drag.start.x,
            cursor.y - drag.start.y,
            drag.limits,
        ),
    ))
}

fn grip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, edge: ResizeEdge) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            DRAG.set(begin_drag(hwnd, edge));
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_CANCELMODE | WM_NCDESTROY => {
            if DRAG.get().is_some_and(|drag| drag.grip == hwnd) {
                DRAG.set(None);
            }
            // SAFETY: Pass window teardown and cancellation to the default procedure.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        // SAFETY: Forward the original parameters of messages handled by the default procedure.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dragging_an_edge_keeps_the_opposite_edge_fixed() {
        let frame = RECT {
            left: 100,
            top: 100,
            right: 600,
            bottom: 750,
        };
        let limits = MINMAXINFO {
            ptMinTrackSize: POINT { x: 416, y: 516 },
            ptMaxTrackSize: POINT { x: 2000, y: 2000 },
            ..Default::default()
        };
        assert_eq!(
            ResizeEdge::Top.resized_bounds(frame, 0, 200, limits),
            RECT { top: 234, ..frame }
        );
        assert_eq!(
            ResizeEdge::Bottom.resized_bounds(frame, 0, 32, limits),
            RECT {
                bottom: 782,
                ..frame
            }
        );
        assert_eq!(
            ResizeEdge::Left.resized_bounds(frame, 120, 0, limits),
            RECT { left: 184, ..frame }
        );
        assert_eq!(ResizeEdge::Right.resized_bounds(frame, 0, 0, limits), frame);
    }
}
