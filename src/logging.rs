//! Minimal file+stderr logger.
//!
//! A tray application has no terminal, so every diagnostic goes to
//! `clint.log` in the data directory as well as stderr. No dependencies:
//! the timestamp comes from libc's `localtime_r`.

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

static SINK: OnceLock<Mutex<Option<File>>> = OnceLock::new();

/// Open (creating if needed) the log file at `dir/clint.log`, rotating one
/// generation when it grows past 2 MiB.
pub fn init(dir: &Path) -> PathBuf {
    let _ = fs::create_dir_all(dir);
    let path = dir.join("clint.log");
    if let Ok(md) = fs::metadata(&path) {
        if md.len() > MAX_LOG_BYTES {
            let _ = fs::rename(&path, dir.join("clint.log.1"));
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(&path)
        .ok();
    let _ = SINK.set(Mutex::new(file));
    path
}

pub fn log(msg: &str) {
    let line = format!("{} {}\n", stamp(), msg);
    eprint!("{line}");
    if let Some(sink) = SINK.get() {
        if let Ok(mut guard) = sink.lock() {
            if let Some(file) = guard.as_mut() {
                let _ = file.write_all(line.as_bytes());
            }
        }
    }
}

fn stamp() -> String {
    // SAFETY: localtime_r only writes into the tm we hand it, and `time`
    // accepts a null pointer to mean "now".
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return "????-??-?? ??:??:??".to_string();
        }
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday,
            tm.tm_hour,
            tm.tm_min,
            tm.tm_sec
        )
    }
}

/// `logln!("port {}", p)` — formats and writes in one step.
#[macro_export]
macro_rules! logln {
    ($($arg:tt)*) => {
        $crate::logging::log(&format!($($arg)*))
    };
}
