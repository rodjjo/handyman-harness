//! # harness-log
//!
//! Structured, component-tagged logging for the harness, built on top of Rust's
//! standard [`log`] facade (not a from-scratch logging library). `harness-log`
//! is the single **backend** for that facade: it installs a `&'static dyn log::Log`
//! that writes to **stdout**, and it exposes a couple of small helpers so every
//! component logs in a uniform way.
//!
//! ## The log line format
//!
//! Every line looks like:
//!
//! ```text
//! YYYY-MM-DD - [component] - LEVEL - message
//! ```
//!
//! for example:
//!
//! ```text
//! 2025-09-09 - [harness-core] - INFO - turn processed
//! 2025-09-09 - [harness-client] - WARNING - slow response
//! ```
//!
//! - `YYYY-MM-DD` is the **current date**, computed by this library (via
//!   [`chrono`]) from the wall clock. It is added automatically — callers only
//!   pass a component and a message.
//! - `[component]` is a label chosen by the logging call, so logs from different
//!   crates/subsystems are easy to tell apart and `grep` by name.
//! - `LEVEL` is one of `INFO`, `WARNING`, `ERROR`, `DEBUG` (and `TRACE`).
//! - `message` is whatever the caller passed.
//!
//! ## Usage
//!
//! Call [`init`] **once** at startup with the resolved log level. Every other
//! component then logs with the four helpers — passing their component name as
//! the first argument:
//!
//! ```
//! use harness_log::{init, LogLevel};
//!
//! init(LogLevel::Info).expect("initialize the harness logger");
//!
//! harness_log::info("my-component", "something happened");
//! harness_log::warn("my-component", "something suspicious");
//! harness_log::error("my-component", "something broke");
//! harness_log::debug("my-component", "diagnostic detail");
//! ```
//!
//! Because this is only a backend for the [`log`] facade, any `log`-compatible
//! macro (`log::info!`, etc.) also works once the logger is installed.
//!
//! ## Log level configuration
//!
//! The level is resolved by the rest of the harness (see `harness-config`) and
//! handed here as a [`LogLevel`]. [`init`] is **idempotent** in the sense that it
//! never panics: the [`log`] facade can only host one global logger, so a second
//! [`init`] returns an error instead of panicking.

use chrono::Utc;
use log::{Level, LevelFilter, Log, Record};
use std::fmt::Display;

/// A log level, mirroring the standard [`log`] levels but with the friendly
/// names the harness prints (`WARNING` rather than `WARN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    /// `TRACE` — the most verbose level.
    Trace,

    /// `DEBUG` — diagnostic detail.
    Debug,

    /// `INFO` — ordinary, expected progress.
    Info,

    /// `WARNING` — something unexpected but not fatal.
    Warning,

    /// `ERROR` — a failure that was surfaced.
    Error,
}

impl LogLevel {
    /// Parse a level from a case-insensitive string.
    ///
    /// Accepts the canonical names plus a few common aliases (`warn`/`WARNING`,
    /// `error`/`ERROR`). Anything else returns an [`Err`] describing the valid
    /// values, so a typo in the config surfaces clearly rather than silently
    /// falling back.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "trace" => Ok(LogLevel::Trace),
            "debug" => Ok(LogLevel::Debug),
            "info" | "information" | "informational" => Ok(LogLevel::Info),
            "warn" | "warning" => Ok(LogLevel::Warning),
            "error" | "err" => Ok(LogLevel::Error),
            other => Err(format!(
                "unknown log level '{other}' (expected one of: trace, debug, info, warning, error)"
            )),
        }
    }

    /// The equivalent [`log`] level filter (what threshold the installed logger uses).
    fn to_level_filter(self) -> LevelFilter {
        match self {
            LogLevel::Trace => LevelFilter::Trace,
            LogLevel::Debug => LevelFilter::Debug,
            LogLevel::Info => LevelFilter::Info,
            LogLevel::Warning => LevelFilter::Warn,
            LogLevel::Error => LevelFilter::Error,
        }
    }
}

/// The stdout backend installed into the [`log`] facade.
struct StdoutLogger {
    level: LevelFilter,
}

impl Log for StdoutLogger {
    /// Everything at or below the configured level is eligible; finer filtering
    /// is the global max-level gate set by [`init`].
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        // Guard here too, in case the global max level was raised after init.
        if record.level() > self.level {
            return;
        }
        // `args()` is a lazy `fmt::Arguments`; materialize it so the shared
        // `render_line` (also exercised by the unit tests) formats it.
        let message = format!("{}", record.args());
        let line = render_line(record.target(), record.level(), &message);
        println!("{line}");
    }

    fn flush(&self) {}
}

/// The friendly level label printed in the log line (`WARN` → `WARNING`).
fn level_label(level: Level) -> &'static str {
    match level {
        Level::Trace => "TRACE",
        Level::Debug => "DEBUG",
        Level::Info => "INFO",
        Level::Warn => "WARNING",
        Level::Error => "ERROR",
    }
}

/// The current date as `YYYY-MM-DD`, per the wall clock (UTC).
fn current_date_string() -> String {
    Utc::now().format("%Y-%m-%d").to_string()
}

/// Render a full log line without touching the global logger, so the format is
/// unit-testable in isolation.
fn render_line(target: &str, level: Level, message: &str) -> String {
    format!(
        "{} - [{}] - {} - {}",
        current_date_string(),
        target,
        level_label(level),
        message
    )
}

/// Install the stdout logger for the [`log`] facade and set the log level.
///
/// Call this **once** at startup with the level resolved from the harness
/// configuration. It never panics: the facade can host only one global logger,
/// so a second call returns an [`Err`] instead of overwriting it.
pub fn init(level: LogLevel) -> Result<(), String> {
    let filter = level.to_level_filter();
    // Leak the logger: the facade requires a `&'static dyn Log`, and one logger
    // lives for the lifetime of the process.
    let logger: &'static dyn Log = Box::leak(Box::new(StdoutLogger { level: filter }));
    log::set_logger(logger)
        .map_err(|_| "harness-log: logger already initialized".to_string())?;
    log::set_max_level(filter);
    Ok(())
}

/// Log a message at the **info** level from `component`.
pub fn info(component: &str, message: impl Display) {
    log::info!(target: component, "{message}");
}

/// Log a message at the **warning** level from `component`.
pub fn warn(component: &str, message: impl Display) {
    log::warn!(target: component, "{message}");
}

/// Log a message at the **error** level from `component`.
pub fn error(component: &str, message: impl Display) {
    log::error!(target: component, "{message}");
}

/// Log a message at the **debug** level from `component`.
pub fn debug(component: &str, message: impl Display) {
    log::debug!(target: component, "{message}");
}

/// Log a message at the **trace** level from `component`.
pub fn trace(component: &str, message: impl Display) {
    log::trace!(target: component, "{message}");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_parse_case_insensitively_and_with_aliases() {
        assert_eq!(LogLevel::parse("TRACE").unwrap(), LogLevel::Trace);
        assert_eq!(LogLevel::parse("debug").unwrap(), LogLevel::Debug);
        assert_eq!(LogLevel::parse("Info").unwrap(), LogLevel::Info);
        assert_eq!(LogLevel::parse("WARNING").unwrap(), LogLevel::Warning);
        assert_eq!(LogLevel::parse("warn").unwrap(), LogLevel::Warning);
        assert_eq!(LogLevel::parse("error").unwrap(), LogLevel::Error);
        assert_eq!(LogLevel::parse("err").unwrap(), LogLevel::Error);
        assert!(LogLevel::parse("bogus").is_err());
    }

    #[test]
    fn render_line_matches_the_documented_shape() {
        // The message may itself contain `{`/`}` — it is an argument, not a format.
        let line = render_line("my-component", Level::Info, "value {100} done");
        assert!(line.starts_with("20")); // a year, e.g. 2025-
        assert!(line.contains("- [my-component] - INFO - value {100} done"));
        assert_eq!(line.split(" - ").collect::<Vec<_>>().len(), 4);
    }

    #[test]
    fn date_string_is_yyyymmdd() {
        let date = current_date_string();
        let parts: Vec<&str> = date.split('-').collect();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0].len(), 4);
        assert_eq!(parts[1].len(), 2);
        assert_eq!(parts[2].len(), 2);
    }

    #[test]
    fn init_installs_once_and_reinit_is_rejected() {
        match init(LogLevel::Info) {
            // First init installed the logger; a second must be rejected by the facade.
            Ok(()) => assert!(init(LogLevel::Info).is_err()),
            // The logger was already installed (e.g. by another test in this binary): nothing to assert.
            Err(_) => {}
        }
    }
}
