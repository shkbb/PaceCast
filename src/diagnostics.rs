use std::fmt;
use std::fs::{self, File};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{bounded, Sender, TrySendError};

const MAX_BYTES: usize = 2 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
static LOG: OnceLock<Sender<Message>> = OnceLock::new();
static DROPPED: AtomicUsize = AtomicUsize::new(0);
static NEXT_SESSION: AtomicUsize = AtomicUsize::new(1);

enum Message {
    Line(String),
    Exit(Sender<()>),
}

fn timestamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub fn start() {
    let Some(base) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let directory = PathBuf::from(base).join("PaceCast").join("Logs");
    if fs::create_dir_all(&directory).is_err() {
        return;
    }
    let name = format!("pacecast-{}-{}", timestamp(), std::process::id());
    let path = directory.join(format!("{name}.log"));
    let Some(mut file) = File::create(&path).ok() else {
        return;
    };
    let (sender, receiver) = bounded(256);
    if thread::Builder::new()
        .name("pacecast-log".into())
        .spawn(move || {
            if let Ok(files) = fs::read_dir(&directory) {
                for entry in files.flatten() {
                    let name = entry.file_name();
                    if name.to_string_lossy().starts_with("pacecast-")
                        && entry.path().extension().is_some_and(|ext| ext == "log")
                        && entry.metadata().is_ok_and(|meta| {
                            meta.is_file()
                                && meta
                                    .modified()
                                    .is_ok_and(|time| time.elapsed().is_ok_and(|age| age > MAX_AGE))
                        })
                    {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
            let previous = directory.join(format!("{name}.previous.log"));
            let mut bytes = 0;
            while let Ok(message) = receiver.recv() {
                let line = match message {
                    Message::Line(line) => line,
                    Message::Exit(done) => {
                        let _ = file.flush();
                        let _ = done.send(());
                        return;
                    }
                };
                let skipped = DROPPED.swap(0, Relaxed);
                if skipped != 0 {
                    let warning = format!(
                        "{} WARN diagnostics: dropped_lines={skipped}\n",
                        timestamp()
                    );
                    if file.write_all(warning.as_bytes()).is_err() {
                        return;
                    }
                    bytes += warning.len();
                }
                if bytes + line.len() > MAX_BYTES {
                    drop(file);
                    let _ = fs::remove_file(&previous);
                    let _ = fs::rename(&path, &previous);
                    let Ok(next) = File::create(&path) else {
                        return;
                    };
                    file = next;
                    bytes = 0;
                }
                if file.write_all(line.as_bytes()).is_err() {
                    return;
                }
                bytes += line.len();
            }
        })
        .is_ok()
    {
        let _ = LOG.set(sender);
        std::panic::set_hook(Box::new(|panic| {
            if let Some(location) = panic.location() {
                error!("app", "panic at {}:{}", location.file(), location.line());
            }
        }));
    }
}

pub fn next_session() -> usize {
    NEXT_SESSION.fetch_add(1, Relaxed)
}

pub fn event(level: &str, stage: &str, details: fmt::Arguments<'_>) {
    if let Some(log) = LOG.get() {
        let detail: String = details
            .to_string()
            .chars()
            .take(1200)
            .map(|ch| if ch.is_control() { ' ' } else { ch })
            .collect();
        let line = format!("{} {level} {stage}: {detail}\n", timestamp());
        if let Err(TrySendError::Full(_)) = log.try_send(Message::Line(line)) {
            DROPPED.fetch_add(1, Relaxed);
        }
    }
}

pub fn finish() {
    if let Some(log) = LOG.get() {
        let (done, flushed) = bounded(1);
        if log
            .send_timeout(Message::Exit(done), Duration::from_millis(250))
            .is_ok()
        {
            let _ = flushed.recv_timeout(Duration::from_millis(250));
        }
    }
}

macro_rules! info {
    ($stage:expr, $($details:tt)*) => {
        $crate::diagnostics::event("INFO", $stage, format_args!($($details)*))
    };
}
pub(crate) use info;

macro_rules! log_warning {
    ($stage:expr, $($details:tt)*) => {
        $crate::diagnostics::event("WARN", $stage, format_args!($($details)*))
    };
}
pub(crate) use log_warning as warn;

macro_rules! error {
    ($stage:expr, $($details:tt)*) => {
        $crate::diagnostics::event("ERROR", $stage, format_args!($($details)*))
    };
}
pub(crate) use error;
