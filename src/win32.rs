use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GUI_INMENUMODE, GUI_INMOVESIZE, GUI_POPUPMENUMODE, GUITHREADINFO, GW_HWNDPREV, GWL_EXSTYLE,
    GetClassNameW, GetGUIThreadInfo, GetWindow, GetWindowLongW, GetWindowTextW,
    GetWindowThreadProcessId, HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IsHungAppWindow,
    IsWindowVisible, WS_EX_TOPMOST,
};

pub struct PhysicalCoordinates(DPI_AWARENESS_CONTEXT);

impl PhysicalCoordinates {
    pub fn enter() -> Option<Self> {
        // SAFETY: Switch only this thread using a documented DPI context.
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        (!previous.0.is_null()).then(|| Self(previous))
    }
}

impl Drop for PhysicalCoordinates {
    fn drop(&mut self) {
        // SAFETY: This is the context returned for the current thread on entry.
        let _ = unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

pub fn class_name_wide<'a>(hwnd: HWND, buf: &'a mut [u16; 256]) -> &'a [u16] {
    // SAFETY: `buf` is a live stack array; GetClassNameW writes at most
    // buf.len() - 1 UTF-16 code units.
    let len = unsafe { GetClassNameW(hwnd, buf) } as usize;
    &buf[..len.min(buf.len())]
}

pub fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let wide = class_name_wide(hwnd, &mut buf);
    if wide.is_empty() {
        return String::new();
    }
    String::from_utf16_lossy(wide)
}

pub fn window_text_wide<'a>(hwnd: HWND, buf: &'a mut [u16; 512]) -> &'a [u16] {
    // SAFETY: `buf` is a live stack array; GetWindowTextW writes at most
    // buf.len() - 1 UTF-16 code units.
    let len = unsafe { GetWindowTextW(hwnd, buf) } as usize;
    &buf[..len.min(buf.len())]
}

pub fn window_text(hwnd: HWND) -> String {
    let mut buf = [0u16; 512];
    let wide = window_text_wide(hwnd, &mut buf);
    if wide.is_empty() {
        return String::new();
    }
    String::from_utf16_lossy(wide)
}

pub fn wide_eq_ascii(wide: &[u16], ascii: &str) -> bool {
    let bytes = ascii.as_bytes();
    wide.len() == bytes.len()
        && wide
            .iter()
            .zip(bytes.iter())
            .all(|(&w, &b)| w == u16::from(b))
}

pub fn wide_starts_with_ascii(wide: &[u16], prefix: &str) -> bool {
    let bytes = prefix.as_bytes();
    wide.len() >= bytes.len()
        && wide
            .iter()
            .zip(bytes.iter())
            .all(|(&w, &b)| w == u16::from(b))
}

pub fn is_window_visible(hwnd: HWND) -> bool {
    // SAFETY: IsWindowVisible accepts any HWND value.
    unsafe { IsWindowVisible(hwnd) }.as_bool()
}

pub fn is_hung_app_window(hwnd: HWND) -> bool {
    // SAFETY: IsHungAppWindow inspects kernel hung state without sending messages.
    unsafe { IsHungAppWindow(hwnd) }.as_bool()
}

pub fn is_window_cloaked(hwnd: HWND) -> bool {
    let mut cloaked: u32 = 0;
    // SAFETY: DWM writes a 32-bit cloak reason mask into `cloaked`.
    unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    }
    .is_ok()
        && cloaked != 0
}

pub fn is_in_modal_loop(hwnd: HWND) -> bool {
    // SAFETY: Reading the owning thread id does not send messages.
    let thread_id = unsafe { GetWindowThreadProcessId(hwnd, None) };
    if thread_id == 0 {
        return false;
    }
    let mut info = GUITHREADINFO {
        cbSize: size_of::<GUITHREADINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: GetGUIThreadInfo reads kernel thread GUI flags without blocking on the target.
    if unsafe { GetGUIThreadInfo(thread_id, &mut info) }.is_err() {
        return false;
    }
    let modal_mask = GUI_INMOVESIZE.0 | GUI_INMENUMODE.0 | GUI_POPUPMENUMODE.0;
    info.flags.0 & modal_mask != 0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayZOrder {
    AlreadyAligned,
    InsertAfter {
        band_change: Option<HWND>,
        after: HWND,
    },
}

/// Computes where an unowned overlay window should be placed in Z-order so it
/// sits directly above `owner` without covering windows above `owner`, avoiding
/// cross-process `GW_OWNER` coupling.
pub fn overlay_z_order(overlay: HWND, owner: HWND, own_overlays: &[HWND]) -> OverlayZOrder {
    let is_topmost = |hwnd: HWND| {
        // SAFETY: Reading extended style is a non-blocking window attribute query.
        (unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32) & WS_EX_TOPMOST.0 != 0
    };
    let owner_topmost = is_topmost(owner);
    let overlay_topmost = is_topmost(overlay);
    let band_change = if owner_topmost && !overlay_topmost {
        Some(HWND_TOPMOST)
    } else if !owner_topmost && overlay_topmost {
        Some(HWND_NOTOPMOST)
    } else {
        None
    };
    let top_of_band = if owner_topmost {
        HWND_TOPMOST
    } else if overlay_topmost {
        HWND_NOTOPMOST
    } else {
        HWND_TOP
    };

    let mut cur = owner;
    for _ in 0..64 {
        // SAFETY: Walking sibling Z-order links via GW_HWNDPREV does not send messages.
        let Ok(prev) = (unsafe { GetWindow(cur, GW_HWNDPREV) }) else {
            return OverlayZOrder::InsertAfter {
                band_change: None,
                after: top_of_band,
            };
        };
        if prev.is_invalid() || prev == cur {
            break;
        }
        if prev == overlay {
            if band_change.is_none() {
                return OverlayZOrder::AlreadyAligned;
            }
            cur = prev;
            continue;
        }
        if own_overlays.contains(&prev) || !is_window_visible(prev) {
            cur = prev;
            continue;
        }
        let prev_topmost = is_topmost(prev);
        if !owner_topmost && prev_topmost {
            return OverlayZOrder::InsertAfter {
                band_change: None,
                after: top_of_band,
            };
        }
        return OverlayZOrder::InsertAfter {
            band_change,
            after: prev,
        };
    }

    OverlayZOrder::InsertAfter {
        band_change: None,
        after: top_of_band,
    }
}

pub fn is_qt6_window_class_wide(class: &[u16]) -> bool {
    const PREFIX: &[u8] = b"Qt6";
    const SUFFIX: &[u8] = b"QWindowIcon";
    if class.len() < PREFIX.len() + SUFFIX.len() {
        return false;
    }
    let (head, rest) = class.split_at(PREFIX.len());
    let (mid, tail) = rest.split_at(rest.len() - SUFFIX.len());
    head.iter().zip(PREFIX).all(|(&w, &b)| w == u16::from(b))
        && tail.iter().zip(SUFFIX).all(|(&w, &b)| w == u16::from(b))
        && mid.iter().all(|&w| (u16::from(b'0')..=u16::from(b'9')).contains(&w))
}

pub fn is_qt6_window_class(class: &str) -> bool {
    class
        .strip_prefix("Qt6")
        .and_then(|suffix| suffix.strip_suffix("QWindowIcon"))
        .is_some_and(|version| version.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn wide_ascii_helpers_match_expected_strings() {
        assert!(wide_eq_ascii(&to_wide("EVA_Window"), "EVA_Window"));
        assert!(!wide_eq_ascii(&to_wide("EVA_Window_Dblclk"), "EVA_Window"));
        assert!(wide_starts_with_ascii(&to_wide("Chrome_WidgetWin_0"), "Chrome_WidgetWin"));
        assert!(!wide_starts_with_ascii(&to_wide("EVA_Window"), "Chrome_"));
        assert!(is_qt6_window_class_wide(&to_wide("Qt672QWindowIcon")));
        assert!(is_qt6_window_class_wide(&to_wide("Qt6QWindowIcon")));
        assert!(!is_qt6_window_class_wide(&to_wide("Qt572QWindowIcon")));
        assert!(!is_qt6_window_class_wide(&to_wide("Qt6xQWindowIcon")));
    }
}
