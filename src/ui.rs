use std::cell::RefCell;
use std::ffi::c_void;
use std::mem;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::SystemServices::{SS_NOPREFIX, SS_RIGHT};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, ReleaseCapture, SetCapture, VK_ESCAPE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{crop, media, update, wire};

const HOME_CLASS: &[u8] = b"PaceCastHome\0";
const VIEW_CLASS: &[u8] = b"PaceCastViewer\0";
const W: i32 = 720;
const H: i32 = 516;
const FRAME: u32 = WM_APP + 1;
const VIEW_CLOSED: u32 = WM_APP + 2;
const TBM_GETPOS: u32 = WM_USER;
const SEND: usize = 101;
const MONITOR: usize = 102;
const RESOLUTION: usize = 103;
const SEND_AUDIO: usize = 104;
const WATCH: usize = 105;
const COPY: usize = 106;
const PIN: usize = 107;
const MUTE: usize = 108;
const CROP: usize = 109;
const RESET: usize = 110;
const FPS: usize = 111;
const BITRATE: usize = 112;
const SHAPE: usize = 113;
const SOURCE_MODE: usize = 114;

const BG: COLORREF = rgb(12, 17, 25);
const CARD: COLORREF = rgb(20, 28, 40);
const BUTTON: COLORREF = rgb(34, 46, 62);
const BUTTON_PRESS: COLORREF = rgb(53, 70, 90);
const TEXT: COLORREF = rgb(239, 243, 247);
const SUB: COLORREF = rgb(162, 177, 196);
const ACCENT: COLORREF = rgb(96, 231, 184);
const ACCENT_PRESS: COLORREF = rgb(73, 192, 150);
const BORDER: COLORREF = rgb(45, 60, 79);
const VIDEO_BG: COLORREF = rgb(6, 9, 14);

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

struct Theme {
    dpi: i32,
    body: HFONT,
    heading: HFONT,
    brand: HFONT,
    bg: HBRUSH,
    card: HBRUSH,
    video: HBRUSH,
}

impl Theme {
    unsafe fn new(dpi: i32) -> Self {
        let make_font = |size: i32, weight: i32| {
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
        Self {
            dpi,
            body: make_font(15, 400),
            heading: make_font(19, 650),
            brand: make_font(34, 700),
            bg: CreateSolidBrush(BG),
            card: CreateSolidBrush(CARD),
            video: CreateSolidBrush(VIDEO_BG),
        }
    }

    fn px(&self, value: i32) -> i32 {
        (value * self.dpi + 48) / 96
    }

    fn rect(&self, x: i32, y: i32, w: i32, h: i32) -> RECT {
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
                self.heading,
                self.brand,
                self.bg,
                self.card,
                self.video,
            ] {
                DeleteObject(object);
            }
        }
    }
}

struct App {
    hwnd: HWND,
    instance: HINSTANCE,
    theme: Theme,
    sources: Vec<media::Source>,
    destination: HWND,
    source_mode: HWND,
    monitor: HWND,
    resolution: HWND,
    fps: HWND,
    bitrate: HWND,
    share_audio: HWND,
    send: HWND,
    send_status: HWND,
    address: HWND,
    port: HWND,
    watch: HWND,
    copy: HWND,
    receive_status: HWND,
    updater: update::Updater,
    update_status: HWND,
    sender: Option<media::Session>,
    viewer: Option<Viewer>,
    last_opacity: u8,
    last_volume: u8,
    last_pinned: bool,
}

struct Viewer {
    hwnd: HWND,
    pin: HWND,
    mute: HWND,
    opacity_text: HWND,
    opacity: HWND,
    volume_text: HWND,
    volume: HWND,
    crop_button: HWND,
    reset: HWND,
    shape_control: HWND,
    shape: crop::Shape,
    region: crop::Region,
    selecting: bool,
    drag: Option<(POINT, POINT)>,
    pinned: bool,
    muted: bool,
    frames: Arc<media::Frames>,
    shown: Option<media::Frame>,
    session: media::Session,
    secret: wire::Secret,
    port: u16,
    fps_sample: (Instant, usize),
    decoded_fps: usize,
}

unsafe fn register(instance: HINSTANCE, class: &[u8], proc: WNDPROC) -> bool {
    RegisterClassW(&WNDCLASSW {
        lpszClassName: wide(std::str::from_utf8(&class[..class.len() - 1]).unwrap()).as_ptr(),
        lpfnWndProc: proc,
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hIcon: LoadIconW(null_mut(), IDI_APPLICATION),
        ..WNDCLASSW::default()
    }) != 0
}

unsafe fn caption(hwnd: HWND, value: &str) {
    SetWindowTextW(hwnd, wide(value).as_ptr());
}

unsafe fn read(hwnd: HWND) -> String {
    let mut buffer = vec![0; GetWindowTextLengthW(hwnd) as usize + 1];
    let len = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
    String::from_utf16_lossy(&buffer[..len as usize])
}

unsafe fn update_caption(hwnd: HWND, value: &str) {
    if read(hwnd) != value {
        caption(hwnd, value);
    }
}

unsafe fn selected(hwnd: HWND, count: usize, fallback: usize) -> usize {
    let index = SendMessageW(hwnd, CB_GETCURSEL, 0, 0) as usize;
    if index < count {
        index
    } else {
        fallback
    }
}

unsafe fn dark_title(hwnd: HWND) {
    let enable = 1i32;
    DwmSetWindowAttribute(hwnd, 20, (&enable as *const i32).cast(), 4);
}

unsafe fn receive_invite(hwnd: HWND, invite: &str) -> Result<()> {
    let data = wide(invite);
    if OpenClipboard(hwnd) == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = (|| {
        let memory = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
        if memory.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let output = GlobalLock(memory).cast::<u16>();
        if output.is_null() {
            GlobalFree(memory);
            return Err(std::io::Error::last_os_error());
        }
        output.copy_from_nonoverlapping(data.as_ptr(), data.len());
        GlobalUnlock(memory);
        EmptyClipboard();
        if SetClipboardData(13, memory).is_null() {
            GlobalFree(memory);
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    })();
    CloseClipboard();
    Ok(result?)
}

struct Controls<'a> {
    window: HWND,
    instance: HINSTANCE,
    theme: &'a Theme,
}

impl Controls<'_> {
    unsafe fn create(&self, class: &str, label: &str, style: u32, id: usize, rect: RECT) -> HWND {
        let hwnd = CreateWindowExW(
            0,
            wide(class).as_ptr(),
            wide(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            rect.left,
            rect.top,
            rect.right - rect.left,
            rect.bottom - rect.top,
            self.window,
            id as HMENU,
            self.instance,
            null(),
        );
        SendMessageW(hwnd, WM_SETFONT, self.theme.body as WPARAM, 1);
        hwnd
    }

    unsafe fn button(&self, label: &str, id: usize, rect: RECT) -> HWND {
        self.create("Button", label, WS_TABSTOP | BS_OWNERDRAW as u32, id, rect)
    }

    unsafe fn edit(&self, value: &str, hint: &str, limit: usize, rect: RECT) -> HWND {
        let hwnd = self.create(
            "Edit",
            value,
            WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
            0,
            rect,
        );
        SendMessageW(hwnd, EM_SETLIMITTEXT, limit, 0);
        SendMessageW(
            hwnd,
            EM_SETMARGINS,
            3,
            self.theme.px(7) as LPARAM | ((self.theme.px(7) as LPARAM) << 16),
        );
        SendMessageW(hwnd, EM_SETCUEBANNER, 0, wide(hint).as_ptr() as LPARAM);
        hwnd
    }

    unsafe fn text(&self, value: &str, rect: RECT) -> HWND {
        self.create("Static", value, SS_NOPREFIX, 0, rect)
    }

    unsafe fn combo<'a>(
        &self,
        values: impl IntoIterator<Item = &'a str>,
        id: usize,
        selected: usize,
        rect: RECT,
    ) -> HWND {
        let hwnd = self.create(
            "ComboBox",
            "",
            WS_TABSTOP | WS_VSCROLL | CBS_DROPDOWNLIST as u32,
            id,
            rect,
        );
        for value in values {
            SendMessageW(hwnd, CB_ADDSTRING, 0, wide(value).as_ptr() as LPARAM);
        }
        SendMessageW(hwnd, CB_SETCURSEL, selected, 0);
        hwnd
    }

    unsafe fn slider(&self, min: u8, current: u8) -> HWND {
        let hwnd = self.create(
            "msctls_trackbar32",
            "",
            WS_TABSTOP | TBS_NOTICKS,
            0,
            RECT::default(),
        );
        SendMessageW(
            hwnd,
            TBM_SETRANGE,
            1,
            i32::from(min) as LPARAM | (100 << 16),
        );
        SendMessageW(hwnd, TBM_SETPOS, 1, current as LPARAM);
        hwnd
    }
}

impl App {
    unsafe fn new(hwnd: HWND, instance: HINSTANCE, theme: Theme) -> Self {
        let sources = media::desktop_sources();
        let controls = Controls {
            window: hwnd,
            instance,
            theme: &theme,
        };
        let r = |x, y, w, h| theme.rect(x, y, w, h);
        let destination =
            controls.edit("", "Вставте запрошення від друга", 300, r(48, 163, 624, 27));
        let source_mode = controls.combo(
            ["Повний екран", "Обрати вікно"],
            SOURCE_MODE,
            0,
            r(48, 227, 118, 114),
        );
        let monitor = controls.combo(
            sources.iter().map(|m| m.name.as_str()),
            MONITOR,
            0,
            r(175, 227, 148, 168),
        );
        SendMessageW(monitor, CB_SETDROPPEDWIDTH, theme.px(425) as usize, 0);
        let resolution = controls.combo(
            media::RESOLUTIONS.iter().map(|q| q.0),
            RESOLUTION,
            3,
            r(333, 227, 105, 210),
        );
        let rate_labels = media::FRAME_RATES.map(|rate| {
            if rate == 0 {
                "Адаптивно".into()
            } else {
                rate.to_string()
            }
        });
        let fps = controls.combo(
            rate_labels.iter().map(String::as_str),
            FPS,
            1,
            r(447, 227, 105, 270),
        );
        let bitrate = controls.combo(
            media::BITRATES.iter().map(|q| q.0),
            BITRATE,
            0,
            r(561, 227, 111, 226),
        );
        let share_audio = controls.create(
            "Button",
            "Передавати системний звук",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            SEND_AUDIO,
            r(48, 274, 280, 31),
        );
        SendMessageW(share_audio, BM_SETCHECK, BST_CHECKED as WPARAM, 0);
        let send = controls.button("Почати трансляцію", SEND, r(470, 270, 202, 37));
        let send_status = controls.text("Готово до трансляції", r(48, 317, 624, 42));
        let address = controls.edit(
            &wire::default_address(),
            "IP-адреса",
            120,
            r(48, 433, 205, 26),
        );
        let port = controls.edit(
            &wire::DEFAULT_PORT.to_string(),
            "UDP",
            5,
            r(270, 433, 82, 26),
        );
        let watch = controls.button("Чекати на друга", WATCH, r(370, 429, 147, 34));
        let copy = controls.button("Копіювати код", COPY, r(529, 429, 143, 34));
        EnableWindow(copy, 0);
        let receive_status = controls.text(
            "Почніть перегляд і надішліть запрошення",
            r(48, 472, 624, 39),
        );
        let update_status = controls.create(
            "Static",
            "Перевірка оновлень…",
            SS_NOPREFIX | SS_RIGHT,
            0,
            r(365, 42, 330, 24),
        );
        Self {
            hwnd,
            instance,
            theme,
            sources,
            destination,
            source_mode,
            monitor,
            resolution,
            fps,
            bitrate,
            share_audio,
            send,
            send_status,
            address,
            port,
            watch,
            copy,
            receive_status,
            updater: update::Updater::start(),
            update_status,
            sender: None,
            viewer: None,
            last_opacity: 100,
            last_volume: 100,
            last_pinned: false,
        }
    }

    unsafe fn action(&mut self, id: usize, code: usize) -> Result<()> {
        if (id == MONITOR && code == CBN_DROPDOWN as usize)
            || (id == SOURCE_MODE && code == CBN_SELCHANGE as usize)
        {
            self.refresh_sources();
            return Ok(());
        }
        if matches!(id, RESOLUTION | FPS | BITRATE) && code == CBN_SELCHANGE as usize {
            if let Some(session) = &self.sender {
                session.state.quality.store(self.quality_index(), Relaxed);
            }
            return Ok(());
        }
        if id == SHAPE && code == CBN_SELCHANGE as usize {
            if let Some(viewer) = &mut self.viewer {
                viewer.shape = crop::Shape::OPTIONS
                    [selected(viewer.shape_control, crop::Shape::OPTIONS.len(), 0)]
                .1;
                viewer.update_crop(&self.theme);
            }
            return Ok(());
        }
        if code != BN_CLICKED as usize {
            return Ok(());
        }
        match id {
            SEND => self.toggle_sender()?,
            SEND_AUDIO => {
                if let Some(session) = &self.sender {
                    session
                        .state
                        .broadcast_audio
                        .store(self.sharing_audio(), Relaxed);
                }
            }
            WATCH => {
                if let Some(viewer) = &self.viewer {
                    PostMessageW(viewer.hwnd, WM_CLOSE, 0, 0);
                } else {
                    self.start_viewer()?;
                }
            }
            COPY => self.copy_invite()?,
            PIN => {
                if let Some(viewer) = &mut self.viewer {
                    viewer.pinned = !viewer.pinned;
                    self.last_pinned = viewer.pinned;
                    viewer.apply_pin();
                }
            }
            MUTE => {
                if let Some(viewer) = &mut self.viewer {
                    viewer.muted = !viewer.muted;
                    viewer.set_volume();
                }
            }
            CROP => {
                if let Some(viewer) = &mut self.viewer {
                    viewer.selecting = !viewer.selecting;
                    viewer.update_crop(&self.theme);
                }
            }
            RESET => {
                if let Some(viewer) = &mut self.viewer {
                    viewer.region = crop::Region::FULL;
                    viewer.selecting = false;
                    viewer.update_crop(&self.theme);
                }
            }
            _ => {}
        }
        Ok(())
    }

    unsafe fn refresh_sources(&mut self) {
        let selected = SendMessageW(self.monitor, CB_GETCURSEL, 0, 0) as usize;
        let sources = if self.window_mode() {
            media::window_sources()
        } else {
            media::desktop_sources()
        };
        let next = self
            .sources
            .get(selected)
            .and_then(|old| sources.iter().position(|new| old.same_target(new)))
            .unwrap_or(0);
        SendMessageW(self.monitor, CB_RESETCONTENT, 0, 0);
        for source in &sources {
            SendMessageW(
                self.monitor,
                CB_ADDSTRING,
                0,
                wide(&source.name).as_ptr() as LPARAM,
            );
        }
        if sources.is_empty() {
            SendMessageW(
                self.monitor,
                CB_ADDSTRING,
                0,
                wide("Немає вікон").as_ptr() as LPARAM,
            );
        }
        SendMessageW(self.monitor, CB_SETCURSEL, next, 0);
        self.sources = sources;
    }

    unsafe fn window_mode(&self) -> bool {
        selected(self.source_mode, 2, 0) == 1
    }

    unsafe fn sharing_audio(&self) -> bool {
        SendMessageW(self.share_audio, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT
    }

    unsafe fn quality_index(&self) -> usize {
        media::Quality::index(
            selected(self.resolution, media::RESOLUTIONS.len(), 3),
            selected(self.fps, media::FRAME_RATES.len(), 1),
            selected(self.bitrate, media::BITRATES.len(), 0),
        )
    }

    unsafe fn toggle_sender(&mut self) -> Result<()> {
        if let Some(session) = &self.sender {
            session.state.stop();
            caption(self.send, "Зупиняю…");
            EnableWindow(self.send, 0);
            return Ok(());
        }
        let (address, key) = wire::parse_invite(&read(self.destination))?;
        let index = SendMessageW(self.monitor, CB_GETCURSEL, 0, 0) as usize;
        let selected = self.sources.get(index).context(if self.window_mode() {
            "Відкрийте потрібне вікно й виберіть його"
        } else {
            "Оберіть монітор"
        })?;
        self.updater.busy(true);
        self.sender = Some(media::start_sender(
            address,
            key,
            selected.clone(),
            self.quality_index(),
            self.sharing_audio(),
        )?);
        caption(self.send, "Зупинити трансляцію");
        EnableWindow(self.destination, 0);
        EnableWindow(self.monitor, 0);
        EnableWindow(self.source_mode, 0);
        self.tick();
        Ok(())
    }

    unsafe fn start_viewer(&mut self) -> Result<()> {
        let port = read(self.port)
            .trim()
            .parse::<u16>()
            .ok()
            .filter(|port| *port > 0)
            .context("Вкажіть UDP-порт від 1 до 65535")?;
        let secret = wire::random()?;
        self.updater.busy(true);
        let viewer = Viewer::new(
            self.hwnd,
            self.instance,
            &self.theme,
            port,
            secret,
            (self.last_pinned, self.last_opacity, self.last_volume),
        )?;
        let hwnd = viewer.hwnd;
        self.viewer = Some(viewer);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        self.viewer.as_ref().unwrap().layout(&self.theme);
        InvalidateRect(hwnd, null(), 0);
        caption(self.watch, "Зупинити перегляд");
        EnableWindow(self.copy, 1);
        EnableWindow(self.port, 0);
        self.tick();
        Ok(())
    }

    unsafe fn copy_invite(&self) -> Result<()> {
        if let Some(viewer) = &self.viewer {
            let addr = read(self.address);
            let addr = addr.trim();
            anyhow::ensure!(
                !addr.is_empty() && !addr.contains(['/', '\\', ' ']),
                "Вкажіть IP-адресу отримувача"
            );
            receive_invite(self.hwnd, &wire::invite(addr, viewer.port, &viewer.secret))
                .context("Не вдалося скопіювати запрошення")?;
            caption(self.copy, "Скопійовано");
            SetTimer(self.hwnd, 2, 1800, None);
        }
        Ok(())
    }

    unsafe fn closed(&mut self, raw: usize) {
        if self
            .viewer
            .as_ref()
            .is_some_and(|viewer| viewer.hwnd as usize == raw)
        {
            self.viewer = None;
            caption(self.watch, "Чекати на друга");
            caption(self.copy, "Копіювати код");
            EnableWindow(self.port, 1);
            EnableWindow(self.copy, 0);
            caption(self.receive_status, "Перегляд зупинено");
        }
    }

    unsafe fn tick(&mut self) {
        update_caption(self.update_status, &self.updater.status());
        if let Some(sender) = &self.sender {
            let status = sender.state.status();
            if sender.done() {
                self.sender = None;
                caption(self.send, "Почати трансляцію");
                EnableWindow(self.send, 1);
                EnableWindow(self.destination, 1);
                EnableWindow(self.monitor, 1);
                EnableWindow(self.source_mode, 1);
                let message = if status.starts_with("Передаю") {
                    "Трансляцію зупинено"
                } else {
                    &status
                };
                update_caption(self.send_status, message);
            } else {
                update_caption(self.send_status, &status);
            }
        }
        if let Some(viewer) = &mut self.viewer {
            let status = viewer.session.state.status();
            update_caption(self.receive_status, &status);
            let elapsed = viewer.fps_sample.0.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let frames = viewer.frames.decoded();
                viewer.decoded_fps = ((frames - viewer.fps_sample.1) as f64 / elapsed.as_secs_f64())
                    .round() as usize;
                viewer.fps_sample = (Instant::now(), frames);
            }
            let window_text = match &viewer.shown {
                Some(frame) if frame.received.elapsed() < Duration::from_secs(2) => {
                    format!(
                        "PaceCast · {}×{} · {} FPS",
                        frame.width, frame.height, viewer.decoded_fps
                    )
                }
                Some(_) => "PaceCast · Чекаю на нові кадри".into(),
                None => "PaceCast · Перегляд".into(),
            };
            update_caption(viewer.hwnd, &window_text);
        }
        self.updater
            .busy(self.sender.is_some() || self.viewer.is_some());
    }

    unsafe fn paint(&self, dc: HDC) {
        let t = &self.theme;
        let r = |x, y, w, h| t.rect(x, y, w, h);
        FillRect(dc, &r(0, 0, W, H), t.bg);
        fill(dc, &r(24, 31, 4, 35), ACCENT);
        draw(
            dc,
            "PaceCast",
            t.brand,
            TEXT,
            r(41, 21, 360, 50),
            DT_SINGLELINE | DT_VCENTER,
        );
        draw(
            dc,
            "Пряма демонстрація екрана",
            t.body,
            SUB,
            r(43, 71, 620, 28),
            DT_SINGLELINE | DT_VCENTER,
        );
        FillRect(dc, &r(24, 113, 672, 248), t.card);
        draw(
            dc,
            "Трансляція",
            t.heading,
            TEXT,
            r(48, 124, 300, 32),
            DT_SINGLELINE | DT_VCENTER,
        );
        for (label, x, w) in [
            ("Режим", 48, 118),
            ("Джерело", 175, 148),
            ("Роздільність", 333, 105),
            ("FPS", 447, 105),
            ("Бітрейт", 561, 111),
        ] {
            draw(dc, label, t.body, SUB, r(x, 201, w, 22), DT_SINGLELINE);
        }
        FillRect(dc, &r(24, 371, 672, 145), t.card);
        draw(
            dc,
            "Перегляд",
            t.heading,
            TEXT,
            r(48, 379, 280, 28),
            DT_SINGLELINE | DT_VCENTER,
        );
        draw(
            dc,
            "Ваша IP-адреса",
            t.body,
            SUB,
            r(48, 407, 190, 23),
            DT_SINGLELINE,
        );
        draw(
            dc,
            "UDP-порт",
            t.body,
            SUB,
            r(270, 407, 105, 23),
            DT_SINGLELINE,
        );
    }
}

impl Viewer {
    unsafe fn new(
        parent: HWND,
        instance: HINSTANCE,
        theme: &Theme,
        port: u16,
        secret: wire::Secret,
        (pinned, opacity, volume): (bool, u8, u8),
    ) -> Result<Self> {
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            wide("PaceCastViewer").as_ptr(),
            wide("PaceCast · Перегляд").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            theme.px(930),
            theme.px(595),
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        dark_title(hwnd);
        let frames = Arc::new(media::Frames::default());
        let handle = hwnd as usize;
        let notify = Arc::new(move || {
            PostMessageW(handle as HWND, FRAME, 0, 0);
        });
        let session = match media::start_receiver(port, secret, Arc::clone(&frames), notify, volume)
        {
            Ok(session) => session,
            Err(err) => {
                DestroyWindow(hwnd);
                return Err(err);
            }
        };
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, parent as isize);
        let controls = Controls {
            window: hwnd,
            instance,
            theme,
        };
        let pin = controls.button("Поверх вікон", PIN, RECT::default());
        let mute = controls.button("Вимкнути звук", MUTE, RECT::default());
        let opacity_text = controls.text("", RECT::default());
        let opacity_handle = controls.slider(25, opacity);
        let volume_text = controls.text("", RECT::default());
        let volume_handle = controls.slider(0, volume);
        let crop_button = controls.button("Кадрувати", CROP, RECT::default());
        let reset = controls.button("Скинути", RESET, RECT::default());
        let shape_control = controls.combo(
            crop::Shape::OPTIONS.iter().map(|entry| entry.0),
            SHAPE,
            0,
            RECT::default(),
        );
        EnableWindow(crop_button, 0);
        EnableWindow(reset, 0);
        let viewer = Self {
            hwnd,
            pin,
            mute,
            opacity_text,
            opacity: opacity_handle,
            volume_text,
            volume: volume_handle,
            crop_button,
            reset,
            shape_control,
            shape: crop::Shape::Rectangle,
            region: crop::Region::FULL,
            selecting: false,
            drag: None,
            pinned,
            muted: false,
            frames,
            shown: None,
            session,
            secret,
            port,
            fps_sample: (Instant::now(), 0),
            decoded_fps: 0,
        };
        viewer.apply_pin();
        viewer.set_opacity();
        viewer.set_volume();
        Ok(viewer)
    }

    unsafe fn apply_pin(&self) {
        SetWindowPos(
            self.hwnd,
            if self.pinned {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            },
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        );
        caption(
            self.pin,
            if self.pinned {
                "Закріплено ✓"
            } else {
                "Поверх вікон"
            },
        );
        InvalidateRect(self.pin, null(), 0);
    }

    unsafe fn set_opacity(&self) -> u8 {
        let value = SendMessageW(self.opacity, TBM_GETPOS, 0, 0) as u8;
        let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
        let layered = WS_EX_LAYERED as isize;
        if value < 100 {
            if style & layered == 0 {
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style | layered);
            }
            SetLayeredWindowAttributes(
                self.hwnd,
                0,
                (u16::from(value) * 255 / 100) as u8,
                LWA_ALPHA,
            );
        } else if style & layered != 0 {
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, style & !layered);
            RedrawWindow(
                self.hwnd,
                null(),
                null_mut(),
                RDW_INVALIDATE | RDW_ALLCHILDREN,
            );
        }
        caption(self.opacity_text, &format!("Непрозорість {value}%"));
        value
    }

    unsafe fn set_volume(&self) -> u8 {
        let value = SendMessageW(self.volume, TBM_GETPOS, 0, 0) as u8;
        self.session
            .state
            .volume
            .store(if self.muted { 0 } else { value }, Relaxed);
        caption(
            self.mute,
            if self.muted {
                "Увімкнути звук"
            } else {
                "Вимкнути звук"
            },
        );
        caption(
            self.volume_text,
            &format!("Звук {}%", if self.muted { 0 } else { value }),
        );
        value
    }

    unsafe fn area(&self, theme: &Theme) -> RECT {
        let mut rect = RECT::default();
        GetClientRect(self.hwnd, &mut rect);
        rect.top = theme.px(if rect.right < theme.px(850) { 121 } else { 48 });
        rect
    }

    unsafe fn layout(&self, theme: &Theme) {
        let rect = self.area(theme);
        let px = |value| theme.px(value);
        let place = |hwnd, x, y, w, h| {
            MoveWindow(hwnd, x, px(y), w, px(h), 1);
        };
        place(self.pin, px(10), 8, px(118), 32);
        place(self.mute, px(136), 8, px(132), 32);
        let compact = rect.top == px(121);
        if compact {
            place(self.crop_button, px(10), 45, px(90), 30);
            place(self.reset, px(108), 45, px(72), 30);
            place(self.shape_control, px(187), 47, px(109), 142);
        } else {
            place(self.crop_button, px(276), 8, px(112), 32);
            place(self.reset, px(396), 8, px(79), 32);
            place(self.shape_control, px(482), 11, px(116), 142);
        }
        let left = if compact { px(12) } else { px(610) };
        let gap = px(9);
        let half = (rect.right - left - 2 * gap) / 2;
        let y = if compact { 79 } else { 5 };
        for (x, label, track) in [
            (left, self.opacity_text, self.opacity),
            (left + half + gap, self.volume_text, self.volume),
        ] {
            place(label, x, y, half, 20);
            place(track, x, y + 19, half, 23);
        }
        InvalidateRect(self.hwnd, null(), 0);
    }

    unsafe fn new_frame(&mut self, theme: &Theme) {
        if let Some(frame) = self.frames.take() {
            if let Some(previous) = self.shown.replace(frame) {
                self.frames.recycle(previous.pixels);
            } else {
                EnableWindow(self.crop_button, 1);
            }
            InvalidateRect(self.hwnd, &self.area(theme), 0);
        }
    }

    unsafe fn update_crop(&mut self, theme: &Theme) {
        if !self.selecting && self.drag.take().is_some() {
            ReleaseCapture();
        }
        caption(
            self.crop_button,
            if self.selecting {
                "Скасувати"
            } else {
                "Кадрувати"
            },
        );
        EnableWindow(self.reset, i32::from(self.region != crop::Region::FULL));
        InvalidateRect(self.crop_button, null(), 0);
        InvalidateRect(self.hwnd, &self.area(theme), 0);
    }

    unsafe fn picture(&self, theme: &Theme) -> Option<(RECT, RECT)> {
        let frame = self.shown.as_ref()?;
        let mut region = if self.selecting {
            crop::Region::FULL
        } else {
            self.region
        };
        if self.shape.square() && region != crop::Region::FULL {
            region = region.as_square(frame.width, frame.height);
        }
        let source = region.pixels(i32::from(frame.width), i32::from(frame.height));
        let picture = crop::fit(self.area(theme), source);
        Some((picture, source))
    }

    unsafe fn pointer(&mut self, msg: u32, w: WPARAM, l: LPARAM, theme: &Theme) -> bool {
        let Some((picture, _)) = self.picture(theme) else {
            return false;
        };
        let mut point = POINT {
            x: i32::from(l as i16),
            y: i32::from((l >> 16) as i16),
        };
        match msg {
            WM_MOUSEWHEEL if !self.selecting => {
                ScreenToClient(self.hwnd, &mut point);
                if !crop::contains(picture, point) {
                    return false;
                }
                self.region = self
                    .region
                    .zoom(point, picture, i32::from((w >> 16) as i16));
                self.update_crop(theme);
            }
            WM_LBUTTONDOWN if self.selecting && crop::contains(picture, point) => {
                self.drag = Some((point, point));
                SetCapture(self.hwnd);
            }
            WM_MOUSEMOVE if self.selecting => {
                if let Some((_, last)) = &mut self.drag {
                    *last = point;
                    InvalidateRect(self.hwnd, &picture, 0);
                }
            }
            WM_LBUTTONUP if self.selecting => {
                if let Some((first, _)) = self.drag.take() {
                    ReleaseCapture();
                    if let Some(region) =
                        crop::Region::from_selection(first, point, picture, self.shape)
                    {
                        self.region = region;
                        self.selecting = false;
                    }
                    self.update_crop(theme);
                }
            }
            WM_CAPTURECHANGED if self.drag.take().is_some() => {
                InvalidateRect(self.hwnd, &picture, 0);
            }
            _ => return false,
        }
        true
    }

    unsafe fn paint(&self, dc: HDC, theme: &Theme, dirty: RECT) {
        let area = self.area(theme);
        if dirty.top < area.top {
            FillRect(
                dc,
                &RECT {
                    top: 0,
                    bottom: area.top,
                    ..area
                },
                theme.card,
            );
        }
        if dirty.bottom <= area.top {
            return;
        }
        let Some(frame) = &self.shown else {
            FillRect(dc, &area, theme.video);
            draw(
                dc,
                "Очікую трансляцію",
                theme.heading,
                SUB,
                area,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER,
            );
            return;
        };
        let width = i32::from(frame.width);
        let height = i32::from(frame.height);
        let (picture, source) = self.picture(theme).unwrap();
        let w = picture.right - picture.left;
        let h = picture.bottom - picture.top;
        if w < 1 || h < 1 {
            return;
        }
        let x = picture.left;
        let y = picture.top;
        let rounded = self.shape.rounded() && !self.selecting && self.region != crop::Region::FULL;
        let view_dc = if rounded {
            FillRect(dc, &area, theme.video);
            let saved = SaveDC(dc);
            let clip = CreateEllipticRgn(x, y, x + w, y + h);
            if saved != 0 && !clip.is_null() {
                ExtSelectClipRgn(dc, clip, RGN_AND);
            }
            DeleteObject(clip);
            saved
        } else {
            0
        };
        for bar in [
            RECT { right: x, ..area },
            RECT {
                left: x + w,
                ..area
            },
            RECT {
                left: x,
                right: x + w,
                bottom: y,
                ..area
            },
            RECT {
                left: x,
                right: x + w,
                top: y + h,
                ..area
            },
        ] {
            FillRect(dc, &bar, theme.video);
        }
        let bitmap = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..BITMAPINFOHEADER::default()
            },
            ..BITMAPINFO::default()
        };
        SetStretchBltMode(dc, COLORONCOLOR);
        StretchDIBits(
            dc,
            x,
            y,
            w,
            h,
            source.left,
            source.top,
            source.right - source.left,
            source.bottom - source.top,
            frame.pixels.as_ptr().cast(),
            &bitmap,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        if view_dc != 0 {
            RestoreDC(dc, view_dc);
        }
        if self.selecting {
            let hint = RECT {
                left: picture.left + theme.px(7),
                top: picture.top + theme.px(6),
                right: (picture.left + theme.px(290)).min(picture.right),
                bottom: (picture.top + theme.px(30)).min(picture.bottom),
            };
            FillRect(dc, &hint, theme.card);
            draw(
                dc,
                "Виділіть потрібну ділянку мишею",
                theme.body,
                TEXT,
                hint,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
            if let Some((first, last)) = self.drag {
                let mut outline = self.shape.selection(first, last, picture);
                let brush = CreateSolidBrush(ACCENT);
                if self.shape.rounded() {
                    let region =
                        CreateEllipticRgn(outline.left, outline.top, outline.right, outline.bottom);
                    FrameRgn(dc, region, brush, 2, 2);
                    DeleteObject(region);
                } else {
                    FrameRect(dc, &outline, brush);
                    InflateRect(&mut outline, -1, -1);
                    FrameRect(dc, &outline, brush);
                }
                DeleteObject(brush);
            }
        }
    }
}

unsafe fn fill(dc: HDC, rect: &RECT, color: COLORREF) {
    let brush = CreateSolidBrush(color);
    FillRect(dc, rect, brush);
    DeleteObject(brush);
}

unsafe fn draw(dc: HDC, value: &str, font: HFONT, color: COLORREF, mut area: RECT, flags: u32) {
    let text = wide(value);
    let old = SelectObject(dc, font);
    SetTextColor(dc, color);
    SetBkMode(dc, TRANSPARENT as i32);
    DrawTextW(dc, text.as_ptr(), -1, &mut area, flags | DT_NOPREFIX);
    SelectObject(dc, old);
}

unsafe fn draw_button(item: &DRAWITEMSTRUCT, app: &App) {
    let disabled = item.itemState & ODS_DISABLED != 0;
    let pressed = item.itemState & ODS_SELECTED != 0;
    let id = item.CtlID as usize;
    let active = app
        .viewer
        .as_ref()
        .is_some_and(|v| (id == PIN && v.pinned) || (id == CROP && v.selecting));
    let accent = !disabled && (id == SEND || id == WATCH || active);
    let background = match (accent, pressed) {
        (true, true) => ACCENT_PRESS,
        (true, false) => ACCENT,
        (false, true) => BUTTON_PRESS,
        (false, false) => BUTTON,
    };
    fill(item.hDC, &item.rcItem, background);
    if !accent {
        let border = CreateSolidBrush(BORDER);
        FrameRect(item.hDC, &item.rcItem, border);
        DeleteObject(border);
    }
    let color = if accent {
        BG
    } else if disabled {
        SUB
    } else {
        TEXT
    };
    draw(
        item.hDC,
        &read(item.hwndItem),
        app.theme.body,
        color,
        item.rcItem,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER,
    );
    if item.itemState & ODS_FOCUS != 0 {
        let mut rect = item.rcItem;
        InflateRect(&mut rect, -3, -3);
        DrawFocusRect(item.hDC, &rect);
    }
}

unsafe fn dispatch(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, home: bool) -> Option<LRESULT> {
    if msg == WM_PAINT {
        let mut paint = PAINTSTRUCT::default();
        let dc = BeginPaint(hwnd, &mut paint);
        APP.with(|app| {
            if let Ok(app) = app.try_borrow() {
                if let Some(app) = &*app {
                    if home {
                        app.paint(dc);
                    } else if let Some(viewer) = &app.viewer {
                        viewer.paint(dc, &app.theme, paint.rcPaint);
                    }
                }
            }
        });
        EndPaint(hwnd, &paint);
        return Some(0);
    }
    if msg == WM_ERASEBKGND {
        return Some(1);
    }
    if matches!(
        msg,
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX | WM_DRAWITEM
    ) {
        return APP.with(|app| {
            let app = app.try_borrow().ok()?;
            let app = app.as_ref()?;
            if msg == WM_DRAWITEM {
                draw_button(&*(l as *const DRAWITEMSTRUCT), app);
                return Some(1);
            }
            let dc = w as HDC;
            SetTextColor(dc, if msg == WM_CTLCOLORSTATIC { SUB } else { TEXT });
            SetBkColor(dc, CARD);
            SetBkMode(
                dc,
                if msg == WM_CTLCOLORSTATIC {
                    TRANSPARENT as i32
                } else {
                    OPAQUE as i32
                },
            );
            Some(app.theme.card as LRESULT)
        });
    }
    if !matches!(
        msg,
        WM_COMMAND
            | WM_TIMER
            | WM_SIZE
            | WM_HSCROLL
            | WM_GETMINMAXINFO
            | FRAME
            | VIEW_CLOSED
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_MOUSEMOVE
            | WM_MOUSEWHEEL
            | WM_CAPTURECHANGED
            | WM_KEYDOWN
            | WM_SETCURSOR
    ) {
        return None;
    }
    APP.with(|state| {
        let mut state = state.try_borrow_mut().ok()?;
        let app = state.as_mut()?;
        match msg {
            WM_COMMAND => {
                let id = w & 0xffff;
                if let Err(error) = app.action(id, (w >> 16) & 0xffff) {
                    let status = if matches!(id, COPY | WATCH) {
                        app.receive_status
                    } else {
                        app.send_status
                    };
                    caption(status, &error.to_string());
                }
            }
            WM_TIMER if home => {
                if w == 2 {
                    caption(app.copy, "Копіювати код");
                    KillTimer(hwnd, 2);
                } else {
                    app.tick();
                }
            }
            WM_GETMINMAXINFO if !home => {
                let info = &mut *(l as *mut MINMAXINFO);
                info.ptMinTrackSize = POINT {
                    x: app.theme.px(320),
                    y: app.theme.px(245),
                };
            }
            WM_SIZE if !home => {
                if let Some(viewer) = &app.viewer {
                    viewer.layout(&app.theme);
                }
            }
            FRAME if !home => {
                if let Some(viewer) = &mut app.viewer {
                    viewer.new_frame(&app.theme);
                }
            }
            WM_HSCROLL if !home => {
                if let Some(viewer) = &mut app.viewer {
                    if l == viewer.opacity as LPARAM {
                        app.last_opacity = viewer.set_opacity();
                    } else if l == viewer.volume as LPARAM {
                        viewer.muted = false;
                        app.last_volume = viewer.set_volume();
                    }
                }
            }
            WM_KEYDOWN if !home && w == VK_ESCAPE as WPARAM => {
                let viewer = app.viewer.as_mut()?;
                if !viewer.selecting {
                    return None;
                }
                viewer.selecting = false;
                viewer.update_crop(&app.theme);
            }
            WM_SETCURSOR if !home && l & 0xffff == HTCLIENT as LPARAM => {
                let viewer = app.viewer.as_ref()?;
                if !viewer.selecting {
                    return None;
                }
                let (picture, _) = viewer.picture(&app.theme)?;
                let mut point = POINT::default();
                GetCursorPos(&mut point);
                ScreenToClient(hwnd, &mut point);
                if !crop::contains(picture, point) {
                    return None;
                }
                SetCursor(LoadCursorW(null_mut(), IDC_CROSS));
                return Some(1);
            }
            WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEMOVE | WM_MOUSEWHEEL | WM_CAPTURECHANGED
                if !home =>
            {
                let viewer = app.viewer.as_mut()?;
                if !viewer.pointer(msg, w, l, &app.theme) {
                    return None;
                }
            }
            VIEW_CLOSED if home => app.closed(w),
            _ => return None,
        }
        Some(0)
    })
}

unsafe extern "system" fn home_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        APP.with(|state| {
            if let Some(mut app) = state.borrow_mut().take() {
                if let Some(viewer) = app.viewer.take() {
                    DestroyWindow(viewer.hwnd);
                }
                drop(app.sender.take());
                if let Err(error) = app.updater.install_after_exit() {
                    MessageBoxW(
                        hwnd,
                        wide(&format!("Не вдалося встановити оновлення. {error}")).as_ptr(),
                        wide("PaceCast").as_ptr(),
                        MB_ICONERROR,
                    );
                }
            }
        });
        PostQuitMessage(0);
        return 0;
    }
    dispatch(hwnd, msg, w, l, true).unwrap_or_else(|| DefWindowProcW(hwnd, msg, w, l))
}

unsafe extern "system" fn view_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if msg == WM_DESTROY {
        let home = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as HWND;
        if !home.is_null() {
            PostMessageW(home, VIEW_CLOSED, hwnd as WPARAM, 0);
        }
        return 0;
    }
    dispatch(hwnd, msg, w, l, false).unwrap_or_else(|| DefWindowProcW(hwnd, msg, w, l))
}

pub fn run() {
    if let Err(error) = unsafe { run_native() } {
        unsafe {
            MessageBoxW(
                null_mut(),
                wide(&error.to_string()).as_ptr(),
                wide("PaceCast").as_ptr(),
                MB_ICONERROR,
            );
        }
    }
}

unsafe fn run_native() -> Result<()> {
    SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_SYSTEM_AWARE);
    let instance = GetModuleHandleW(null());
    InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize: mem::size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
    });
    if !register(instance, HOME_CLASS, Some(home_proc))
        || !register(instance, VIEW_CLASS, Some(view_proc))
    {
        return Err(std::io::Error::last_os_error().into());
    }
    let theme = Theme::new(GetDpiForSystem() as i32);
    let style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX | WS_CLIPCHILDREN;
    let mut rect = theme.rect(0, 0, W, H);
    AdjustWindowRect(&mut rect, style, 0);
    let hwnd = CreateWindowExW(
        0,
        wide("PaceCastHome").as_ptr(),
        wide("PaceCast").as_ptr(),
        style,
        CW_USEDEFAULT,
        CW_USEDEFAULT,
        rect.right - rect.left,
        rect.bottom - rect.top,
        null_mut(),
        null_mut(),
        instance,
        null::<c_void>(),
    );
    if hwnd.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    dark_title(hwnd);
    let app = App::new(hwnd, instance, theme);
    APP.with(|state| *state.borrow_mut() = Some(app));
    ShowWindow(hwnd, SW_SHOWNORMAL);
    SetTimer(hwnd, 1, 200, None);
    let mut event = MSG::default();
    while GetMessageW(&mut event, null_mut(), 0, 0) > 0 {
        let root = GetAncestor(event.hwnd, GA_ROOT);
        if root != hwnd
            && !root.is_null()
            && event.message == WM_KEYDOWN
            && event.wParam == VK_ESCAPE as WPARAM
        {
            SendMessageW(root, WM_KEYDOWN, event.wParam, event.lParam);
            continue;
        }
        if root.is_null() || IsDialogMessageW(root, &event) == 0 {
            TranslateMessage(&event);
            DispatchMessageW(&event);
        }
    }
    Ok(())
}
