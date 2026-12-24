use std::ptr::null_mut;

use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, SIZE, WPARAM};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
    CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT, IsWindow, RegisterClassW,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SetWindowPos, ULW_ALPHA, UpdateLayeredWindow, WM_NCHITTEST, WNDCLASSW, WS_EX_LAYERED,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Error, PCWSTR, Result, w};

use crate::adblocker::QtVisibleFrame;
use crate::win32::{OverlayZOrder, PhysicalCoordinates, overlay_z_order};

const OUTLINE_CLASS: PCWSTR = w!("CleanKakao.Qt6.Outline");

pub struct WindowOutline {
    instance: HINSTANCE,
    window: Option<(HWND, QtVisibleFrame)>,
}

impl WindowOutline {
    pub fn new() -> Result<Self> {
        // SAFETY: A null module name returns the handle of this executable.
        let instance = HINSTANCE(unsafe { GetModuleHandleW(PCWSTR::null()) }?.0);
        let class = WNDCLASSW {
            lpfnWndProc: Some(outline_proc),
            hInstance: instance,
            lpszClassName: OUTLINE_CLASS,
            ..Default::default()
        };
        // SAFETY: The class name and callback are static and the class data is live.
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(Error::from_thread());
        }
        Ok(Self {
            instance,
            window: None,
        })
    }

    pub fn hwnd(&self) -> Option<HWND> {
        self.window.map(|(hwnd, _)| hwnd)
    }

    pub fn sync(&mut self, frame: Option<QtVisibleFrame>, own_overlays: &[HWND]) {
        let Some(frame) = frame else {
            self.clear();
            return;
        };
        let Some(_coordinates) = PhysicalCoordinates::enter() else {
            self.clear();
            return;
        };
        let (hwnd, redraw, geometry_changed) = if let Some((hwnd, old)) = self.window
            // SAFETY: IsWindow only checks the lifetime of our stored popup.
            && old.owner == frame.owner && unsafe { IsWindow(Some(hwnd)) }.as_bool()
        {
            let geometry_changed = old.bounds != frame.bounds
                || old.corner_diameter != frame.corner_diameter
                || old.dpi != frame.dpi;
            (
                hwnd,
                dimensions(old) != dimensions(frame)
                    || old.corner_diameter != frame.corner_diameter
                    || old.dpi != frame.dpi,
                geometry_changed,
            )
        } else {
            self.clear();
            // SAFETY: Unowned popup on the tray thread avoids cross-process GW_OWNER coupling
            // that can deadlock KakaoTalk's UI thread during show/hide/restore transitions.
            let Ok(hwnd) = (unsafe {
                CreateWindowExW(
                    WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    OUTLINE_CLASS,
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
            }) else {
                return;
            };
            self.window = Some((hwnd, frame));
            (hwnd, true, true)
        };

        let z_order = overlay_z_order(hwnd, frame.owner, own_overlays);
        if !geometry_changed && z_order == OverlayZOrder::AlreadyAligned {
            return;
        }

        let padding = ((8 * frame.dpi + 48) / 96).max(1) as i32;
        let origin = POINT {
            x: frame.bounds.left - padding,
            y: frame.bounds.top - padding,
        };
        if redraw && !render_outline(hwnd, frame, origin, padding) {
            self.clear();
            return;
        }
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
        flags |= SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_SHOWWINDOW;
        // SAFETY: Move and show only our unowned popup without taking focus.
        let positioned =
            unsafe { SetWindowPos(hwnd, insert_after, origin.x, origin.y, 0, 0, flags) };
        if positioned.is_ok() {
            self.window = Some((hwnd, frame));
        } else {
            self.clear();
        }
    }

    fn clear(&mut self) {
        if let Some((hwnd, _)) = self.window.take() {
            // SAFETY: The popup is owned by this tray thread and may already have closed with its owner.
            let _ = unsafe { DestroyWindow(hwnd) };
        }
    }
}

impl Drop for WindowOutline {
    fn drop(&mut self) {
        self.clear();
    }
}

fn dimensions(frame: QtVisibleFrame) -> (i32, i32) {
    (
        frame.bounds.right - frame.bounds.left,
        frame.bounds.bottom - frame.bounds.top,
    )
}

fn render_outline(hwnd: HWND, frame: QtVisibleFrame, origin: POINT, padding: i32) -> bool {
    let (width, height) = dimensions(frame);
    let size = SIZE {
        cx: width + 2 * padding,
        cy: height + 2 * padding,
    };
    let Some(count) = (size.cx as usize).checked_mul(size.cy as usize) else {
        return false;
    };
    if width <= 0 || height <= 0 || count > isize::MAX as usize / size_of::<u32>() {
        return false;
    }
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size.cx,
            biHeight: -size.cy,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let blend = BLENDFUNCTION {
        BlendOp: AC_SRC_OVER as u8,
        SourceConstantAlpha: 255,
        AlphaFormat: AC_SRC_ALPHA as u8,
        ..Default::default()
    };
    // SAFETY: The bitmap has `count` 32-bit pixels and remains live while selected into this DC.
    // UpdateLayeredWindow copies the pixels before we deselect and free the GDI objects.
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return false;
        }
        let mut bits = null_mut();
        let rendered = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            .is_ok_and(|bitmap| {
                let previous = SelectObject(dc, bitmap.into());
                let drawn = if previous.is_invalid() {
                    false
                } else {
                    let drawn = if bits.is_null() {
                        false
                    } else {
                        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), count);
                        draw_outline(pixels, size.cx as usize, frame, padding as usize);
                        UpdateLayeredWindow(
                            hwnd,
                            None,
                            Some(&origin),
                            Some(&size),
                            Some(dc),
                            Some(&POINT::default()),
                            COLORREF(0),
                            Some(&blend),
                            ULW_ALPHA,
                        )
                        .is_ok()
                    };
                    let _ = SelectObject(dc, previous);
                    drawn
                };
                let _ = DeleteObject(bitmap.into());
                drawn
            });
        let _ = DeleteDC(dc);
        rendered
    }
}

fn draw_outline(pixels: &mut [u32], row_width: usize, frame: QtVisibleFrame, padding: usize) {
    pixels.fill(0);
    let height = pixels.len() / row_width;
    let half_width = row_width as f32 * 0.5 - padding as f32;
    let half_height = height as f32 * 0.5 - padding as f32;
    let radius = (frame.corner_diameter as f32 * 0.5)
        .min(half_width)
        .min(half_height);
    let band = padding + radius.ceil() as usize;
    let spread = padding as f32;
    let stroke_width = frame.dpi as f32 / 96.0;

    for (y, row) in pixels.chunks_exact_mut(row_width).enumerate() {
        let y_distance = (y as f32 + 0.5 - height as f32 * 0.5).abs() - (half_height - radius);
        let (left_end, right_start) = if y < band || y >= height.saturating_sub(band) {
            (row_width, row_width)
        } else {
            let side = band.min(row_width / 2);
            (side, row_width - side)
        };
        for x in (0..left_end).chain(right_start..row_width) {
            let x_distance =
                (x as f32 + 0.5 - row_width as f32 * 0.5).abs() - (half_width - radius);
            let distance = x_distance.max(0.0).hypot(y_distance.max(0.0))
                + x_distance.max(y_distance).min(0.0)
                - radius;
            if (0.0..spread).contains(&distance) {
                let stroke = (stroke_width + 0.5 - distance).clamp(0.0, 1.0);
                let shadow = 1.0 - distance / spread;
                let alpha =
                    (96.0 * stroke + 48.0 * shadow * shadow * (1.0 - stroke)).round() as u32;
                let tint = (112.0 * stroke * alpha as f32 / 255.0).round() as u32;
                row[x] = (alpha << 24) | (tint * 0x0001_0101);
            }
        }
    }
}

unsafe extern "system" fn outline_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCHITTEST {
        return LRESULT(HTTRANSPARENT as isize);
    }
    // SAFETY: Forward the original message parameters to the default procedure.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}
