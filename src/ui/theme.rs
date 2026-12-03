use std::mem::size_of;
use std::ptr::null_mut;

use windows_sys::Win32::Foundation::{COLORREF, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
use windows_sys::Win32::UI::Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW};
use windows_sys::Win32::UI::WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST};

use super::wide;

const fn color(hex: u32) -> COLORREF {
    ((hex & 0xff0000) >> 16) | (hex & 0x00ff00) | ((hex & 0x0000ff) << 16)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Palette {
    pub surface: COLORREF,
    pub panel: COLORREF,
    pub field: COLORREF,
    pub line: COLORREF,
    pub text: COLORREF,
    pub muted: COLORREF,
    pub accent: COLORREF,
    pub on_accent: COLORREF,
    pub selected: COLORREF,
    pub danger: COLORREF,
    pub video: COLORREF,
    pub video_text: COLORREF,
    pub crop: COLORREF,
}

const DARK: Palette = Palette {
    surface: color(0x181c26),
    panel: color(0x202635),
    field: color(0x171c27),
    line: color(0x3a455a),
    text: color(0xeff2fa),
    muted: color(0xacbad0),
    accent: color(0xabbcff),
    on_accent: color(0x192651),
    selected: color(0x303e6b),
    danger: color(0xffb2b6),
    video: color(0x10131c),
    video_text: color(0xeef2fa),
    crop: color(0xbecbff),
};

const LIGHT: Palette = Palette {
    surface: color(0xf5f7fc),
    panel: color(0xffffff),
    field: color(0xf0f3f9),
    line: color(0xc5cfdf),
    text: color(0x1b253b),
    muted: color(0x4e5e77),
    accent: color(0x3254ba),
    on_accent: color(0xffffff),
    selected: color(0xdce5ff),
    danger: color(0xa22d39),
    ..DARK
};

impl Palette {
    unsafe fn system() -> Self {
        let mut contrast = HIGHCONTRASTW {
            cbSize: size_of::<HIGHCONTRASTW>() as u32,
            ..HIGHCONTRASTW::default()
        };
        if SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            contrast.cbSize,
            (&mut contrast as *mut HIGHCONTRASTW).cast(),
            0,
        ) != 0
            && contrast.dwFlags & HCF_HIGHCONTRASTON != 0
        {
            let background = GetSysColor(COLOR_WINDOW);
            let text = GetSysColor(COLOR_WINDOWTEXT);
            return Self {
                surface: background,
                panel: background,
                field: background,
                line: text,
                text,
                muted: text,
                accent: GetSysColor(COLOR_HIGHLIGHT),
                on_accent: GetSysColor(COLOR_HIGHLIGHTTEXT),
                selected: background,
                danger: text,
                video: background,
                video_text: text,
                crop: GetSysColor(COLOR_HIGHLIGHT),
            };
        }
        let mut light = 1u32;
        let mut bytes = size_of::<u32>() as u32;
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize").as_ptr(),
            wide("AppsUseLightTheme").as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&mut light as *mut u32).cast(),
            &mut bytes,
        );
        if light == 0 {
            DARK
        } else {
            LIGHT
        }
    }
}

pub(super) struct Theme {
    pub dpi: i32,
    pub body: HFONT,
    pub note: HFONT,
    pub label: HFONT,
    pub heading: HFONT,
    pub brand: HFONT,
    pub colors: Palette,
    pub surface: HBRUSH,
    pub field: HBRUSH,
    pub panel: HBRUSH,
    pub video: HBRUSH,
}

impl Theme {
    pub unsafe fn new(dpi: i32) -> Self {
        let font = |size: i32, weight| {
            CreateFontW(
                -size * dpi / 96,
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                DEFAULT_PITCH as u32,
                wide("Segoe UI").as_ptr(),
            )
        };
        let colors = Palette::system();
        Self {
            dpi,
            body: font(15, 400),
            note: font(13, 400),
            label: font(13, 600),
            heading: font(19, 650),
            brand: font(25, 700),
            colors,
            surface: CreateSolidBrush(colors.surface),
            field: CreateSolidBrush(colors.field),
            panel: CreateSolidBrush(colors.panel),
            video: CreateSolidBrush(colors.video),
        }
    }

    pub unsafe fn refresh(&mut self) -> bool {
        let colors = Palette::system();
        if colors == self.colors {
            return false;
        }
        self.colors = colors;
        for (brush, value) in [
            (&mut self.surface, colors.surface),
            (&mut self.field, colors.field),
            (&mut self.panel, colors.panel),
            (&mut self.video, colors.video),
        ] {
            DeleteObject(*brush);
            *brush = CreateSolidBrush(value);
        }
        true
    }

    pub fn px(&self, value: i32) -> i32 {
        (value * self.dpi + 48) / 96
    }

    pub fn dip(&self, pixels: i32) -> i32 {
        (pixels * 96 + self.dpi / 2) / self.dpi
    }

    pub fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
        RECT {
            left: self.px(x),
            top: self.px(y),
            right: self.px(x + w),
            bottom: self.px(y + h),
        }
    }
}

impl Drop for Theme {
    fn drop(&mut self) {
        unsafe {
            for object in [
                self.body,
                self.note,
                self.label,
                self.heading,
                self.brand,
                self.surface,
                self.field,
                self.panel,
                self.video,
            ] {
                DeleteObject(object);
            }
        }
    }
}

pub(super) unsafe fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    let brush = CreateSolidBrush(color);
    FillRect(dc, rect, brush);
    DeleteObject(brush);
}

pub(super) unsafe fn rounded(dc: HDC, rect: RECT, radius: i32, body: COLORREF, border: COLORREF) {
    let brush = CreateSolidBrush(body);
    let pen = CreatePen(PS_SOLID, 1, border);
    let old_brush = SelectObject(dc, brush);
    let old_pen = SelectObject(dc, pen);
    RoundRect(
        dc,
        rect.left,
        rect.top,
        rect.right,
        rect.bottom,
        radius,
        radius,
    );
    SelectObject(dc, old_brush);
    SelectObject(dc, old_pen);
    DeleteObject(brush);
    DeleteObject(pen);
}

pub(super) unsafe fn draw(
    dc: HDC,
    value: &str,
    font: HFONT,
    color: COLORREF,
    mut area: RECT,
    flags: u32,
) {
    let text = wide(value);
    let old = SelectObject(dc, font);
    SetTextColor(dc, color);
    SetBkMode(dc, TRANSPARENT as i32);
    DrawTextW(dc, text.as_ptr(), -1, &mut area, flags | DT_NOPREFIX);
    SelectObject(dc, old);
}
