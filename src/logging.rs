use std::{
    fmt,
    sync::atomic::{AtomicU8, Ordering},
};

use clap::ValueEnum;

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum Level {
    Off,
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

static MAX_LEVEL: AtomicU8 = AtomicU8::new(Level::Info as u8);

/// Sets the stderr log threshold for the process.
pub fn configure(level: Level) {
    MAX_LEVEL.store(level as u8, Ordering::Relaxed);
}

/// Emits one event when its severity meets the configured threshold.
pub fn event(level: Level, message: fmt::Arguments<'_>) {
    if enabled(level, MAX_LEVEL.load(Ordering::Relaxed)) {
        eprintln!("[{level:?}] {message}");
    }
}

fn enabled(level: Level, threshold: u8) -> bool {
    level as u8 > Level::Off as u8 && level as u8 <= threshold
}

#[cfg(test)]
mod tests {
    use super::{Level, enabled};

    #[test]
    fn threshold_filters_verbose_events_and_off_suppresses_errors() {
        assert!(enabled(Level::Error, Level::Info as u8));
        assert!(enabled(Level::Info, Level::Info as u8));
        assert!(!enabled(Level::Debug, Level::Info as u8));
        assert!(!enabled(Level::Error, Level::Off as u8));
    }
}
