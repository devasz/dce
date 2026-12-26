use std::sync::atomic::{AtomicU8, Ordering};

pub const LEVEL_ERROR: u8 = 1;
pub const LEVEL_WARN: u8 = 2;
pub const LEVEL_INFO: u8 = 3;
pub const LEVEL_DEBUG: u8 = 4;

static MAX_LEVEL: AtomicU8 = AtomicU8::new(0);

pub fn init_from_env() {
    let level = match std::env::var("RUST_LOG") {
        Ok(val) => {
            let lower = val.to_ascii_lowercase();
            if lower.contains("debug") || lower.contains("trace") {
                LEVEL_DEBUG
            } else if lower.contains("info") {
                LEVEL_INFO
            } else if lower.contains("error") {
                LEVEL_ERROR
            } else {
                LEVEL_WARN
            }
        }
        Err(_) => LEVEL_WARN,
    };
    MAX_LEVEL.store(level, Ordering::Relaxed);
}

#[inline]
pub fn enabled(level: u8) -> bool {
    let cur = MAX_LEVEL.load(Ordering::Relaxed);
    let effective = if cur == 0 { LEVEL_WARN } else { cur };
    level <= effective
}

#[macro_export]
macro_rules! log_error {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::LEVEL_ERROR) {
            eprintln!("[ERROR] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_warn {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::LEVEL_WARN) {
            eprintln!("[WARN] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_info {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::LEVEL_INFO) {
            eprintln!("[INFO] {}", format_args!($($arg)*));
        }
    };
}

#[macro_export]
macro_rules! log_debug {
    ($($arg:tt)*) => {
        if $crate::log::enabled($crate::log::LEVEL_DEBUG) {
            eprintln!("[DEBUG] {}", format_args!($($arg)*));
        }
    };
}
