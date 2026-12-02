use std::ffi::OsString;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, UdpSocket};
use std::os::windows::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use crossbeam_channel::{bounded, Sender};
use windows::Win32::Graphics::Dxgi::{
    Common::DXGI_MODE_ROTATION_IDENTITY, CreateDXGIFactory1, IDXGIFactory1,
};
use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Threading::{GetCurrentProcessId, CREATE_NO_WINDOW};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::{audio, wire};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    width: u16,
    height: u16,
    pub fps: u16,
    kbps: u32,
}

pub const RESOLUTIONS: [(&str, u16, u16); 6] = [
    ("360p", 640, 360),
    ("540p", 960, 540),
    ("720p", 1280, 720),
    ("1080p", 1920, 1080),
    ("1440p", 2560, 1440),
    ("2160p (4K)", 3840, 2160),
];
pub const FRAME_RATES: [u16; 13] = [30, 60, 90, 120, 144, 165, 180, 200, 240, 260, 300, 360, 0];
pub const BITRATES: [(&str, u32); 11] = [
    ("Авто", 0),
    ("1,5 Мбіт/с", 1500),
    ("3 Мбіт/с", 3000),
    ("5 Мбіт/с", 5000),
    ("8 Мбіт/с", 8000),
    ("12 Мбіт/с", 12000),
    ("18 Мбіт/с", 18000),
    ("25 Мбіт/с", 25000),
    ("40 Мбіт/с", 40000),
    ("60 Мбіт/с", 60000),
    ("90 Мбіт/с", 90000),
];

impl Quality {
    pub fn index(resolution: usize, fps: usize, bitrate: usize) -> usize {
        (resolution * FRAME_RATES.len() + fps) * BITRATES.len() + bitrate
    }

    fn from_index(index: usize) -> Self {
        let bitrate = BITRATES[index % BITRATES.len()].1;
        let mode = index / BITRATES.len();
        let fps = FRAME_RATES[mode % FRAME_RATES.len()];
        let (_, width, height) = RESOLUTIONS[mode / FRAME_RATES.len()];
        Self {
            width,
            height,
            fps,
            kbps: bitrate,
        }
    }

    fn bitrate(self, refresh: u16) -> u32 {
        if self.kbps != 0 {
            return self.kbps;
        }
        let fps = if self.fps == 0 { refresh } else { self.fps };
        let pixels = f64::from(self.width) * f64::from(self.height);
        (8000.0 * (pixels / (1920.0 * 1080.0)).powf(0.75) * (f64::from(fps) / 60.0).sqrt())
            .clamp(900.0, 90_000.0)
            .round() as u32
    }
}

#[derive(Clone)]
pub struct Source {
    pub name: String,
    target: Target,
    bounds: RECT,
    output: Option<Output>,
    refresh: u16,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Display(usize),
    Desktop,
    Window(usize, u32),
}

#[derive(Clone, Copy)]
struct Output {
    adapter: u32,
    index: u32,
    vendor: u32,
    upright: bool,
}

fn monitors() -> Vec<Source> {
    unsafe extern "system" fn visit(
        handle: HMONITOR,
        _: HDC,
        rect: *mut RECT,
        data: LPARAM,
    ) -> i32 {
        let screens = &mut *(data as *mut Vec<(usize, Source, bool)>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let _ = GetMonitorInfoW(handle, &mut info.monitorInfo);
        let mut mode = DEVMODEW {
            dmSize: std::mem::size_of::<DEVMODEW>() as u16,
            ..DEVMODEW::default()
        };
        let valid = EnumDisplaySettingsW(info.szDevice.as_ptr(), ENUM_CURRENT_SETTINGS, &mut mode)
            != 0
            && (24..=1000).contains(&mode.dmDisplayFrequency);
        let name = String::from_utf16_lossy(&info.szDevice);
        screens.push((
            handle as usize,
            Source {
                name: name
                    .trim_matches('\0')
                    .trim_start_matches(r"\\.\")
                    .to_owned(),
                bounds: *rect,
                target: Target::Display(handle as usize),
                output: None,
                refresh: if valid {
                    mode.dmDisplayFrequency as u16
                } else {
                    60
                },
            },
            info.monitorInfo.dwFlags & 1 != 0,
        ));
        1
    }
    let mut screens = Vec::<(usize, Source, bool)>::new();
    unsafe {
        EnumDisplayMonitors(
            std::ptr::null_mut(),
            std::ptr::null(),
            Some(visit),
            &mut screens as *mut _ as LPARAM,
        );
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            for (adapter_index, adapter) in (0..)
                .map_while(|i| factory.EnumAdapters1(i).ok())
                .enumerate()
            {
                let vendor = adapter.GetDesc1().map(|desc| desc.VendorId).unwrap_or(0);
                for (index, output) in (0..).map_while(|i| adapter.EnumOutputs(i).ok()).enumerate()
                {
                    if let Ok(desc) = output.GetDesc() {
                        if let Some((_, screen, _)) = screens
                            .iter_mut()
                            .find(|entry| entry.0 == desc.Monitor.0 as usize)
                        {
                            screen.output = Some(Output {
                                adapter: adapter_index as u32,
                                index: index as u32,
                                vendor,
                                upright: desc.Rotation == DXGI_MODE_ROTATION_IDENTITY,
                            });
                        }
                    }
                }
            }
        }
    }
    screens.sort_by_key(|entry| !entry.2);
    screens
        .into_iter()
        .map(|(_, mut screen, primary)| {
            let (width, height) = screen.size();
            let main = if primary { " · основний" } else { "" };
            screen.name = format!(
                "Монітор {} · {width}×{height}{main}",
                screen.name.trim_start_matches("DISPLAY")
            );
            screen
        })
        .collect()
}

pub fn desktop_sources() -> Vec<Source> {
    let mut displays = monitors();
    if displays.len() > 1 {
        let mut combined = displays[0].clone();
        combined.name = "Усі монітори".into();
        combined.target = Target::Desktop;
        for display in &displays[1..] {
            combined.refresh = combined.refresh.max(display.refresh);
            combined.bounds.left = combined.bounds.left.min(display.bounds.left);
            combined.bounds.top = combined.bounds.top.min(display.bounds.top);
            combined.bounds.right = combined.bounds.right.max(display.bounds.right);
            combined.bounds.bottom = combined.bounds.bottom.max(display.bounds.bottom);
        }
        displays.push(combined);
    }
    displays
}

pub fn window_sources() -> Vec<Source> {
    struct Enumeration {
        displays: Vec<Source>,
        windows: Vec<Source>,
    }
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> i32 {
        let entry = &mut *(data as *mut Enumeration);
        if IsWindowVisible(hwnd) == 0 || IsIconic(hwnd) != 0 || !GetWindow(hwnd, GW_OWNER).is_null()
        {
            return 1;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(hwnd, &mut pid);
        if pid == 0 || pid == GetCurrentProcessId() || hwnd == GetShellWindow() {
            return 1;
        }
        let mut title = [0; 512];
        let len = GetWindowTextW(hwnd, title.as_mut_ptr(), title.len() as i32);
        if len == 0 {
            return 1;
        }
        let mut cloaked = 0u32;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED as u32,
            (&mut cloaked as *mut u32).cast(),
            4,
        );
        if cloaked != 0 {
            return 1;
        }
        let mut bounds = RECT::default();
        let result = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS as u32,
            (&mut bounds as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        );
        if result < 0 && GetWindowRect(hwnd, &mut bounds) == 0 {
            return 1;
        }
        if bounds.right - bounds.left < 64 || bounds.bottom - bounds.top < 64 {
            return 1;
        }
        let display = Target::Display(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) as usize);
        let display = entry
            .displays
            .iter()
            .find(|source| source.target == display);
        let title = String::from_utf16_lossy(&title[..len as usize]);
        entry.windows.push(Source {
            name: format!("Вікно · {title}"),
            target: Target::Window(hwnd as usize, pid),
            bounds,
            output: display.and_then(|source| source.output),
            refresh: display.map_or(60, |source| source.refresh),
        });
        1
    }
    let mut entry = Enumeration {
        displays: monitors(),
        windows: Vec::new(),
    };
    unsafe { EnumWindows(Some(visit), &mut entry as *mut _ as LPARAM) };
    entry.windows.sort_by(|a, b| a.name.cmp(&b.name));
    entry.windows
}

impl Source {
    pub fn same_target(&self, other: &Self) -> bool {
        self.target == other.target
    }

    fn validate(&self) -> Result<()> {
        if let Target::Window(raw, expected) = self.target {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(raw as HWND, &mut pid) };
            if pid != expected {
                bail!("Вікно закрито. Виберіть джерело ще раз");
            }
        }
        Ok(())
    }

    fn size(&self) -> (i32, i32) {
        (
            self.bounds.right - self.bounds.left,
            self.bounds.bottom - self.bounds.top,
        )
    }

    fn dimensions(&self, quality: &Quality) -> (u16, u16) {
        let (width, height) = self.size();
        let scale = (f64::from(quality.width) / f64::from(width))
            .min(f64::from(quality.height) / f64::from(height))
            .min(1.0);
        let even = |n| ((f64::from(n) * scale).round() as u16 & !1).max(2);
        (even(width), even(height))
    }
}

#[derive(Default)]
pub struct Frames {
    newest: Mutex<Option<Frame>>,
    spare: Mutex<Option<Vec<u8>>>,
    decoded: AtomicUsize,
}

pub struct Frame {
    pub width: u16,
    pub height: u16,
    pub pixels: Vec<u8>,
    pub received: Instant,
}

impl Frames {
    pub fn take(&self) -> Option<Frame> {
        self.newest.lock().unwrap().take()
    }

    pub fn recycle(&self, pixels: Vec<u8>) {
        *self.spare.lock().unwrap() = Some(pixels);
    }

    pub fn decoded(&self) -> usize {
        self.decoded.load(Relaxed)
    }

    fn publish(&self, frame: Frame) -> (bool, Vec<u8>) {
        self.decoded.fetch_add(1, Relaxed);
        let previous = self.newest.lock().unwrap().replace(frame);
        match previous {
            Some(previous) => (false, previous.pixels),
            None => (true, self.spare.lock().unwrap().take().unwrap_or_default()),
        }
    }
}

pub type Notify = Arc<dyn Fn() + Send + Sync>;

pub struct State {
    pub running: AtomicBool,
    pub quality: AtomicUsize,
    pub broadcast_audio: AtomicBool,
    pub volume: AtomicU8,
    status: Mutex<String>,
    audio_status: Mutex<String>,
}

impl State {
    fn new(quality: usize, broadcast_audio: bool, volume: u8, status: &str) -> Arc<Self> {
        Arc::new(Self {
            running: true.into(),
            quality: quality.into(),
            broadcast_audio: broadcast_audio.into(),
            volume: volume.into(),
            status: Mutex::new(status.into()),
            audio_status: Mutex::new(String::new()),
        })
    }

    fn set_status(&self, message: impl Into<String>) {
        *self.status.lock().unwrap() = message.into();
    }

    fn audio_error(&self, error: anyhow::Error) {
        *self.audio_status.lock().unwrap() = format!("Звук недоступний ({error})");
    }

    pub fn status(&self) -> String {
        let audio = self.audio_status.lock().unwrap();
        let status = self.status.lock().unwrap().clone();
        if audio.is_empty() {
            status
        } else {
            format!("{status}\r\n{audio}")
        }
    }

    pub fn stop(&self) {
        self.running.store(false, Relaxed);
    }
}

pub struct Session {
    pub state: Arc<State>,
    worker: Option<JoinHandle<()>>,
}

impl Session {
    pub fn done(&self) -> bool {
        self.worker.as_ref().is_none_or(JoinHandle::is_finished)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.state.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn ffmpeg() -> Command {
    let executable = std::env::current_exe()
        .ok()
        .map(|path| path.with_file_name("ffmpeg.exe"))
        .filter(|path| path.is_file())
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA")
                .map(std::path::PathBuf::from)
                .map(|base| base.join(r"Microsoft\WinGet\Links\ffmpeg.exe"))
                .filter(|path| path.is_file())
        })
        .map(|path| path.into_os_string())
        .unwrap_or_else(|| OsString::from("ffmpeg.exe"));
    let mut command = Command::new(executable);
    command
        .creation_flags(CREATE_NO_WINDOW)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-filter_threads",
            "2",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

pub fn check_ffmpeg() -> Result<()> {
    let output = ffmpeg()
        .arg("-version")
        .output()
        .context("Потрібен FFmpeg. Додайте ffmpeg.exe поруч із PaceCast або в PATH")?;
    if !output.status.success() {
        bail!("Не вдалося запустити FFmpeg");
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Encoder {
    Nvidia,
    Amd,
    Intel,
    Software,
}

impl Encoder {
    fn for_vendor(vendor: u32) -> Option<Self> {
        match vendor {
            0x10de => Some(Self::Nvidia),
            0x1002 => Some(Self::Amd),
            0x8086 => Some(Self::Intel),
            _ => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVENC",
            Self::Amd => "AMF",
            Self::Intel => "Quick Sync",
            Self::Software => "x264",
        }
    }

    fn args(self) -> &'static [&'static str] {
        match self {
            Self::Nvidia => &[
                "-c:v",
                "h264_nvenc",
                "-preset",
                "p1",
                "-tune",
                "ull",
                "-zerolatency",
                "1",
                "-delay",
                "0",
                "-rc",
                "cbr",
                "-rc-lookahead",
                "0",
                "-cbr_padding",
                "0",
            ],
            Self::Amd => &[
                "-c:v",
                "h264_amf",
                "-usage",
                "ultralowlatency",
                "-quality",
                "speed",
                "-preanalysis",
                "0",
                "-rc",
                "cbr",
            ],
            Self::Intel => &[
                "-c:v",
                "h264_qsv",
                "-preset",
                "veryfast",
                "-async_depth",
                "1",
                "-look_ahead",
                "0",
                "-low_delay_brc",
                "1",
            ],
            Self::Software => &[
                "-c:v",
                "libx264",
                "-threads:v",
                "4",
                "-preset",
                "ultrafast",
                "-tune",
                "zerolatency",
                "-x264-params",
                "repeat-headers=1:scenecut=0",
            ],
        }
    }
}

#[derive(Clone, Copy)]
struct Mode {
    capture: Capture,
    encoder: Encoder,
}

#[derive(Clone, Copy)]
enum Capture {
    Wgc,
    Dxgi(Output),
    Gdi,
}

impl Capture {
    fn label(self) -> &'static str {
        match self {
            Self::Wgc => "WGC",
            Self::Dxgi(_) => "DXGI",
            Self::Gdi => "GDI",
        }
    }
}

fn modes(screen: &Source) -> Vec<Mode> {
    let mut captures = Vec::new();
    if screen.target != Target::Desktop {
        captures.push(Capture::Wgc);
    }
    if matches!(screen.target, Target::Display(_)) {
        if let Some(output) = screen.output.filter(|output| output.upright) {
            captures.push(Capture::Dxgi(output));
        }
    }
    captures.push(Capture::Gdi);
    let mut modes = Vec::with_capacity(captures.len() * 2);
    let hardware = screen
        .output
        .and_then(|output| Encoder::for_vendor(output.vendor));
    for capture in captures {
        if let Some(encoder) = hardware {
            modes.push(Mode { capture, encoder });
        }
        modes.push(Mode {
            capture,
            encoder: Encoder::Software,
        });
    }
    modes
}

fn frame_ceiling(screen: &Source, capture: Capture, quality: &Quality, dims: (u16, u16)) -> u16 {
    if quality.fps != 0 {
        return quality.fps;
    }
    if matches!(screen.target, Target::Window(..)) && matches!(capture, Capture::Wgc) {
        // WGC accepts at most 1000 FPS. Also keep its advertised rate within H.264 Level 6.2.
        let macroblocks = u32::from(dims.0).div_ceil(16) * u32::from(dims.1).div_ceil(16);
        return (16_711_680 / macroblocks).min(1000) as u16;
    }
    screen.refresh
}

fn wgc_has_dup_frames() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        ffmpeg()
            .args(["-h", "filter=gfxcapture"])
            .output()
            .ok()
            .is_some_and(|result| String::from_utf8_lossy(&result.stdout).contains("dup_frames"))
    })
}

fn encode(screen: &Source, mode: Mode, quality: &Quality, dims: (u16, u16)) -> Command {
    let mut cmd = ffmpeg();
    let (w, h) = dims;
    let ceiling = frame_ceiling(screen, mode.capture, quality, dims);
    let fps = ceiling.to_string();
    let cpu_format = match mode.encoder {
        Encoder::Software => "yuv420p",
        _ => "nv12",
    };
    let cpu_scale = format!("scale={w}:{h}:flags=fast_bilinear,format={cpu_format},setsar=1");
    if !matches!(mode.capture, Capture::Gdi) {
        let capture = match mode.capture {
            Capture::Wgc => {
                let target = match screen.target {
                    Target::Display(handle) => format!("hmonitor={handle}"),
                    Target::Window(handle, _) => format!("hwnd={handle}"),
                    Target::Desktop => unreachable!(),
                };
                let duplicates = if quality.fps == 0 && wgc_has_dup_frames() {
                    ":dup_frames=0"
                } else {
                    ""
                };
                format!("gfxcapture={target}:max_framerate={fps}:width={w}:height={h}:resize_mode=scale_aspect{duplicates}")
            }
            Capture::Dxgi(output) => format!(
                "ddagrab=output_idx={}:framerate={fps}:draw_mouse=1:dup_frames={}",
                output.index,
                u8::from(quality.fps != 0),
            ),
            Capture::Gdi => unreachable!(),
        };
        let filters = match mode.encoder {
            Encoder::Nvidia | Encoder::Amd if matches!(mode.capture, Capture::Wgc) => capture,
            Encoder::Nvidia | Encoder::Amd => {
                format!("{capture},scale_d3d11=width={w}:height={h}:format=nv12")
            }
            Encoder::Software if matches!(mode.capture, Capture::Wgc) => {
                format!("{capture},hwdownload,format=bgra,format=yuv420p,setsar=1")
            }
            _ => format!("{capture},hwdownload,format=bgra,{cpu_scale}"),
        };
        if let Some(output) = screen.output {
            cmd.args([
                "-init_hw_device",
                &format!("d3d11va=capture:{}", output.adapter),
                "-filter_hw_device",
                "capture",
            ]);
        }
        cmd.args(["-filter_complex_threads", "2", "-filter_complex", &filters]);
    } else {
        cmd.args(["-f", "gdigrab", "-framerate", &fps, "-draw_mouse", "1"]);
        match screen.target {
            Target::Display(_) | Target::Desktop => {
                let (width, height) = screen.size();
                cmd.args([
                    "-offset_x",
                    &screen.bounds.left.to_string(),
                    "-offset_y",
                    &screen.bounds.top.to_string(),
                    "-video_size",
                    &format!("{width}x{height}"),
                    "-i",
                    "desktop",
                ]);
            }
            Target::Window(handle, _) => {
                cmd.args(["-i", &format!("hwnd={handle}")]);
            }
        }
        cmd.args(["-vf", &cpu_scale]);
    }
    cmd.args(mode.encoder.args());
    let kbps = quality.bitrate(screen.refresh);
    let bitrate = format!("{kbps}k");
    let fps_for_vbv = if quality.fps == 0 {
        screen.refresh
    } else {
        ceiling
    };
    let vbv = format!("{}k", (kbps * 3 / u32::from(fps_for_vbv)).max(48));
    if matches!(mode.capture, Capture::Wgc)
        || (quality.fps == 0 && matches!(mode.capture, Capture::Dxgi(_)))
    {
        cmd.args(["-fps_mode", "vfr", "-enc_time_base", &format!("1:{fps}")]);
    } else {
        cmd.args(["-r", &fps, "-fps_mode", "cfr"]);
    }
    cmd.args([
        "-an",
        "-bf",
        "0",
        "-g",
        &(ceiling / 2).to_string(),
        "-force_key_frames",
        "expr:if(isnan(prev_forced_t),1,gte(t,prev_forced_t+0.5))",
        "-b:v",
        &bitrate,
        "-maxrate",
        &bitrate,
        "-bufsize",
        &vbv,
        "-mpegts_flags",
        "+pat_pmt_at_frames",
        "-omit_video_pes_length",
        "0",
        "-muxdelay",
        "0",
        "-muxpreload",
        "0",
        "-flush_packets",
        "1",
        "-f",
        "mpegts",
        "pipe:1",
    ]);
    cmd
}

const TS: usize = 188;
const BATCH: usize = TS * 6;
const META: usize = 8;

fn drain_errors(child: &mut Child) -> JoinHandle<String> {
    let err = child.stderr.take().unwrap();
    thread::spawn(move || {
        let mut last = String::new();
        for line in BufReader::new(err)
            .lines()
            .map_while(std::result::Result::ok)
        {
            if !line.trim().is_empty() {
                last = line;
            }
        }
        last
    })
}

pub fn start_sender(
    destination: SocketAddr,
    secret: wire::Secret,
    screen: Source,
    quality: usize,
    audio_on: bool,
) -> Result<Session> {
    check_ffmpeg()?;
    screen.validate()?;
    let socket = Arc::new(wire::sender(destination)?);
    let id = wire::random()?;
    let state = State::new(quality, audio_on, 100, "Запускаю захоплення…");
    let worker = thread::spawn({
        let state = Arc::clone(&state);
        move || {
            let audio = thread::spawn({
                let state = Arc::clone(&state);
                let socket = Arc::clone(&socket);
                move || {
                    let mut sealer = wire::Sealer::new(&secret, id, wire::AUDIO);
                    if let Err(error) =
                        audio::capture(&state.running, &state.broadcast_audio, |bytes| {
                            let _ = sealer.send(&socket, &[], bytes);
                        })
                    {
                        state.audio_error(error);
                    }
                }
            });
            send_video(
                &state,
                &socket,
                wire::Sealer::new(&secret, id, wire::VIDEO),
                &screen,
            );
            state.stop();
            let _ = audio.join();
        }
    });
    Ok(Session {
        state,
        worker: Some(worker),
    })
}

fn send_video(state: &State, socket: &UdpSocket, mut sealer: wire::Sealer, screen: &Source) {
    let mut epoch = 0u32;
    let modes = modes(screen);
    let mut preferred = 0;
    while state.running.load(Relaxed) {
        let selected = state.quality.load(Relaxed);
        let quality = &Quality::from_index(selected);
        let dims = screen.dimensions(quality);
        let mut error = String::new();
        let mut switched = false;
        for index in (preferred..modes.len()).chain(0..preferred) {
            if !state.running.load(Relaxed) {
                return;
            }
            if let Err(error) = screen.validate() {
                state.set_status(error.to_string());
                return;
            }
            let mode = modes[index];
            let mut child = match encode(screen, mode, quality, dims).spawn() {
                Ok(child) => child,
                Err(err) => {
                    error = err.to_string();
                    continue;
                }
            };
            let mut source = child.stdout.take().unwrap();
            let errors = drain_errors(&mut child);
            epoch += 1;
            let mut meta = [0; META];
            meta[..4].copy_from_slice(&epoch.to_be_bytes());
            meta[4..6].copy_from_slice(&dims.0.to_be_bytes());
            meta[6..8].copy_from_slice(&dims.1.to_be_bytes());
            let started = Instant::now();
            let seen = AtomicBool::new(false);
            thread::scope(|scope| {
                scope.spawn(|| {
                    let mut buffer = [0; 8 * BATCH + TS];
                    let mut pending = 0;
                    while let Ok(size) = source.read(&mut buffer[pending..]) {
                        if size == 0
                            || !state.running.load(Relaxed)
                            || state.quality.load(Relaxed) != selected
                        {
                            break;
                        }
                        let total = pending + size;
                        let complete = total / TS * TS;
                        if complete > 0 && !seen.swap(true, Relaxed) {
                            let capture = mode.capture.label();
                            let fps = frame_ceiling(screen, mode.capture, quality, dims);
                            let rate = if quality.fps == 0 && !matches!(mode.capture, Capture::Gdi)
                            {
                                "адаптивний FPS".into()
                            } else {
                                format!("до {fps} FPS")
                            };
                            state.set_status(format!(
                                "Передаю {}×{} · {rate} · {capture} + {}",
                                dims.0,
                                dims.1,
                                mode.encoder.label()
                            ));
                        }
                        for chunk in buffer[..complete].chunks(BATCH) {
                            let _ = sealer.send(socket, &meta, chunk);
                        }
                        buffer.copy_within(complete..total, 0);
                        pending = total - complete;
                    }
                });
                while state.running.load(Relaxed) && state.quality.load(Relaxed) == selected {
                    if child.try_wait().ok().flatten().is_some()
                        || (!seen.load(Relaxed) && started.elapsed() > Duration::from_secs(3))
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(16));
                }
                let _ = child.kill();
                let _ = child.wait();
            });
            error = errors.join().unwrap_or_default();
            if state.quality.load(Relaxed) != selected || !state.running.load(Relaxed) {
                if seen.load(Relaxed) {
                    preferred = index;
                }
                switched = true;
                break;
            }
        }
        if !switched {
            state.set_status(format!("Захоплення екрана перервано. {error}"));
            return;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Format {
    epoch: u32,
    width: u16,
    height: u16,
}

impl Format {
    fn read(data: &[u8]) -> Option<Self> {
        let format = Self {
            epoch: u32::from_be_bytes(data.get(..4)?.try_into().ok()?),
            width: u16::from_be_bytes(data.get(4..6)?.try_into().ok()?),
            height: u16::from_be_bytes(data.get(6..8)?.try_into().ok()?),
        };
        if !(2..=3840).contains(&format.width)
            || !(2..=2160).contains(&format.height)
            || format.width % 2 != 0
            || format.height % 2 != 0
        {
            return None;
        }
        Some(format)
    }
}

type TsPacket = ([u8; BATCH], usize);

struct VideoDecoder {
    format: Format,
    child: Child,
    input: Option<Sender<TsPacket>>,
    writer: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
}

impl VideoDecoder {
    fn spawn(format: Format, frames: Arc<Frames>, notify: Notify) -> io::Result<Self> {
        let mut child = ffmpeg()
            .args([
                "-fflags",
                "+nobuffer+discardcorrupt",
                "-flags",
                "low_delay",
                "-probesize",
                "4096",
                "-analyzeduration",
                "1",
                "-fpsprobesize",
                "0",
                "-threads",
                "2",
                "-thread_type",
                "slice",
                "-f",
                "mpegts",
                "-i",
                "pipe:0",
                "-an",
                "-sn",
                "-dn",
                "-pix_fmt",
                "bgra",
                "-fps_mode",
                "passthrough",
                "-threads:v",
                "1",
                "-flush_packets",
                "1",
                "-f",
                "rawvideo",
                "pipe:1",
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let (input, video) = bounded::<TsPacket>(96);
        let writer = thread::spawn(move || {
            for (packet, len) in video {
                if stdin.write_all(&packet[..len]).is_err() {
                    break;
                }
            }
        });
        let reader = thread::spawn(move || {
            let size = usize::from(format.width) * usize::from(format.height) * 4;
            let mut pixels = Vec::new();
            loop {
                pixels.resize(size, 0);
                if stdout.read_exact(&mut pixels).is_err() {
                    break;
                }
                let frame = Frame {
                    width: format.width,
                    height: format.height,
                    pixels,
                    received: Instant::now(),
                };
                let (wake, recycled) = frames.publish(frame);
                pixels = recycled;
                if wake {
                    notify();
                }
            }
        });
        Ok(Self {
            format,
            child,
            input: Some(input),
            writer: Some(writer),
            reader: Some(reader),
        })
    }

    fn submit(&self, data: &[u8]) {
        if data.is_empty() || data.len() > BATCH || data.len() % TS != 0 {
            return;
        }
        let mut packet = [0; BATCH];
        packet[..data.len()].copy_from_slice(data);
        let _ = self.input.as_ref().unwrap().try_send((packet, data.len()));
    }
}

impl Drop for VideoDecoder {
    fn drop(&mut self) {
        self.input.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = self.writer.take().unwrap().join();
        let _ = self.reader.take().unwrap().join();
    }
}

pub fn start_receiver(
    port: u16,
    secret: wire::Secret,
    frames: Arc<Frames>,
    notify: Notify,
    volume: u8,
) -> Result<Session> {
    check_ffmpeg()?;
    let socket = wire::receiver(port).context("Не вдалося відкрити UDP-порт")?;
    let state = State::new(0, false, volume, "Чекаю на трансляцію…");
    let worker = thread::spawn({
        let state = Arc::clone(&state);
        move || {
            let (send_audio, recv_audio) = bounded(4);
            let audio = thread::spawn({
                let state = Arc::clone(&state);
                let recv_audio = recv_audio.clone();
                move || {
                    if let Err(error) = audio::playback(&state.running, &state.volume, recv_audio) {
                        state.audio_error(error);
                    }
                }
            });
            let mut packet = [0; wire::MAX_PACKET + 1];
            let mut peer = None::<(SocketAddr, wire::StreamId, wire::Opener, Instant)>;
            let mut decoder = None::<VideoDecoder>;
            let mut old_ids = Vec::new();
            let mut checked_decoder = Instant::now();
            while state.running.load(Relaxed) {
                let (len, address) = match socket.recv_from(&mut packet) {
                    Ok(result) => result,
                    Err(err)
                        if matches!(
                            err.kind(),
                            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                        ) || err.raw_os_error() == Some(10040) =>
                    {
                        continue
                    }
                    Err(err) => {
                        state.set_status(format!("Помилка приймання. {err}"));
                        break;
                    }
                };
                let bytes = &mut packet[..len];
                let Some(id) = wire::packet_id(bytes) else {
                    continue;
                };
                let same_peer = peer
                    .as_ref()
                    .is_some_and(|(ip, stream, _, _)| *ip == address && *stream == id);
                let decoded = if same_peer {
                    let (_, _, opener, seen) = peer.as_mut().unwrap();
                    let decoded = opener.open(bytes);
                    if decoded.is_some() {
                        *seen = Instant::now();
                    }
                    decoded
                } else {
                    if old_ids.contains(&id)
                        || peer.as_ref().is_some_and(|(_, _, _, seen)| {
                            seen.elapsed() < Duration::from_millis(750)
                        })
                    {
                        continue;
                    }
                    let mut opener = wire::Opener::new(&secret, &id);
                    let decoded = opener.open(bytes);
                    if decoded.is_some() {
                        if let Some((_, previous, _, _)) = peer.take() {
                            old_ids.push(previous);
                        }
                        peer = Some((address, id, opener, Instant::now()));
                        decoder = None;
                    }
                    decoded
                };
                match decoded {
                    Some((wire::VIDEO, data)) => {
                        let Some(format) = Format::read(data) else {
                            continue;
                        };
                        let check_process = checked_decoder.elapsed() > Duration::from_millis(250);
                        if check_process {
                            checked_decoder = Instant::now();
                        }
                        let restart = decoder.as_mut().is_none_or(|current| {
                            current.format != format
                                || (check_process
                                    && current.child.try_wait().ok().flatten().is_some())
                        });
                        if restart {
                            decoder = None;
                            match VideoDecoder::spawn(
                                format,
                                Arc::clone(&frames),
                                Arc::clone(&notify),
                            ) {
                                Ok(video) => {
                                    decoder = Some(video);
                                    state.set_status(format!(
                                        "Приймаю {}×{} від {}",
                                        format.width,
                                        format.height,
                                        address.ip()
                                    ));
                                }
                                Err(err) => {
                                    state
                                        .set_status(format!("Не вдалося запустити декодер. {err}"));
                                    break;
                                }
                            }
                        }
                        decoder.as_ref().unwrap().submit(&data[META..]);
                    }
                    Some((wire::AUDIO, data)) if !data.is_empty() && data.len() <= 512 => {
                        if send_audio.is_full() {
                            let _ = recv_audio.try_recv();
                        }
                        let mut buffer = [0; 512];
                        buffer[..data.len()].copy_from_slice(data);
                        let _ = send_audio.try_send((buffer, data.len()));
                    }
                    _ => {}
                }
            }
            drop(decoder);
            state.stop();
            let _ = audio.join();
        }
    });
    Ok(Session {
        state,
        worker: Some(worker),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adaptive_rate_follows_desktop_refresh_and_leaves_room_for_faster_games() {
        let mut source = Source {
            name: String::new(),
            target: Target::Display(1),
            bounds: RECT {
                left: 0,
                top: 0,
                right: 3840,
                bottom: 2160,
            },
            output: None,
            refresh: 165,
        };
        let adaptive = Quality::from_index(Quality::index(5, FRAME_RATES.len() - 1, 0));
        assert_eq!(
            frame_ceiling(&source, Capture::Wgc, &adaptive, (3840, 2160)),
            165
        );
        source.target = Target::Window(1, 1);
        assert_eq!(
            frame_ceiling(&source, Capture::Wgc, &adaptive, (1280, 720)),
            1000
        );
        assert!(frame_ceiling(&source, Capture::Wgc, &adaptive, (3840, 2160)) > 360);
        assert_eq!(
            frame_ceiling(&source, Capture::Gdi, &adaptive, (3840, 2160)),
            165
        );
        assert!(adaptive.bitrate(source.refresh) > 0);
        source.target = Target::Desktop;
        assert!(modes(&source)
            .iter()
            .all(|mode| matches!(mode.capture, Capture::Gdi)));
    }

    #[test]
    #[ignore = "requires FFmpeg and an interactive Windows desktop"]
    fn window_to_decoder_latency() {
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;

        unsafe extern "system" fn pattern(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
            if msg != WM_PAINT {
                return DefWindowProcW(hwnd, msg, w, l);
            }
            let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            let base_color = if state & 2 == 0 { 0 } else { 0x00ff_ffff };
            let base = CreateSolidBrush(base_color);
            FillRect(dc, &paint.rcPaint, base);
            DeleteObject(base);
            let pulse = CreateSolidBrush(if state & 1 == 0 {
                0x0000_ff00
            } else {
                0x0000_00ff
            });
            FillRect(
                dc,
                &RECT {
                    left: 0,
                    top: 0,
                    right: 24,
                    bottom: 24,
                },
                pulse,
            );
            DeleteObject(pulse);
            EndPaint(hwnd, &paint);
            0
        }

        struct Window(HWND);
        impl Drop for Window {
            fn drop(&mut self) {
                unsafe {
                    DestroyWindow(self.0);
                }
            }
        }

        let class: Vec<u16> = "PaceCastLatencyPattern\0".encode_utf16().collect();
        let hwnd = unsafe {
            let instance = GetModuleHandleW(std::ptr::null());
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpszClassName: class.as_ptr(),
                    lpfnWndProc: Some(pattern),
                    hInstance: instance,
                    ..WNDCLASSW::default()
                }),
                0
            );
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW,
                class.as_ptr(),
                class.as_ptr(),
                WS_OVERLAPPEDWINDOW,
                80,
                80,
                820,
                510,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                instance,
                std::ptr::null(),
            );
            assert!(!hwnd.is_null());
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            Window(hwnd)
        };
        let screen = unsafe {
            let mut bounds = RECT::default();
            GetWindowRect(hwnd.0, &mut bounds);
            let monitor = MonitorFromWindow(hwnd.0, MONITOR_DEFAULTTONEAREST) as usize;
            let output = monitors()
                .into_iter()
                .find(|source| source.target == Target::Display(monitor))
                .and_then(|source| source.output);
            Source {
                name: "PaceCast latency pattern".into(),
                bounds,
                output,
                refresh: 60,
                target: Target::Window(hwnd.0 as usize, GetCurrentProcessId()),
            }
        };
        let port = wire::receiver(0).unwrap().local_addr().unwrap().port();
        let frames = Arc::new(Frames::default());
        let key = wire::random().unwrap();
        let viewer = start_receiver(port, key, Arc::clone(&frames), Arc::new(|| {}), 0).unwrap();
        let sender = start_sender(
            SocketAddr::from(([127, 0, 0, 1], port)),
            key,
            screen,
            Quality::index(2, 1, 0),
            false,
        )
        .unwrap();
        let mut beat = 0;
        let mut measure = |bright: bool| {
            let start = Instant::now();
            let mut last_draw = None::<Instant>;
            let mut last_level = None;
            while start.elapsed() < Duration::from_secs(10) {
                if last_draw.is_none_or(|last| last.elapsed() >= Duration::from_millis(7)) {
                    beat ^= 1;
                    unsafe {
                        let mut msg = MSG::default();
                        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
                            DispatchMessageW(&msg);
                        }
                        SetWindowLongPtrW(hwnd.0, GWLP_USERDATA, beat | (isize::from(bright) << 1));
                        InvalidateRect(hwnd.0, std::ptr::null(), 0);
                        UpdateWindow(hwnd.0);
                    }
                    last_draw = Some(Instant::now());
                }
                if let Some(frame) = frames.take() {
                    let center = (usize::from(frame.height / 2) * usize::from(frame.width)
                        + usize::from(frame.width / 2))
                        * 4;
                    last_level = Some(frame.pixels[center]);
                    let matches = if bright {
                        frame.pixels[center] > 210
                    } else {
                        frame.pixels[center] < 40
                    };
                    frames.recycle(frame.pixels);
                    if matches && frame.received >= start {
                        return frame.received.duration_since(start);
                    }
                }
                thread::sleep(Duration::from_millis(1));
            }
            panic!(
                "No expected level (bright {bright}, last {last_level:?}, decoded {}). Sender: {}. Viewer: {}.",
                frames.decoded(),
                sender.state.status(),
                viewer.state.status()
            );
        };
        measure(false);
        let mut times: Vec<_> = (0..20).map(|i| measure(i % 2 == 0)).collect();
        times.sort();
        println!("{}; window change to decoded frame over loopback: median {:.1?}, p95 {:.1?}, min {:.1?}",
            sender.state.status(), times[10], times[18], times[0]);
    }

    #[test]
    #[ignore = "requires FFmpeg and a Windows desktop"]
    fn desktop_stream_and_live_quality_change() {
        let screen = monitors().into_iter().next().expect("Windows desktop");
        let port = wire::receiver(0).unwrap().local_addr().unwrap().port();
        let frames = Arc::new(Frames::default());
        let secret = wire::random().unwrap();
        let viewer = start_receiver(port, secret, Arc::clone(&frames), Arc::new(|| {}), 0).unwrap();
        let stream = start_sender(
            SocketAddr::from(([127, 0, 0, 1], port)),
            secret,
            screen.clone(),
            Quality::index(1, 0, 0),
            false,
        )
        .unwrap();

        let expect_frames = |preset, count| {
            let expected = screen.dimensions(&Quality::from_index(preset));
            let start = Instant::now();
            let mut found = 0;
            while start.elapsed() < Duration::from_secs(10) {
                if let Some(frame) = frames.take() {
                    if (frame.width, frame.height) == expected
                        && frame
                            .pixels
                            .chunks_exact(4)
                            .any(|p| p[0] > 0 || p[1] > 0 || p[2] > 0)
                    {
                        found += 1;
                    }
                    frames.recycle(frame.pixels);
                    if found >= count {
                        println!(
                            "{}×{}: {count} frames in {:?}",
                            expected.0,
                            expected.1,
                            start.elapsed()
                        );
                        return;
                    }
                }
                thread::sleep(Duration::from_millis(2));
            }
            panic!(
                "Only {found} frames at {expected:?}. Sender: {}. Viewer: {}.",
                stream.state.status(),
                viewer.state.status()
            );
        };
        expect_frames(Quality::index(1, 0, 0), 5);
        stream.state.quality.store(Quality::index(3, 1, 0), Relaxed);
        expect_frames(Quality::index(3, 1, 0), 5);
        println!(
            "Sender: {}. Viewer: {}.",
            stream.state.status(),
            viewer.state.status()
        );
    }
}
