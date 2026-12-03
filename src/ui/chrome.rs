use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_FOCUS, ODS_SELECTED};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::{focus_rect, hovered, place, rounded, update_caption, Controls, Theme};

pub(super) const MINIMIZE: usize = 123;
pub(super) const MAXIMIZE: usize = 124;
pub(super) const CLOSE: usize = 125;
pub(super) const HOME_HEADER: i32 = 66;
pub(super) const VIEW_HEADER: i32 = 48;
pub(super) const BAND: i32 = 144;
pub(super) const WINDOW_STYLE: u32 =
    WS_POPUP | WS_THICKFRAME | WS_MINIMIZEBOX | WS_MAXIMIZEBOX | WS_CLIPCHILDREN;

pub(super) struct Chrome {
    buttons: [HWND; 3],
}

impl Chrome {
    pub unsafe fn new(controls: &Controls<'_>) -> Self {
        Self {
            buttons: [
                controls.button("Згорнути вікно", MINIMIZE, RECT::default()),
                controls.button("Розгорнути вікно", MAXIMIZE, RECT::default()),
                controls.button("Закрити вікно", CLOSE, RECT::default()),
            ],
        }
    }

    pub unsafe fn layout(&self, window: HWND, theme: &Theme, width: i32, height: i32) {
        let top = (height - 30) / 2;
        for (index, button) in self.buttons.into_iter().enumerate() {
            place(
                button,
                theme.rect(width - BAND + index as i32 * 43, top, 38, 30),
            );
        }
        let label = if IsZoomed(window) != 0 {
            "Відновити розмір вікна"
        } else {
            "Розгорнути вікно"
        };
        update_caption(self.buttons[1], label);
    }
}

pub(super) const fn is_button(id: usize) -> bool {
    matches!(id, MINIMIZE | MAXIMIZE | CLOSE)
}

pub(super) unsafe fn command(window: HWND, id: usize) {
    let sys = match id {
        MINIMIZE => SC_MINIMIZE,
        MAXIMIZE if IsZoomed(window) != 0 => SC_RESTORE,
        MAXIMIZE => SC_MAXIMIZE,
        CLOSE => SC_CLOSE,
        _ => return,
    };
    PostMessageW(window, WM_SYSCOMMAND, sys as WPARAM, 0);
}

pub(super) unsafe fn appearance(window: HWND) {
    // Disable native frame painting even when Windows uses a customized theme.
    let disabled = DWMNCRP_DISABLED;
    DwmSetWindowAttribute(
        window,
        DWMWA_NCRENDERING_POLICY as u32,
        (&disabled as *const i32).cast(),
        std::mem::size_of_val(&disabled) as u32,
    );
    let rounded = 2i32;
    DwmSetWindowAttribute(window, 33, (&rounded as *const i32).cast(), 4);
}

pub(super) unsafe fn origin(owner: HWND, width: i32, height: i32) -> POINT {
    let monitor = if owner.is_null() {
        let mut point = POINT::default();
        GetCursorPos(&mut point);
        MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST)
    } else {
        MonitorFromWindow(owner, MONITOR_DEFAULTTONEAREST)
    };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        return POINT { x: 32, y: 32 };
    }
    let bounds = info.rcWork;
    let space_x = (bounds.right - bounds.left - width).max(0);
    let space_y = (bounds.bottom - bounds.top - height).max(0);
    POINT {
        x: bounds.left
            + if owner.is_null() {
                space_x / 2
            } else {
                (space_x - 32).max(0)
            },
        y: bounds.top
            + if owner.is_null() {
                space_y / 2
            } else {
                space_y.min(96)
            },
    }
}

pub(super) unsafe fn nonclient(
    window: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    header: i32,
) -> Option<LRESULT> {
    match msg {
        WM_NCCALCSIZE | WM_NCPAINT => Some(0),
        WM_NCACTIVATE => Some(1),
        WM_NCLBUTTONDBLCLK if w == HTCAPTION as WPARAM => {
            command(window, MAXIMIZE);
            Some(0)
        }
        WM_NCHITTEST => {
            let dpi = GetDpiForWindow(window).max(96) as i32;
            let px = |value| (dpi * value + 48) / 96;
            let mut bounds = RECT::default();
            if GetWindowRect(window, &mut bounds) == 0 {
                return None;
            }
            let x = i32::from(l as i16) - bounds.left;
            let y = i32::from((l >> 16) as i16) - bounds.top;
            let width = bounds.right - bounds.left;
            let height = bounds.bottom - bounds.top;
            if x < 0 || x >= width || y < 0 || y >= height {
                return Some(HTNOWHERE as LRESULT);
            }
            if IsZoomed(window) == 0 {
                let edge = px(6);
                let hit = match (x < edge, x >= width - edge, y < edge, y >= height - edge) {
                    (true, _, true, _) => HTTOPLEFT,
                    (_, true, true, _) => HTTOPRIGHT,
                    (true, _, _, true) => HTBOTTOMLEFT,
                    (_, true, _, true) => HTBOTTOMRIGHT,
                    (true, _, _, _) => HTLEFT,
                    (_, true, _, _) => HTRIGHT,
                    (_, _, true, _) => HTTOP,
                    (_, _, _, true) => HTBOTTOM,
                    _ => HTCLIENT,
                };
                if hit != HTCLIENT {
                    return Some(hit as LRESULT);
                }
            }
            Some(if y < px(header) && x < width - px(BAND) {
                HTCAPTION
            } else {
                HTCLIENT
            } as LRESULT)
        }
        _ => None,
    }
}

pub(super) unsafe fn work_area(window: HWND, limits: &mut MINMAXINFO) {
    let monitor = MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST);
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..MONITORINFO::default()
    };
    if GetMonitorInfoW(monitor, &mut info) != 0 {
        limits.ptMaxPosition = POINT {
            x: info.rcWork.left - info.rcMonitor.left,
            y: info.rcWork.top - info.rcMonitor.top,
        };
        limits.ptMaxSize = POINT {
            x: info.rcWork.right - info.rcWork.left,
            y: info.rcWork.bottom - info.rcWork.top,
        };
    }
}

pub(super) unsafe fn draw_button(item: &DRAWITEMSTRUCT, theme: &Theme) {
    let colors = &theme.colors;
    let id = item.CtlID as usize;
    let pointer = hovered(item.hwndItem);
    let pressed = item.itemState & ODS_SELECTED != 0;
    let dc = item.hDC;
    let rect = item.rcItem;
    FillRect(dc, &rect, theme.surface);
    if pointer || pressed {
        rounded(
            dc,
            rect,
            theme.px(12),
            colors.selected,
            if pressed { colors.accent } else { colors.line },
        );
    }
    let ink = if id == CLOSE && (pointer || pressed) {
        colors.danger
    } else {
        colors.text
    };
    let pen = CreatePen(PS_SOLID, theme.px(1), ink);
    let old_pen = SelectObject(dc, pen);
    let old_brush = SelectObject(dc, GetStockObject(NULL_BRUSH));
    let x = (rect.left + rect.right) / 2;
    let y = (rect.top + rect.bottom) / 2;
    let size = theme.px(5);
    let line = |x1, y1, x2, y2| {
        MoveToEx(dc, x1, y1, null_mut());
        LineTo(dc, x2, y2);
    };
    match id {
        MINIMIZE => line(x - size, y + theme.px(3), x + size + 1, y + theme.px(3)),
        MAXIMIZE if IsZoomed(GetParent(item.hwndItem)) != 0 => {
            let d = theme.px(2);
            Rectangle(dc, x - size, y - size + d, x + size - d + 1, y + size + 1);
            line(x - size + d, y - size, x + size + 1, y - size);
            line(x + size, y - size, x + size, y + size - d + 1);
        }
        MAXIMIZE => {
            Rectangle(dc, x - size, y - size, x + size + 1, y + size + 1);
        }
        CLOSE => {
            line(x - size, y - size, x + size + 1, y + size + 1);
            line(x - size, y + size, x + size + 1, y - size - 1);
        }
        _ => {}
    }
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    DeleteObject(pen);
    focus_rect(dc, rect, item.itemState & ODS_FOCUS != 0);
}
