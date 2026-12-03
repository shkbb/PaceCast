use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::SystemServices::{SS_NOPREFIX, SS_RIGHT};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    EnableWindow, GetFocus, ReleaseCapture, SetCapture, TrackMouseEvent, TME_LEAVE,
    TRACKMOUSEEVENT, VK_ESCAPE, VK_F4,
};
use windows_sys::Win32::UI::Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{crop, diagnostics, media, update, wire};

mod chrome;
mod theme;
use chrome::Chrome;
use theme::{draw, fill, rounded, Palette, Theme};

const HOME_CLASS: &[u8] = b"PaceCastHome\0";
const VIEW_CLASS: &[u8] = b"PaceCastViewer\0";
const APP_ICON: *const u16 = 1usize as *const u16;
const W: i32 = 852;
const H: i32 = 568;
const MIN_HOME_WIDTH: i32 = 780;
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
const SOURCE_WINDOW: usize = 115;
const ADDRESS: usize = 116;
const DESTINATION: usize = 117;
const PORT: usize = 118;
const CODE: usize = 119;
const UPDATE_STATUS: usize = 120;
const ROUTE_TITLE: usize = 121;
const ROUTE_HINT: usize = 122;

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
    static PALETTE: Cell<Option<Palette>> = const { Cell::new(None) };
}

struct HomeLayout {
    width: i32,
    height: i32,
    send: Column,
    watch: Column,
}

struct Column {
    x: i32,
    width: i32,
}

impl HomeLayout {
    unsafe fn measure(hwnd: HWND, theme: &Theme) -> Self {
        let mut client = RECT::default();
        GetClientRect(hwnd, &mut client);
        let width = theme.dip(client.right).max(MIN_HOME_WIDTH);
        let height = theme.dip(client.bottom).max(H);
        let content = width - 46;
        let left = content * 55 / 100;
        Self {
            width,
            height,
            send: Column {
                x: 34,
                width: left - 36,
            },
            watch: Column {
                x: left + 48,
                width: content - left - 36,
            },
        }
    }

    fn footer(&self) -> i32 {
        self.height - 110
    }
}

struct App {
    hwnd: HWND,
    instance: HINSTANCE,
    theme: Theme,
    chrome: Chrome,
    sources: Vec<media::Source>,
    destination: HWND,
    destination_label: HWND,
    source_mode: HWND,
    source_window: HWND,
    source_label: HWND,
    monitor: HWND,
    quality_labels: [HWND; 3],
    resolution: HWND,
    fps: HWND,
    bitrate: HWND,
    share_audio: HWND,
    send: HWND,
    send_status: HWND,
    address: HWND,
    address_label: HWND,
    port: HWND,
    port_label: HWND,
    code: HWND,
    code_label: HWND,
    route_title: HWND,
    route_hint: HWND,
    vpn_hint: HWND,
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
    send_error: bool,
    watch_error: bool,
}

struct Viewer {
    hwnd: HWND,
    chrome: Chrome,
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
    first_paint: Cell<bool>,
    paint_failed: Cell<bool>,
    session: media::Session,
    secret: wire::Secret,
    port: u16,
    fps_sample: (Instant, usize),
    decoded_fps: usize,
}

unsafe fn register(instance: HINSTANCE, class: &[u8], proc: WNDPROC) -> bool {
    let main_icon = LoadIconW(instance, APP_ICON);
    let small_icon = LoadImageW(
        instance,
        APP_ICON,
        IMAGE_ICON,
        GetSystemMetrics(SM_CXSMICON),
        GetSystemMetrics(SM_CYSMICON),
        LR_SHARED,
    );
    RegisterClassExW(&WNDCLASSEXW {
        cbSize: mem::size_of::<WNDCLASSEXW>() as u32,
        lpszClassName: wide(std::str::from_utf8(&class[..class.len() - 1]).unwrap()).as_ptr(),
        lpfnWndProc: proc,
        hInstance: instance,
        hCursor: LoadCursorW(null_mut(), IDC_ARROW),
        hIcon: if main_icon.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            main_icon
        },
        hIconSm: small_icon,
        ..WNDCLASSEXW::default()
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
        let hwnd = self.create("Button", label, WS_TABSTOP | BS_OWNERDRAW as u32, id, rect);
        skin(hwnd, Skin::Button);
        hwnd
    }

    unsafe fn segment(&self, label: &str, id: usize, first: bool) -> HWND {
        let group = if first { WS_GROUP | WS_TABSTOP } else { 0 };
        let hwnd = self.create(
            "Button",
            label,
            group | BS_AUTORADIOBUTTON as u32,
            id,
            RECT::default(),
        );
        skin(hwnd, Skin::Segment);
        hwnd
    }

    unsafe fn edit(&self, value: &str, limit: usize, id: usize, flags: u32) -> HWND {
        let hwnd = self.create(
            "Edit",
            value,
            WS_TABSTOP | ES_AUTOHSCROLL as u32 | flags,
            id,
            RECT::default(),
        );
        SendMessageW(hwnd, EM_SETLIMITTEXT, limit, 0);
        SendMessageW(hwnd, EM_SETMARGINS, 3, 0);
        if id != CODE {
            skin(hwnd, Skin::Edit);
        }
        hwnd
    }

    unsafe fn text(&self, value: &str, rect: RECT) -> HWND {
        self.text_control(value, 0, rect)
    }

    unsafe fn text_control(&self, value: &str, id: usize, rect: RECT) -> HWND {
        let hwnd = self.create("Static", value, SS_NOPREFIX, id, rect);
        SendMessageW(hwnd, WM_SETFONT, self.theme.note as WPARAM, 0);
        hwnd
    }

    unsafe fn label(&self, value: &str) -> HWND {
        let hwnd = self.text(value, RECT::default());
        SendMessageW(hwnd, WM_SETFONT, self.theme.label as WPARAM, 0);
        hwnd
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
            WS_TABSTOP
                | WS_GROUP
                | WS_VSCROLL
                | (CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS | CBS_NOINTEGRALHEIGHT)
                    as u32,
            id,
            rect,
        );
        SendMessageW(
            hwnd,
            CB_SETITEMHEIGHT,
            usize::MAX,
            self.theme.px(31) as LPARAM,
        );
        SendMessageW(hwnd, CB_SETITEMHEIGHT, 0, self.theme.px(32) as LPARAM);
        for value in values {
            SendMessageW(hwnd, CB_ADDSTRING, 0, wide(value).as_ptr() as LPARAM);
        }
        SendMessageW(hwnd, CB_SETCURSEL, selected, 0);
        skin(hwnd, Skin::Combo);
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
        skin(hwnd, Skin::Slider);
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
        let empty = RECT::default();
        let destination_label = controls.label("Запрошення від глядача");
        let destination = controls.edit("", 512, DESTINATION, 0);
        let source_label = controls.label("Джерело");
        let source_mode = controls.segment("Повний екран", SOURCE_MODE, true);
        let source_window = controls.segment("Обрати вікно", SOURCE_WINDOW, false);
        SendMessageW(source_mode, BM_SETCHECK, BST_CHECKED as WPARAM, 0);
        let monitor = controls.combo(sources.iter().map(|m| m.name.as_str()), MONITOR, 0, empty);
        SendMessageW(monitor, CB_SETDROPPEDWIDTH, theme.px(425) as usize, 0);
        let resolution_label = controls.label("Роздільність");
        let resolution =
            controls.combo(media::RESOLUTIONS.iter().map(|q| q.0), RESOLUTION, 3, empty);
        let rate_labels = media::FRAME_RATES.map(|rate| {
            if rate == 0 {
                "Адаптивно".into()
            } else {
                rate.to_string()
            }
        });
        let fps_label = controls.label("FPS");
        let fps = controls.combo(rate_labels.iter().map(String::as_str), FPS, 1, empty);
        let bitrate_label = controls.label("Бітрейт");
        let bitrate = controls.combo(media::BITRATES.iter().map(|q| q.0), BITRATE, 0, empty);
        let share_audio = controls.create(
            "Button",
            "Передавати системний звук",
            WS_TABSTOP | BS_AUTOCHECKBOX as u32,
            SEND_AUDIO,
            empty,
        );
        SendMessageW(share_audio, BM_SETCHECK, BST_CHECKED as WPARAM, 0);
        skin(share_audio, Skin::Checkbox);
        let send = controls.button("Почати трансляцію", SEND, empty);
        let send_status = controls.text("Трансляція зупинена", empty);
        let route_title = controls.text_control("Перегляд зупинено", ROUTE_TITLE, empty);
        SendMessageW(route_title, WM_SETFONT, theme.label as WPARAM, 0);
        let route_hint = controls.text_control(
            "Відкрийте перегляд і надішліть код тому, хто транслює.",
            ROUTE_HINT,
            empty,
        );
        let address_label = controls.label("Ваша IP-адреса");
        let address = controls.edit(&wire::default_address(), 120, ADDRESS, 0);
        let port_label = controls.label("UDP-порт");
        let port = controls.edit(&wire::DEFAULT_PORT.to_string(), 5, PORT, ES_NUMBER as u32);
        let vpn_hint = controls.text("Для підключення через VPN вкажіть свою VPN-адресу.", empty);
        let code_label = controls.label("Ваш код запрошення");
        let code = controls.edit("", 512, CODE, ES_READONLY as u32);
        ShowWindow(code_label, SW_HIDE);
        ShowWindow(code, SW_HIDE);
        let watch = controls.button("Відкрити перегляд", WATCH, empty);
        let copy = controls.button("Копіювати код", COPY, empty);
        EnableWindow(copy, 0);
        let receive_status = controls.text("", empty);
        let update_status = controls.create(
            "Static",
            "Перевірка оновлень…",
            SS_NOPREFIX | SS_RIGHT,
            UPDATE_STATUS,
            empty,
        );
        SendMessageW(update_status, WM_SETFONT, theme.note as WPARAM, 0);
        let chrome = Chrome::new(&controls);
        Self {
            hwnd,
            instance,
            theme,
            chrome,
            sources,
            destination,
            destination_label,
            source_mode,
            source_window,
            source_label,
            monitor,
            quality_labels: [resolution_label, fps_label, bitrate_label],
            resolution,
            fps,
            bitrate,
            share_audio,
            send,
            send_status,
            address,
            address_label,
            port,
            port_label,
            code,
            code_label,
            route_title,
            route_hint,
            vpn_hint,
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
            send_error: false,
            watch_error: false,
        }
    }

    unsafe fn action(&mut self, id: usize, code: usize) -> Result<()> {
        if id == MONITOR && code == CBN_DROPDOWN as usize {
            self.refresh_sources();
            return Ok(());
        }
        if matches!(id, ADDRESS | PORT | DESTINATION | CODE) {
            if matches!(code, n if n == EN_SETFOCUS as usize || n == EN_KILLFOCUS as usize) {
                InvalidateRect(self.hwnd, null(), 0);
            }
            if code == EN_CHANGE as usize {
                if id == ADDRESS {
                    self.update_invitation();
                } else if id == DESTINATION && self.send_error {
                    self.send_error = false;
                    caption(self.send_status, "Трансляція зупинена");
                } else if id == PORT && self.watch_error {
                    self.watch_error = false;
                    caption(self.receive_status, "");
                }
            }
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
            SOURCE_MODE | SOURCE_WINDOW => {
                self.refresh_sources();
                InvalidateRect(self.source_mode, null(), 0);
                InvalidateRect(self.source_window, null(), 0);
            }
            SEND => self.toggle_sender()?,
            SEND_AUDIO => {
                if let Some(session) = &self.sender {
                    session
                        .state
                        .broadcast_audio
                        .store(self.sharing_audio(), Relaxed);
                    diagnostics::info!(
                        "ui.audio_capture",
                        "session={} enabled={}",
                        session.state.log_id,
                        self.sharing_audio()
                    );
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
                    diagnostics::info!(
                        "ui.audio_playback",
                        "session={} muted={}",
                        viewer.session.state.log_id,
                        viewer.muted
                    );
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
        SendMessageW(self.source_window, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT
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
        let raw_invite = read(self.destination);
        if let Some(tag) = raw_invite.trim().strip_prefix("pckey:") {
            crate::nat::import_access_tag(tag)?;
            caption(self.destination, "");
            self.send_error = false;
            caption(
                self.send_status,
                "Ключ мережі збережено — доступ для перегляду й трансляції активний",
            );
            self.update_invitation();
            return Ok(());
        }
        let (address, key) = wire::parse_invite(&raw_invite)?;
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
        self.send_error = false;
        EnableWindow(self.destination, 0);
        EnableWindow(self.monitor, 0);
        EnableWindow(self.source_mode, 0);
        EnableWindow(self.source_window, 0);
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
        self.viewer.as_ref().unwrap().layout(&self.theme);
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        repaint(hwnd);
        caption(self.watch, "Зупинити перегляд");
        EnableWindow(self.copy, 1);
        EnableWindow(self.port, 0);
        self.watch_error = false;
        caption(self.receive_status, "");
        self.update_invitation();
        ShowWindow(self.code_label, SW_SHOWNA);
        ShowWindow(self.code, SW_SHOWNA);
        repaint(self.hwnd);
        self.tick();
        Ok(())
    }

    unsafe fn invitation(&self) -> Result<Option<String>> {
        if let Some(viewer) = &self.viewer {
            let addr = read(self.address);
            let addr = addr.trim();
            anyhow::ensure!(
                !addr.is_empty() && !addr.contains(['/', '\\', ' ']),
                "Вкажіть IP-адресу отримувача"
            );
            return Ok(Some(wire::invite(addr, viewer.port, &viewer.secret)));
        }
        Ok(None)
    }

    unsafe fn update_invitation(&self) {
        let value = self.invitation().ok().flatten().unwrap_or_default();
        update_caption(self.code, &value);
    }

    unsafe fn copy_invite(&mut self) -> Result<()> {
        if let Some(code) = self.invitation()? {
            receive_invite(self.hwnd, &code).context("Не вдалося скопіювати запрошення")?;
            self.watch_error = false;
            caption(self.receive_status, "Код скопійовано");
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
            caption(self.watch, "Відкрити перегляд");
            caption(self.copy, "Копіювати код");
            EnableWindow(self.port, 1);
            EnableWindow(self.copy, 0);
            ShowWindow(self.code_label, SW_HIDE);
            ShowWindow(self.code, SW_HIDE);
            caption(self.code, "");
            caption(self.route_title, "Перегляд зупинено");
            caption(
                self.route_hint,
                "Відкрийте перегляд і надішліть код тому, хто транслює.",
            );
            caption(self.receive_status, "");
            self.watch_error = false;
            repaint(self.hwnd);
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
                EnableWindow(self.source_window, 1);
                let message = if status.starts_with("Передаю") {
                    "Трансляцію зупинено"
                } else {
                    &status
                };
                self.send_error =
                    !status.starts_with("Передаю") && !status.starts_with("Підготовка");
                update_caption(self.send_status, message);
            } else {
                update_caption(self.send_status, &status);
            }
        }
        if let Some(viewer) = &mut self.viewer {
            let status = viewer.session.state.status();
            let elapsed = viewer.fps_sample.0.elapsed();
            if elapsed >= Duration::from_secs(1) {
                let frames = viewer.frames.decoded();
                viewer.decoded_fps = ((frames - viewer.fps_sample.1) as f64 / elapsed.as_secs_f64())
                    .round() as usize;
                viewer.fps_sample = (Instant::now(), frames);
            }
            let window_text = match &viewer.shown {
                Some(frame) if frame.received.elapsed() < Duration::from_secs(2) => {
                    update_caption(self.route_title, "Трансляція підключена");
                    update_caption(self.route_hint, &status);
                    format!(
                        "PaceCast · {}×{} · {} FPS",
                        frame.width, frame.height, viewer.decoded_fps
                    )
                }
                Some(_) => {
                    update_caption(self.route_title, "Очікую нові кадри");
                    update_caption(self.route_hint, &status);
                    "PaceCast · Чекаю на нові кадри".into()
                }
                None => {
                    let stopped = viewer.session.done();
                    update_caption(
                        self.route_title,
                        if stopped {
                            "Перегляд перервано"
                        } else {
                            "Очікую на друга"
                        },
                    );
                    let hint = if stopped || status.contains('\n') {
                        &status
                    } else {
                        "Надішліть код тому, хто транслює."
                    };
                    update_caption(self.route_hint, hint);
                    "PaceCast · Перегляд".into()
                }
            };
            if read(viewer.hwnd) != window_text {
                caption(viewer.hwnd, &window_text);
                let mut client = RECT::default();
                GetClientRect(viewer.hwnd, &mut client);
                client.bottom = self.theme.px(chrome::VIEW_HEADER);
                InvalidateRect(viewer.hwnd, &client, 0);
            }
        }
        self.updater
            .busy(self.sender.is_some() || self.viewer.is_some());
    }

    unsafe fn layout(&self) {
        let t = &self.theme;
        let geometry = HomeLayout::measure(self.hwnd, t);
        let l = &geometry.send;
        let r = &geometry.watch;
        let footer = geometry.footer();
        let pos = |hwnd, x, y, w, h| place(hwnd, t.rect(x, y, w, h));
        let edit = |hwnd, x, y, w| pos(hwnd, x + 9, y + 8, w - 18, 23);
        let half = (l.width - 6) / 2;
        let quality = l.width - 16;
        let first = quality * 31 / 100;
        let second = quality * 35 / 100;
        let third = quality - first - second;
        let ip = r.width - 96;
        let watch_width = (r.width - 8) * 54 / 100;
        self.chrome
            .layout(self.hwnd, t, geometry.width, chrome::HOME_HEADER);
        pos(
            self.update_status,
            geometry.width - chrome::BAND - 314,
            24,
            300,
            21,
        );
        pos(self.destination_label, l.x, 139, l.width, 18);
        edit(self.destination, l.x, 163, l.width);
        pos(self.source_label, l.x, 214, l.width, 18);
        pos(self.source_mode, l.x + 4, 241, half - 2, 31);
        pos(
            self.source_window,
            l.x + 4 + half,
            241,
            l.width - half - 8,
            31,
        );
        pos(self.monitor, l.x, 291, l.width, 215);
        for (index, (control, x, w, drop_height)) in [
            (self.resolution, l.x, first, 235),
            (self.fps, l.x + first + 8, second, 302),
            (self.bitrate, l.x + first + second + 16, third, 252),
        ]
        .into_iter()
        .enumerate()
        {
            pos(self.quality_labels[index], x, 342, w, 18);
            pos(control, x, 365, w, drop_height);
        }
        pos(self.share_audio, l.x, 413, l.width, 28);
        pos(self.send, l.x, footer + 11, 190, 38);
        pos(self.send_status, l.x, footer + 58, l.width, 35);

        pos(self.route_title, r.x + 55, 160, r.width - 67, 21);
        pos(self.route_hint, r.x + 55, 183, r.width - 67, 49);
        pos(self.address_label, r.x, 258, ip, 18);
        pos(self.port_label, r.x + ip + 8, 258, 88, 18);
        edit(self.address, r.x, 279, ip);
        edit(self.port, r.x + ip + 8, 279, 88);
        pos(self.vpn_hint, r.x, 331, r.width, 37);
        pos(self.code_label, r.x, 375, r.width, 18);
        edit(self.code, r.x, 398, r.width);
        pos(self.watch, r.x, footer + 11, watch_width, 38);
        pos(
            self.copy,
            r.x + watch_width + 8,
            footer + 11,
            r.width - watch_width - 8,
            38,
        );
        pos(self.receive_status, r.x, footer + 58, r.width, 35);
        repaint(self.hwnd);
    }

    unsafe fn paint(&self, dc: HDC) {
        let t = &self.theme;
        let c = &t.colors;
        let geometry = HomeLayout::measure(self.hwnd, t);
        let r = |x, y, w, h| t.rect(x, y, w, h);
        FillRect(dc, &r(0, 0, geometry.width, geometry.height), t.surface);
        fill(
            dc,
            &r(0, chrome::HOME_HEADER - 1, geometry.width, 1),
            c.line,
        );
        rounded(dc, r(28, 21, 20, 15), t.px(6), c.surface, c.accent);
        rounded(dc, r(20, 28, 20, 15), t.px(6), c.surface, c.accent);
        draw(
            dc,
            "PaceCast",
            t.brand,
            c.text,
            r(60, 13, 230, 41),
            DT_SINGLELINE | DT_VCENTER,
        );
        for (column, title) in [
            (&geometry.send, "Трансляція"),
            (&geometry.watch, "Перегляд"),
        ] {
            rounded(
                dc,
                r(column.x - 18, 82, column.width + 36, geometry.height - 98),
                t.px(19),
                c.panel,
                c.line,
            );
            draw(
                dc,
                title,
                t.heading,
                c.text,
                r(column.x, 99, column.width, 29),
                DT_SINGLELINE | DT_VCENTER,
            );
            fill(dc, &r(column.x, geometry.footer(), column.width, 1), c.line);
        }
        let l = &geometry.send;
        let w = &geometry.watch;
        let field = |handle, x, y, width| {
            rounded(
                dc,
                r(x, y, width, 38),
                t.px(13),
                c.field,
                if handle == GetFocus() {
                    c.accent
                } else {
                    c.line
                },
            )
        };
        field(self.destination, l.x, 163, l.width);
        rounded(dc, r(l.x, 237, l.width, 39), t.px(15), c.field, c.line);
        rounded(dc, r(w.x, 139, w.width, 102), t.px(15), c.field, c.line);
        let active = self.viewer.is_some();
        rounded(
            dc,
            r(w.x + 13, 160, 30, 30),
            t.px(12),
            if active { c.selected } else { c.field },
            c.line,
        );
        rounded(
            dc,
            r(w.x + 20, 170, 16, 10),
            t.px(4),
            if active { c.selected } else { c.field },
            if active { c.accent } else { c.muted },
        );
        let ip = w.width - 96;
        field(self.address, w.x, 279, ip);
        field(self.port, w.x + ip + 8, 279, 88);
        if active {
            field(self.code, w.x, 398, w.width);
        }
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
        let (width, height) = (theme.px(656), theme.px(480));
        let origin = chrome::origin(parent, width, height);
        let hwnd = CreateWindowExW(
            WS_EX_APPWINDOW,
            wide("PaceCastViewer").as_ptr(),
            wide("PaceCast · Перегляд").as_ptr(),
            chrome::WINDOW_STYLE,
            origin.x,
            origin.y,
            width,
            height,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        chrome::appearance(hwnd);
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
        let crop_button = controls.button("Кадрувати", CROP, RECT::default());
        let shape_control = controls.combo(
            crop::Shape::OPTIONS.iter().map(|entry| entry.0),
            SHAPE,
            0,
            RECT::default(),
        );
        let reset = controls.button("Скинути", RESET, RECT::default());
        let opacity_text = controls.text("", RECT::default());
        let opacity_handle = controls.slider(25, opacity);
        let volume_text = controls.text("", RECT::default());
        let volume_handle = controls.slider(0, volume);
        let chrome = Chrome::new(&controls);
        EnableWindow(crop_button, 0);
        EnableWindow(reset, 0);
        let viewer = Self {
            hwnd,
            chrome,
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
            first_paint: Cell::new(true),
            paint_failed: Cell::new(false),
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
                "Закріплено"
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
            &format!("Гучність {}%", if self.muted { 0 } else { value }),
        );
        value
    }

    unsafe fn area(&self, theme: &Theme) -> RECT {
        let mut rect = RECT::default();
        GetClientRect(self.hwnd, &mut rect);
        rect.top = theme.px(chrome::VIEW_HEADER + if rect.right < theme.px(577) { 88 } else { 50 });
        rect.bottom = rect
            .top
            .max(rect.bottom - theme.px(if rect.right < theme.px(455) { 65 } else { 42 }));
        rect
    }

    unsafe fn layout(&self, theme: &Theme) {
        let rect = self.area(theme);
        let width = theme.dip(rect.right);
        let levels = theme.dip(rect.bottom);
        let pos = |hwnd, x, y, w, h| place(hwnd, theme.rect(x, y, w, h));
        let toolbar = |hwnd, x, y, w, h| pos(hwnd, x, y + chrome::VIEW_HEADER, w, h);
        self.chrome
            .layout(self.hwnd, theme, width, chrome::VIEW_HEADER);
        toolbar(self.pin, 10, 8, 114, 34);
        toolbar(self.mute, 130, 8, 125, 34);
        let compact = width < 577;
        if compact {
            toolbar(self.crop_button, 10, 47, 88, 33);
            toolbar(self.shape_control, 104, 47, 120, 190);
            toolbar(self.reset, 230, 47, 66, 33);
        } else {
            toolbar(self.crop_button, 261, 8, 95, 34);
            toolbar(self.shape_control, 362, 8, 125, 190);
            toolbar(self.reset, 493, 8, 78, 34);
        }
        let vertical = width < 455;
        let span = if vertical {
            width - 24
        } else {
            (width - 45) / 2
        };
        for (index, (label, track)) in [
            (self.opacity_text, self.opacity),
            (self.volume_text, self.volume),
        ]
        .into_iter()
        .enumerate()
        {
            let x = if vertical || index == 0 {
                12
            } else {
                33 + span
            };
            let y = levels + if vertical { 6 + index as i32 * 27 } else { 9 };
            let label_width = 125;
            pos(label, x, y + 5, label_width, 20);
            pos(track, x + label_width + 5, y, span - label_width - 5, 24);
        }
        repaint(self.hwnd);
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
        let c = &theme.colors;
        if dirty.top < area.top {
            FillRect(
                dc,
                &RECT {
                    top: 0,
                    bottom: area.top,
                    ..area
                },
                theme.surface,
            );
            let header = theme.px(chrome::VIEW_HEADER);
            if dirty.top < header {
                draw(
                    dc,
                    &read(self.hwnd),
                    theme.label,
                    c.text,
                    RECT {
                        left: theme.px(14),
                        top: 0,
                        right: area.right - theme.px(chrome::BAND + 12),
                        bottom: header,
                    },
                    DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                fill(
                    dc,
                    &RECT {
                        top: header - 1,
                        bottom: header,
                        ..area
                    },
                    c.line,
                );
            }
            fill(
                dc,
                &RECT {
                    top: area.top - 1,
                    bottom: area.top,
                    ..area
                },
                c.line,
            );
        }
        if dirty.bottom > area.bottom {
            let mut client = RECT::default();
            GetClientRect(self.hwnd, &mut client);
            FillRect(
                dc,
                &RECT {
                    top: area.bottom,
                    ..client
                },
                theme.surface,
            );
            fill(
                dc,
                &RECT {
                    top: area.bottom,
                    bottom: area.bottom + 1,
                    ..client
                },
                c.line,
            );
        }
        if dirty.bottom <= area.top || dirty.top >= area.bottom {
            return;
        }
        let Some(frame) = &self.shown else {
            FillRect(dc, &area, theme.video);
            draw(
                dc,
                "Очікую трансляцію",
                theme.body,
                c.video_text,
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
        let drawn = StretchDIBits(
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
        if drawn == -1 {
            if !self.paint_failed.replace(true) {
                diagnostics::warn!(
                    "ui.render",
                    "session={} StretchDIBits failed",
                    self.session.state.log_id
                );
            }
        } else if drawn != 0 && (self.first_paint.replace(false) | self.paint_failed.replace(false))
        {
            diagnostics::info!(
                "ui.render",
                "session={} frame_drawn size={width}x{height} decode_to_draw_ms={}",
                self.session.state.log_id,
                frame.received.elapsed().as_millis()
            );
        }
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
            FillRect(dc, &hint, theme.panel);
            draw(
                dc,
                "Виділіть потрібну ділянку мишею",
                theme.body,
                c.text,
                hint,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
            );
            if let Some((first, last)) = self.drag {
                let mut outline = self.shape.selection(first, last, picture);
                let brush = CreateSolidBrush(c.crop);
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

unsafe fn place(hwnd: HWND, rect: RECT) {
    SetWindowPos(
        hwnd,
        null_mut(),
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        SWP_NOACTIVATE | SWP_NOZORDER,
    );
}

unsafe fn repaint(hwnd: HWND) {
    RedrawWindow(hwnd, null(), null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN);
}

#[repr(usize)]
enum Skin {
    Button = 1,
    Segment,
    Combo,
    Slider,
    Edit,
    Checkbox,
}

unsafe fn skin(hwnd: HWND, kind: Skin) {
    SetWindowSubclass(hwnd, Some(skin_proc), 1, kind as usize);
}

unsafe fn hovered(hwnd: HWND) -> bool {
    let mut point = POINT::default();
    GetCursorPos(&mut point) != 0 && WindowFromPoint(point) == hwnd
}

unsafe fn combo_text(hwnd: HWND, index: usize) -> String {
    let length = SendMessageW(hwnd, CB_GETLBTEXTLEN, index, 0);
    if length < 0 {
        return String::new();
    }
    let mut buffer = vec![0u16; length as usize + 1];
    let copied = SendMessageW(hwnd, CB_GETLBTEXT, index, buffer.as_mut_ptr() as LPARAM);
    String::from_utf16_lossy(&buffer[..copied.max(0) as usize])
}

unsafe fn focus_rect(dc: HDC, mut rect: RECT, present: bool) {
    if present {
        InflateRect(&mut rect, -3, -3);
        DrawFocusRect(dc, &rect);
    }
}

unsafe fn paint_control(hwnd: HWND, dc: HDC, rect: RECT, kind: usize, app: &App) {
    let t = &app.theme;
    let c = &t.colors;
    let enabled = GetWindowLongPtrW(hwnd, GWL_STYLE) & WS_DISABLED as isize == 0;
    let focused = GetFocus() == hwnd;
    let hot = enabled && hovered(hwnd);
    let text_color = if !enabled { c.muted } else { c.text };
    let radius = t.px(13);
    if kind == Skin::Checkbox as usize {
        FillRect(dc, &rect, t.panel);
        let checked = SendMessageW(hwnd, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT;
        let top = (rect.bottom - t.px(17)) / 2;
        let box_rect = RECT {
            left: 0,
            top,
            right: t.px(17),
            bottom: top + t.px(17),
        };
        rounded(
            dc,
            box_rect,
            t.px(4),
            if checked { c.accent } else { c.field },
            if checked || hot { c.accent } else { c.line },
        );
        if checked {
            let pen = CreatePen(PS_SOLID, t.px(2), c.on_accent);
            let old = SelectObject(dc, pen);
            MoveToEx(dc, t.px(4), top + t.px(8), null_mut());
            LineTo(dc, t.px(7), top + t.px(11));
            LineTo(dc, t.px(13), top + t.px(5));
            SelectObject(dc, old);
            DeleteObject(pen);
        }
        draw(
            dc,
            &read(hwnd),
            t.body,
            text_color,
            RECT {
                left: t.px(24),
                ..rect
            },
            DT_VCENTER | DT_SINGLELINE,
        );
        focus_rect(dc, rect, focused);
    } else if kind == Skin::Segment as usize {
        FillRect(dc, &rect, t.field);
        let checked = SendMessageW(hwnd, BM_GETCHECK, 0, 0) == BST_CHECKED as LRESULT;
        if checked || hot {
            rounded(
                dc,
                rect,
                radius,
                c.selected,
                if checked { c.accent } else { c.line },
            );
        }
        draw(
            dc,
            &read(hwnd),
            if checked { t.label } else { t.body },
            text_color,
            rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
        );
        focus_rect(dc, rect, focused);
    } else if kind == Skin::Combo as usize {
        FillRect(
            dc,
            &rect,
            if GetParent(hwnd) == app.hwnd {
                t.panel
            } else {
                t.surface
            },
        );
        let open = SendMessageW(hwnd, CB_GETDROPPEDSTATE, 0, 0) != 0;
        rounded(
            dc,
            rect,
            radius,
            if hot { c.selected } else { c.field },
            if focused || open { c.accent } else { c.line },
        );
        let selected = SendMessageW(hwnd, CB_GETCURSEL, 0, 0);
        let text = if selected < 0 {
            String::new()
        } else {
            combo_text(hwnd, selected as usize)
        };
        let label = RECT {
            left: rect.left + t.px(10),
            right: rect.right - t.px(24),
            ..rect
        };
        draw(
            dc,
            &text,
            t.body,
            text_color,
            label,
            DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        );
        let pen = CreatePen(PS_SOLID, t.px(1).max(1), text_color);
        let old = SelectObject(dc, pen);
        let x = rect.right - t.px(12);
        let y = (rect.top + rect.bottom) / 2;
        MoveToEx(dc, x - t.px(4), y - t.px(2), null_mut());
        LineTo(dc, x, y + t.px(2));
        LineTo(dc, x + t.px(4), y - t.px(2));
        SelectObject(dc, old);
        DeleteObject(pen);
    } else if kind == Skin::Slider as usize {
        FillRect(dc, &rect, t.surface);
        let mut bar = RECT::default();
        let mut thumb = RECT::default();
        SendMessageW(
            hwnd,
            TBM_GETCHANNELRECT,
            0,
            (&mut bar as *mut RECT) as LPARAM,
        );
        SendMessageW(
            hwnd,
            TBM_GETTHUMBRECT,
            0,
            (&mut thumb as *mut RECT) as LPARAM,
        );
        let width = t.px(10);
        let mid_y = (rect.top + rect.bottom) / 2;
        let mid_x = (thumb.left + thumb.right) / 2;
        let track = RECT {
            top: mid_y - t.px(2),
            bottom: mid_y + t.px(2),
            ..bar
        };
        rounded(dc, track, t.px(4), c.line, c.line);
        rounded(
            dc,
            RECT {
                right: mid_x,
                ..track
            },
            t.px(4),
            c.accent,
            c.accent,
        );
        rounded(
            dc,
            RECT {
                left: mid_x - width,
                top: mid_y - width,
                right: mid_x + width,
                bottom: mid_y + width,
            },
            2 * width,
            c.accent,
            c.accent,
        );
        focus_rect(dc, rect, focused);
    }
}

unsafe extern "system" fn skin_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    kind: usize,
) -> LRESULT {
    if kind == Skin::Edit as usize && matches!(msg, WM_PAINT | WM_PRINTCLIENT) {
        let result = DefSubclassProc(hwnd, msg, w, l);
        if GetWindowTextLengthW(hwnd) == 0 {
            APP.with(|state| {
                let Ok(state) = state.try_borrow() else {
                    return;
                };
                let Some(app) = state.as_ref() else {
                    return;
                };
                let text = match GetDlgCtrlID(hwnd) as usize {
                    DESTINATION => "Вставте код запрошення",
                    ADDRESS => "IP-адреса",
                    PORT => "UDP",
                    _ => return,
                };
                let dc = if msg == WM_PAINT {
                    GetDC(hwnd)
                } else {
                    w as HDC
                };
                let mut rect = RECT::default();
                GetClientRect(hwnd, &mut rect);
                draw(
                    dc,
                    text,
                    app.theme.body,
                    app.theme.colors.muted,
                    rect,
                    DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                );
                if msg == WM_PAINT {
                    ReleaseDC(hwnd, dc);
                }
            });
        }
        return result;
    }
    if !matches!(kind, n if n == Skin::Button as usize || n == Skin::Edit as usize) {
        if msg == WM_ERASEBKGND {
            return 1;
        }
        if msg == WM_PRINTCLIENT {
            let painted = APP.with(|state| {
                let Ok(state) = state.try_borrow() else {
                    return false;
                };
                let Some(app) = state.as_ref() else {
                    return false;
                };
                let mut rect = RECT::default();
                GetClientRect(hwnd, &mut rect);
                paint_control(hwnd, w as HDC, rect, kind, app);
                true
            });
            if painted {
                return 0;
            }
        }
        if msg == WM_PAINT {
            let painted = APP.with(|state| {
                let Ok(state) = state.try_borrow() else {
                    return false;
                };
                let Some(app) = state.as_ref() else {
                    return false;
                };
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut rect = RECT::default();
                GetClientRect(hwnd, &mut rect);
                paint_control(hwnd, dc, rect, kind, app);
                EndPaint(hwnd, &paint);
                true
            });
            if painted {
                return 0;
            }
        }
    }
    if msg == WM_NCDESTROY {
        RemoveWindowSubclass(hwnd, Some(skin_proc), id);
    }
    let result = DefSubclassProc(hwnd, msg, w, l);
    if msg == WM_MOUSEMOVE {
        TrackMouseEvent(&mut TRACKMOUSEEVENT {
            cbSize: mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        });
    }
    if matches!(
        msg,
        WM_MOUSEMOVE
            | WM_MOUSELEAVE
            | WM_SETFOCUS
            | WM_KILLFOCUS
            | WM_KEYDOWN
            | WM_LBUTTONDOWN
            | WM_LBUTTONUP
            | WM_ENABLE
            | BM_SETCHECK
            | CB_SETCURSEL
            | TBM_SETPOS
    ) {
        InvalidateRect(hwnd, null(), 0);
    }
    result
}

unsafe fn draw_control(item: &DRAWITEMSTRUCT, app: &App) {
    let t = &app.theme;
    let c = &t.colors;
    if item.CtlType == ODT_COMBOBOX {
        let selected = item.itemState & ODS_SELECTED != 0;
        fill(
            item.hDC,
            &item.rcItem,
            if selected { c.accent } else { c.field },
        );
        if item.itemID != u32::MAX {
            let rect = RECT {
                left: item.rcItem.left + t.px(9),
                right: item.rcItem.right - t.px(6),
                ..item.rcItem
            };
            draw(
                item.hDC,
                &combo_text(item.hwndItem, item.itemID as usize),
                t.body,
                if selected { c.on_accent } else { c.text },
                rect,
                DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
        return;
    }
    if item.CtlType != ODT_BUTTON {
        return;
    }
    if chrome::is_button(item.CtlID as usize) {
        chrome::draw_button(item, t);
        return;
    }
    let disabled = item.itemState & ODS_DISABLED != 0;
    let feedback = item.itemState & ODS_SELECTED != 0 || hovered(item.hwndItem);
    let id = item.CtlID as usize;
    let active = app.viewer.as_ref().is_some_and(|v| {
        (id == PIN && v.pinned) || (id == CROP && v.selecting) || (id == MUTE && v.muted)
    });
    let primary = !disabled && matches!(id, SEND | WATCH);
    let (body, border, text) = if primary {
        (
            c.accent,
            if feedback { c.text } else { c.accent },
            c.on_accent,
        )
    } else if !disabled && (active || feedback) {
        (c.selected, if active { c.accent } else { c.line }, c.text)
    } else {
        (c.field, c.line, if disabled { c.muted } else { c.text })
    };
    FillRect(
        item.hDC,
        &item.rcItem,
        if GetParent(item.hwndItem) == app.hwnd {
            t.panel
        } else {
            t.surface
        },
    );
    rounded(item.hDC, item.rcItem, t.px(13), body, border);
    let rect = RECT {
        left: item.rcItem.left + t.px(5),
        right: item.rcItem.right - t.px(5),
        ..item.rcItem
    };
    draw(
        item.hDC,
        &read(item.hwndItem),
        if primary { t.body } else { t.label },
        text,
        rect,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
    );
    focus_rect(item.hDC, item.rcItem, item.itemState & ODS_FOCUS != 0);
}

unsafe fn dispatch(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM, home: bool) -> Option<LRESULT> {
    let header = if home {
        chrome::HOME_HEADER
    } else {
        chrome::VIEW_HEADER
    };
    if let Some(result) = chrome::nonclient(hwnd, msg, w, l, header) {
        return Some(result);
    }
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
    if msg == WM_PRINTCLIENT {
        return APP.with(|state| {
            let state = state.try_borrow().ok()?;
            let app = state.as_ref()?;
            if home {
                app.paint(w as HDC);
            } else {
                let viewer = app.viewer.as_ref()?;
                let mut client = RECT::default();
                GetClientRect(hwnd, &mut client);
                viewer.paint(w as HDC, &app.theme, client);
            }
            Some(0)
        });
    }
    if msg == WM_ERASEBKGND {
        return Some(1);
    }
    if msg == WM_DRAWITEM {
        return APP.with(|app| {
            let app = app.try_borrow().ok()?;
            let app = app.as_ref()?;
            draw_control(&*(l as *const DRAWITEMSTRUCT), app);
            Some(1)
        });
    }
    if matches!(
        msg,
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT | WM_CTLCOLORBTN | WM_CTLCOLORLISTBOX
    ) {
        let c = PALETTE.with(Cell::get)?;
        let dc = w as HDC;
        let control = l as HWND;
        let id = GetDlgCtrlID(control) as usize;
        let input = matches!(msg, WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX)
            || matches!(id, DESTINATION | ADDRESS | PORT | CODE);
        let surface = if input || matches!(id, ROUTE_TITLE | ROUTE_HINT) {
            c.field
        } else if home && id != UPDATE_STATUS {
            c.panel
        } else {
            c.surface
        };
        let error = APP.with(|state| {
            state.try_borrow().ok().is_some_and(|state| {
                state.as_ref().is_some_and(|app| {
                    (control == app.send_status && app.send_error)
                        || (control == app.receive_status && app.watch_error)
                })
            })
        });
        let text = if error {
            c.danger
        } else if input || id == ROUTE_TITLE || msg == WM_CTLCOLORBTN {
            c.text
        } else {
            c.muted
        };
        SetTextColor(dc, text);
        SetBkColor(dc, surface);
        SetDCBrushColor(dc, surface);
        SetBkMode(
            dc,
            if input {
                OPAQUE as i32
            } else {
                TRANSPARENT as i32
            },
        );
        return Some(GetStockObject(DC_BRUSH) as LRESULT);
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
            | WM_THEMECHANGED
            | WM_SETTINGCHANGE
            | WM_SYSCOLORCHANGE
    ) {
        return None;
    }
    APP.with(|state| {
        let mut state = state.try_borrow_mut().ok()?;
        let app = state.as_mut()?;
        match msg {
            WM_COMMAND => {
                let id = w & 0xffff;
                if chrome::is_button(id) && (w >> 16) == BN_CLICKED as WPARAM {
                    chrome::command(hwnd, id);
                    return Some(0);
                }
                if let Err(error) = app.action(id, (w >> 16) & 0xffff) {
                    let stage = match id {
                        SEND => "ui.start_sender",
                        WATCH => "ui.open_viewer",
                        COPY => "ui.copy_invitation",
                        _ => "ui.action",
                    };
                    diagnostics::error!(stage, "{error:#}");
                    let status = if matches!(id, COPY | WATCH) {
                        app.watch_error = true;
                        app.receive_status
                    } else {
                        app.send_error = true;
                        app.send_status
                    };
                    caption(status, &error.to_string());
                }
            }
            WM_TIMER if home => {
                if w == 2 {
                    caption(app.copy, "Копіювати код");
                    if !app.watch_error {
                        caption(app.receive_status, "");
                    }
                    KillTimer(hwnd, 2);
                } else {
                    app.tick();
                }
            }
            WM_GETMINMAXINFO => {
                let info = &mut *(l as *mut MINMAXINFO);
                chrome::work_area(hwnd, info);
                if home {
                    info.ptMinTrackSize = POINT {
                        x: app.theme.px(MIN_HOME_WIDTH),
                        y: app.theme.px(H),
                    };
                } else {
                    info.ptMinTrackSize = POINT {
                        x: app.theme.px(320),
                        y: app.theme.px(270),
                    };
                }
            }
            WM_SIZE if w != SIZE_MINIMIZED as WPARAM => {
                if home {
                    app.layout();
                } else if let Some(viewer) = &app.viewer {
                    viewer.layout(&app.theme);
                }
            }
            WM_THEMECHANGED | WM_SETTINGCHANGE | WM_SYSCOLORCHANGE if home => {
                if app.theme.refresh() {
                    PALETTE.with(|palette| palette.set(Some(app.theme.colors)));
                    repaint(hwnd);
                    if let Some(viewer) = &app.viewer {
                        repaint(viewer.hwnd);
                    }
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
                    diagnostics::error!("update.stage", "{error:#}");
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
        diagnostics::error!("ui.startup", "{error:#}");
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
    let theme = Theme::new(GetDpiForSystem().max(96) as i32);
    PALETTE.with(|palette| palette.set(Some(theme.colors)));
    let (width, height) = (theme.px(W), theme.px(H));
    let origin = chrome::origin(null_mut(), width, height);
    let hwnd = CreateWindowExW(
        WS_EX_APPWINDOW,
        wide("PaceCastHome").as_ptr(),
        wide("PaceCast").as_ptr(),
        chrome::WINDOW_STYLE,
        origin.x,
        origin.y,
        width,
        height,
        null_mut(),
        null_mut(),
        instance,
        null::<c_void>(),
    );
    if hwnd.is_null() {
        return Err(std::io::Error::last_os_error().into());
    }
    chrome::appearance(hwnd);
    let app = App::new(hwnd, instance, theme);
    APP.with(|state| {
        let mut state = state.borrow_mut();
        *state = Some(app);
        state.as_ref().unwrap().layout();
    });
    ShowWindow(hwnd, SW_SHOWNORMAL);
    SetTimer(hwnd, 1, 200, None);
    let mut event = MSG::default();
    while GetMessageW(&mut event, null_mut(), 0, 0) > 0 {
        let root = GetAncestor(event.hwnd, GA_ROOT);
        if !root.is_null()
            && event.message == WM_SYSKEYDOWN
            && event.wParam == VK_F4 as WPARAM
            && event.lParam & (1 << 29) != 0
        {
            chrome::command(root, chrome::CLOSE);
            continue;
        }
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
