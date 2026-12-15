use log::debug;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{COLOR_WINDOW, GetSysColorBrush};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_OWNER, GetCursorPos, GetWindow, IDC_SIZENS,
    IsWindow, IsZoomed, LWA_ALPHA, LoadCursorW, MA_NOACTIVATE, PostMessageW, RegisterClassW,
    SC_SIZE, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOZORDER, SWP_SHOWWINDOW, SetForegroundWindow,
    SetLayeredWindowAttributes, SetWindowPos, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_SYSCOMMAND,
    WMSZ_BOTTOM, WMSZ_TOP, WNDCLASSW, WNDPROC, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_POPUP,
};
use windows::core::{Error, PCWSTR, Result, w};

use crate::adblocker::QtVisibleFrame;
use crate::win32::PhysicalCoordinates;

#[derive(Clone, Copy, Debug)]
pub enum ResizeEdge {
    Top,
    Bottom,
}

impl ResizeEdge {
    fn window_class(self) -> (PCWSTR, WNDPROC) {
        match self {
            Self::Top => (w!("CleanKakao.Qt6.TopResize"), Some(top_grip_proc)),
            Self::Bottom => (w!("CleanKakao.Qt6.BottomResize"), Some(bottom_grip_proc)),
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
        let (top, bottom) = match edge {
            ResizeEdge::Top => (frame.bounds.top - outside, frame.bounds.top + inside),
            ResizeEdge::Bottom => (frame.bounds.bottom - inside, frame.bounds.bottom + outside),
        };
        Self {
            owner: frame.owner,
            hit_area: RECT {
                left: frame.bounds.left + inset,
                top,
                right: frame.bounds.right - inset,
                bottom,
            },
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
                LoadCursorW(None, IDC_SIZENS)?,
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

    pub fn sync(&mut self, frame: Option<QtVisibleFrame>) {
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
        let hwnd = if let Some((hwnd, old)) = self.window
            // SAFETY: IsWindow only checks whether our stored popup still exists.
            && old.owner == target.owner && unsafe { IsWindow(Some(hwnd)) }.as_bool()
        {
            if old == target {
                return;
            }
            hwnd
        } else {
            self.clear();
            let Ok(hwnd) = self.create(target.owner) else {
                return;
            };
            self.window = Some((hwnd, target));
            hwnd
        };

        let bounds = target.hit_area;
        // SAFETY: The popup belongs to this GUI thread, and `bounds` are in physical screen pixels.
        let placed = unsafe {
            SetWindowPos(
                hwnd,
                None,
                bounds.left,
                bounds.top,
                bounds.right - bounds.left,
                bounds.bottom - bounds.top,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_NOOWNERZORDER | SWP_SHOWWINDOW,
            )
        };
        if placed.is_ok() {
            self.window = Some((hwnd, target));
        } else {
            self.clear();
        }
    }

    fn create(&self, owner: HWND) -> Result<HWND> {
        // SAFETY: The class is registered, and `owner` is the verified KakaoTalk main window.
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
                Some(owner),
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
        if let Some((hwnd, _)) = self.window.take() {
            // SAFETY: This GUI thread owns the popup. Its owner may already have closed it.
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
    grip_proc(hwnd, msg, wp, lp, WMSZ_TOP)
}

unsafe extern "system" fn bottom_grip_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
) -> LRESULT {
    grip_proc(hwnd, msg, wp, lp, WMSZ_BOTTOM)
}

fn grip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, edge: u32) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN => {
            // SAFETY: The popup's owner was assigned at creation. The cursor slot is writable.
            unsafe {
                if let Ok(owner) = GetWindow(hwnd, GW_OWNER)
                    && !IsZoomed(owner).as_bool()
                {
                    let mut cursor = POINT::default();
                    if GetCursorPos(&mut cursor).is_ok() {
                        let position =
                            u32::from(cursor.x as u16) | (u32::from(cursor.y as u16) << 16);
                        let _ = SetForegroundWindow(owner);
                        // Start the native modal resize loop after the popup returns from this click.
                        if let Err(error) = PostMessageW(
                            Some(owner),
                            WM_SYSCOMMAND,
                            WPARAM((SC_SIZE | edge) as usize),
                            LPARAM(position as isize),
                        ) {
                            debug!("could not start KakaoTalk resize: {error}");
                        }
                    }
                }
            }
            LRESULT(0)
        }
        // SAFETY: Forward the original parameters of messages handled by the default procedure.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
