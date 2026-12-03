use std::ffi::{c_void, OsStr};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use ring::digest;
use serde::Deserialize;
use windows_sys::Win32::Foundation::{CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0};
use windows_sys::Win32::Networking::WinHttp::*;
use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, CREATE_NO_WINDOW};

use crate::diagnostics;

const REPOSITORY: &str = "shkbb/PaceCast";
const VERSION: &str = env!("CARGO_PKG_VERSION");
const ASSET_NAME: &str = "PaceCast.exe";
const MAX_ASSET: usize = 256 * 1024 * 1024;
const WORKER_ARG: &str = "--apply-pacecast-update";
const TEMP_PREFIX: &str = ".pacecast-update-";

struct Shared {
    busy: AtomicBool,
    status: Mutex<Status>,
}

enum Status {
    Checking,
    Current,
    NoRelease,
    Waiting,
    Unavailable,
    Ready(Download),
}

struct Download {
    tag: String,
    bytes: Vec<u8>,
    sha256: String,
}

pub struct Updater {
    shared: Arc<Shared>,
}

impl Updater {
    pub fn start() -> Self {
        let shared = Arc::new(Shared {
            busy: AtomicBool::new(false),
            status: Mutex::new(Status::Checking),
        });
        let worker = Arc::clone(&shared);
        thread::spawn(move || {
            let Some(directory) = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_path_buf))
            else {
                diagnostics::warn!("update.check", "executable directory unavailable");
                *worker.status.lock().unwrap() = Status::Unavailable;
                return;
            };
            cleanup(&directory);
            let repository = fs::read_to_string(directory.join("update-repo.txt"))
                .map(|value| value.trim().to_owned())
                .unwrap_or_else(|_| REPOSITORY.to_owned());
            if !valid_repo(&repository) {
                diagnostics::warn!("update.check", "invalid update repository configuration");
                *worker.status.lock().unwrap() = Status::Unavailable;
                return;
            }
            loop {
                diagnostics::info!("update.check", "checking releases");
                let found = check(&repository);
                match found {
                    Ok(Check::Missing) => {
                        diagnostics::info!("update.check", "no release");
                        *worker.status.lock().unwrap() = Status::NoRelease;
                    }
                    Ok(Check::Current) => {
                        diagnostics::info!("update.check", "up to date");
                        *worker.status.lock().unwrap() = Status::Current;
                    }
                    Ok(Check::Available(asset)) => {
                        diagnostics::info!("update.check", "available tag={}", asset.tag);
                        *worker.status.lock().unwrap() = Status::Waiting;
                        loop {
                            while worker.busy.load(Relaxed) {
                                thread::sleep(Duration::from_millis(500));
                            }
                            match download(&asset, &worker.busy) {
                                Ok(Some(download)) => {
                                    diagnostics::info!(
                                        "update.download",
                                        "verified tag={}",
                                        download.tag
                                    );
                                    *worker.status.lock().unwrap() = Status::Ready(download);
                                    return;
                                }
                                Ok(None) => thread::sleep(Duration::from_millis(500)),
                                Err(error) => {
                                    diagnostics::warn!("update.download", "{error:#}");
                                    *worker.status.lock().unwrap() = Status::Unavailable;
                                    break;
                                }
                            }
                        }
                    }
                    Err(error) => {
                        diagnostics::warn!("update.check", "{error:#}");
                        *worker.status.lock().unwrap() = Status::Unavailable;
                    }
                }
                thread::sleep(Duration::from_secs(6 * 3600));
                *worker.status.lock().unwrap() = Status::Checking;
            }
        });
        Self { shared }
    }

    pub fn busy(&self, busy: bool) {
        self.shared.busy.store(busy, Relaxed);
    }

    pub fn status(&self) -> String {
        match &*self.shared.status.lock().unwrap() {
            Status::Checking => "Перевірка оновлень…".into(),
            Status::Current => format!("v{VERSION} · актуальна версія"),
            Status::NoRelease => format!("v{VERSION} · GitHub ще без релізу"),
            Status::Waiting => "Готую оновлення після трансляції…".into(),
            Status::Unavailable => format!("v{VERSION} · GitHub недоступний"),
            Status::Ready(update) => format!("{} встановиться після закриття", update.tag),
        }
    }

    pub fn install_after_exit(&self) -> Result<()> {
        let mut status = self.shared.status.lock().unwrap();
        let Status::Ready(update) = std::mem::replace(&mut *status, Status::Current) else {
            return Ok(());
        };
        drop(status);
        diagnostics::info!("update.stage", "tag={}", update.tag);
        stage(update, &std::env::current_exe()?)
    }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    size: usize,
    browser_download_url: String,
    digest: Option<String>,
}

struct Candidate {
    tag: String,
    path: String,
    size: usize,
    sha256: String,
}

enum Check {
    Missing,
    Current,
    Available(Candidate),
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    [owner, name].into_iter().all(|part| {
        !part.is_empty()
            && part.len() <= 100
            && part != "."
            && part != ".."
            && part
                .bytes()
                .all(|ch| ch.is_ascii_alphanumeric() || b"_-.".contains(&ch))
    })
}

fn version(tag: &str) -> Option<[u32; 3]> {
    let mut parts = tag.strip_prefix('v').unwrap_or(tag).split('.');
    let mut version = [0; 3];
    for number in &mut version {
        let part = parts.next()?;
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

fn candidate(repo: &str, release: Release) -> Result<Option<Candidate>> {
    let Some(target) = version(&release.tag_name) else {
        return Ok(None);
    };
    if release.draft || release.prerelease || target <= version(VERSION).unwrap() {
        return Ok(None);
    }
    let asset = release
        .assets
        .into_iter()
        .find(|a| a.name == ASSET_NAME)
        .context("Реліз GitHub не містить PaceCast.exe")?;
    let path = format!(
        "/{repo}/releases/download/{}/{ASSET_NAME}",
        release.tag_name
    );
    if asset.browser_download_url != format!("https://github.com{path}")
        || !(512..=MAX_ASSET).contains(&asset.size)
    {
        bail!("Некоректний файл у релізі GitHub");
    }
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(|value| value.strip_prefix("sha256:"))
        .filter(|value| valid_digest(value))
        .context("Реліз GitHub не містить SHA-256")?;
    Ok(Some(Candidate {
        tag: release.tag_name,
        path,
        size: asset.size,
        sha256: sha256.to_ascii_lowercase(),
    }))
}

fn check(repo: &str) -> Result<Check> {
    let mut request = Http::get(
        "api.github.com",
        &format!("/repos/{repo}/releases/latest"),
        "Accept: application/vnd.github+json\r\n",
    )?;
    match request.status {
        404 => Ok(Check::Missing),
        200 => {
            let bytes = request.read(2 * 1024 * 1024, || false)?.unwrap();
            let release: Release = serde_json::from_slice(&bytes)?;
            Ok(candidate(repo, release)?.map_or(Check::Current, Check::Available))
        }
        status => bail!("GitHub HTTP {status}"),
    }
}

fn download(candidate: &Candidate, busy: &AtomicBool) -> Result<Option<Download>> {
    let mut request = Http::get(
        "github.com",
        &candidate.path,
        "Accept: application/octet-stream\r\n",
    )?;
    if request.status != 200 {
        bail!("GitHub HTTP {}", request.status);
    }
    let Some(bytes) = request.read(candidate.size, || busy.load(Relaxed))? else {
        return Ok(None);
    };
    if bytes.len() != candidate.size || !verified(&bytes, &candidate.sha256) {
        bail!("Контрольна сума файлу GitHub не збігається");
    }
    Ok(Some(Download {
        tag: candidate.tag.clone(),
        bytes,
        sha256: candidate.sha256.clone(),
    }))
}

fn valid_digest(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn verified(bytes: &[u8], expected: &str) -> bool {
    if !bytes.starts_with(b"MZ") || bytes.len() < 64 || !valid_digest(expected) {
        return false;
    }
    let pe = u32::from_le_bytes(bytes[60..64].try_into().unwrap()) as usize;
    if bytes.get(pe..).and_then(|head| head.get(..6)) != Some(b"PE\0\0\x64\x86") {
        return false;
    }
    let sha256 = digest::digest(&digest::SHA256, bytes);
    sha256
        .as_ref()
        .iter()
        .map(|value| format!("{value:02x}"))
        .collect::<String>()
        == expected
}

struct Internet(*mut c_void);

impl Internet {
    fn handle(value: *mut c_void) -> io::Result<Self> {
        if value.is_null() {
            Err(io::Error::last_os_error())
        } else {
            Ok(Self(value))
        }
    }
}

impl Drop for Internet {
    fn drop(&mut self) {
        unsafe {
            WinHttpCloseHandle(self.0);
        }
    }
}

struct Http {
    status: u32,
    request: Internet,
    _connection: Internet,
    _session: Internet,
}

fn wide(value: impl AsRef<OsStr>) -> Vec<u16> {
    value.as_ref().encode_wide().chain([0]).collect()
}

impl Http {
    fn get(host: &str, path: &str, headers: &str) -> Result<Self> {
        Self::get_on(host, 443, path, headers)
    }

    fn get_on(host: &str, port: u16, path: &str, headers: &str) -> Result<Self> {
        unsafe {
            let session = Internet::handle(WinHttpOpen(
                wide(format!("PaceCast/{VERSION}")).as_ptr(),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                null(),
                null(),
                0,
            ))?;
            WinHttpSetTimeouts(session.0, 5000, 5000, 5000, 8000);
            let connection =
                Internet::handle(WinHttpConnect(session.0, wide(host).as_ptr(), port, 0))?;
            let request = Internet::handle(WinHttpOpenRequest(
                connection.0,
                null(),
                wide(path).as_ptr(),
                null(),
                null(),
                null(),
                WINHTTP_FLAG_SECURE,
            ))?;
            let headers = wide(headers);
            if WinHttpSendRequest(
                request.0,
                headers.as_ptr(),
                headers.len() as u32 - 1,
                null(),
                0,
                0,
                0,
            ) == 0
                || WinHttpReceiveResponse(request.0, null_mut()) == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            let mut status = 0u32;
            let mut size = 4;
            if WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                null(),
                (&mut status as *mut u32).cast(),
                &mut size,
                null_mut(),
            ) == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            Ok(Self {
                status,
                request,
                _connection: connection,
                _session: session,
            })
        }
    }

    fn read(&mut self, limit: usize, cancelled: impl Fn() -> bool) -> Result<Option<Vec<u8>>> {
        let mut output = Vec::new();
        let mut chunk = [0u8; 32 * 1024];
        let start = Instant::now();
        loop {
            if cancelled() {
                return Ok(None);
            }
            if start.elapsed() > Duration::from_secs(300) {
                bail!("Час отримання оновлення вичерпано");
            }
            let mut read = 0;
            if unsafe {
                WinHttpReadData(
                    self.request.0,
                    chunk.as_mut_ptr().cast(),
                    chunk.len() as u32,
                    &mut read,
                )
            } == 0
            {
                return Err(io::Error::last_os_error().into());
            }
            if read == 0 {
                return Ok(Some(output));
            }
            if output.len() + read as usize > limit {
                bail!("Оновлення перевищує очікуваний розмір");
            }
            output.extend_from_slice(&chunk[..read as usize]);
        }
    }
}

/// Короткий HTTPS GET для сервісу обміну адресами.
pub fn fetch_text(host: &str, port: u16, path: &str, headers: &str) -> Result<(u32, String)> {
    let mut http = Http::get_on(host, port, path, headers)?;
    let body = http.read(4096, || false)?.unwrap_or_default();
    Ok((http.status, String::from_utf8_lossy(&body).into_owned()))
}

fn local_file(parent: &Path, token: &str, suffix: &str) -> PathBuf {
    parent.join(format!("{TEMP_PREFIX}{token}.{suffix}"))
}

fn stage(update: Download, exe: &Path) -> Result<()> {
    let directory = exe.parent().context("Каталог PaceCast недоступний")?;
    let token: String = crate::wire::random::<12>()?
        .iter()
        .map(|part| format!("{part:02x}"))
        .collect();
    let staged = local_file(directory, &token, "download");
    let worker = local_file(directory, &token, "exe");
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&staged)?;
        file.write_all(&update.bytes)?;
        file.sync_all()?;
        drop(file);
        fs::copy(exe, &worker)?;
        Command::new(&worker)
            .creation_flags(CREATE_NO_WINDOW)
            .arg(WORKER_ARG)
            .arg(std::process::id().to_string())
            .arg(exe.file_name().unwrap())
            .arg(&update.sha256)
            .spawn()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
        let _ = fs::remove_file(worker);
    }
    result
}

pub fn run_worker() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER_ARG)) {
        return false;
    }
    let result = (|| -> Result<()> {
        let pid = args
            .next()
            .and_then(|value| value.into_string().ok())
            .and_then(|value| value.parse::<u32>().ok())
            .context("Некоректний PID")?;
        let file = args.next().context("Немає файлу PaceCast")?;
        let name = Path::new(&file);
        if name.file_name() != Some(file.as_os_str()) || name.extension() != Some(OsStr::new("exe"))
        {
            bail!("Некоректне ім'я файлу");
        }
        let sha256 = args
            .next()
            .and_then(|value| value.into_string().ok())
            .context("Немає SHA-256")?;
        let exe = std::env::current_exe()?;
        let parent = exe.parent().context("Немає каталогу оновлення")?;
        let helper = exe
            .file_name()
            .and_then(OsStr::to_str)
            .context("Некоректне ім'я помічника")?;
        let token = helper
            .strip_prefix(TEMP_PREFIX)
            .and_then(|part| part.strip_suffix(".exe"))
            .filter(|part| valid_token(part))
            .context("Некоректний ідентифікатор оновлення")?;
        wait_for_exit(pid)?;
        let staged = local_file(parent, token, "download");
        let mut bytes = Vec::new();
        fs::File::open(&staged)?
            .take((MAX_ASSET + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_ASSET || !verified(&bytes, &sha256) {
            bail!("Оновлення пошкоджено");
        }
        let original = wide(parent.join(name));
        let new_file = wide(&staged);
        let backup_path = local_file(parent, token, "previous");
        let backup = wide(&backup_path);
        for _ in 0..30 {
            if unsafe {
                ReplaceFileW(
                    original.as_ptr(),
                    new_file.as_ptr(),
                    backup.as_ptr(),
                    0,
                    null(),
                    null(),
                )
            } != 0
            {
                let _ = fs::remove_file(backup_path);
                return Ok(());
            }
            let error = io::Error::last_os_error();
            if !matches!(error.raw_os_error(), Some(5 | 32 | 33)) {
                if !parent.join(name).exists() && backup_path.exists() {
                    let _ = fs::rename(&backup_path, parent.join(name));
                }
                return Err(error.into());
            }
            thread::sleep(Duration::from_millis(200));
        }
        bail!("Інша копія PaceCast ще працює");
    })();
    match result {
        Ok(()) => diagnostics::info!("update.apply", "installed verified executable"),
        Err(error) => diagnostics::error!("update.apply", "{error:#}"),
    }
    true
}

fn wait_for_exit(pid: u32) -> Result<()> {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_INVALID_PARAMETER as i32) {
            Ok(())
        } else {
            Err(error.into())
        };
    }
    let status = unsafe { WaitForSingleObject(handle, 120_000) };
    unsafe { CloseHandle(handle) };
    if status != WAIT_OBJECT_0 {
        bail!("PaceCast ще працює");
    }
    Ok(())
}

fn valid_token(token: &str) -> bool {
    token.len() == 24 && token.bytes().all(|ch| ch.is_ascii_hexdigit())
}

fn cleanup(directory: &Path) {
    let Ok(files) = fs::read_dir(directory) else {
        return;
    };
    for file in files.flatten() {
        let name = file.file_name();
        let Some((token, "exe" | "download")) = name
            .to_str()
            .and_then(|name| name.strip_prefix(TEMP_PREFIX))
            .and_then(|name| name.split_once('.'))
        else {
            continue;
        };
        if valid_token(token)
            && file
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > Duration::from_secs(240))
        {
            let _ = fs::remove_file(file.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_new_stable_assets_from_configured_repo() {
        let repo = "example/PaceCast";
        let response = |tag: &str, host: &str| Release {
            tag_name: tag.into(),
            draft: false,
            prerelease: false,
            assets: vec![Asset {
                name: ASSET_NAME.into(),
                size: 1024,
                browser_download_url: format!(
                    "https://{host}/{repo}/releases/download/{tag}/{ASSET_NAME}"
                ),
                digest: Some(format!("sha256:{}", "a".repeat(64))),
            }],
        };
        assert!(candidate(repo, response("v100.0.0", "github.com"))
            .unwrap()
            .is_some());
        assert!(candidate(repo, response("v0.0.1", "github.com"))
            .unwrap()
            .is_none());
        assert!(candidate(repo, response("v100.0.0-rc.1", "github.com"))
            .unwrap()
            .is_none());
        assert!(candidate(repo, response("v100.0.0", "another.example")).is_err());
        assert!(!valid_repo("example/PaceCast/releases"));
        assert!(!valid_repo("example/../"));
    }

    #[test]
    fn checks_hash_and_target_architecture() {
        let mut bytes = [0u8; 512];
        bytes[..2].copy_from_slice(b"MZ");
        bytes[60] = 64;
        bytes[64..70].copy_from_slice(b"PE\0\0\x64\x86");
        let hash = digest::digest(&digest::SHA256, &bytes);
        let hash: String = hash.as_ref().iter().map(|x| format!("{x:02x}")).collect();
        assert!(verified(&bytes, &hash));
        bytes[100] = 1;
        assert!(!verified(&bytes, &hash));
    }
}
