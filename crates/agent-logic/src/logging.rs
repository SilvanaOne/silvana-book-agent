//! The agents' logging: LOG_DESTINATION=console|file, LOG_DIR and LOG_FILE_PREFIX; in signer mode
//! the lines also go to the store (`store_logs`, off with LOG_STORE=off).

use std::path::Path;

use anyhow::{Context, Result};
use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::filter::{filter_fn, FilterFn};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

/// The target of lines meant for the store only, such as a command's last error.
pub const STORE_ONLY: &str = "store_only";

/// Initialize the tracing subscriber.
///
/// - `verbose`: if true, sets debug level for the given `crate_names`
/// - `crate_names`: crate names to enable at debug level when verbose
/// - `default_log_prefix`: LOG_FILE_PREFIX fallback when LOG_DESTINATION=file
///
/// Fails when the log directory or file cannot be opened. A subscriber that is
/// already installed is kept, with a warning.
pub fn init_logging(verbose: bool, crate_names: &[&str], default_log_prefix: &str) -> Result<()> {
    let filter = filter(verbose, crate_names, std::env::var(EnvFilter::DEFAULT_ENV).ok().as_deref());

    let (shipper, not_started) = match crate::store_logs::start_for_installed() {
        Ok(shipper) => (shipper, None),
        Err(e) => (None, Some(e)),
    };
    let installed = if logs_to_file() {
        let log_dir = std::env::var("LOG_DIR").unwrap_or_else(|_| "./logs".to_string());
        let log_prefix = std::env::var("LOG_FILE_PREFIX")
            .unwrap_or_else(|_| default_log_prefix.to_string());
        let file_appender = daily_appender(Path::new(&log_dir), &log_prefix)?;
        let (non_blocking, guard) = spawn_log_writer(file_appender);
        std::mem::forget(guard);
        tracing_subscriber::registry()
            .with(fmt::layer().with_writer(non_blocking).with_ansi(true).with_filter(console_only()))
            .with(shipper.as_ref().map(crate::store_logs::layer))
            .with(filter)
            .try_init()
    } else {
        tracing_subscriber::registry()
            .with(fmt::layer().with_filter(console_only()))
            .with(shipper.as_ref().map(crate::store_logs::layer))
            .with(filter)
            .try_init()
    };
    if let Err(e) = installed {
        tracing::warn!("logging was already initialised; keeping the existing subscriber: {e}");
    }
    if let Some(e) = not_started {
        tracing::warn!("the logs stay on this host: {e:#}");
    }
    Ok(())
}

/// RUST_LOG's directives (`rust_log`, when they parse), else the defaults; either way a command's
/// last error passes, for the store.
fn filter(verbose: bool, crate_names: &[&str], rust_log: Option<&str>) -> EnvFilter {
    let filter = if verbose {
        let debug_directives: Vec<String> = crate_names
            .iter()
            .map(|name| format!("{}=debug", name))
            .collect();
        EnvFilter::new(format!("{},info", debug_directives.join(",")))
    } else {
        rust_log.and_then(|value| EnvFilter::builder().parse(value).ok()).unwrap_or_else(|| {
            let info_directives: Vec<String> = crate_names
                .iter()
                .map(|name| format!("{}=info", name))
                .collect();
            EnvFilter::new(format!("{},warn", info_directives.join(",")))
        })
    };
    match format!("{STORE_ONLY}=error").parse() {
        Ok(directive) => filter.add_directive(directive),
        Err(_) => filter,
    }
}

/// The console's lines: all but those for the store only.
fn console_only() -> FilterFn<impl Fn(&tracing::Metadata<'_>) -> bool> {
    filter_fn(|meta| meta.target() != STORE_ONLY)
}

/// Whether LOG_DESTINATION=file sends the logs to a file; otherwise they go to stdout.
pub fn logs_to_file() -> bool {
    std::env::var("LOG_DESTINATION").is_ok_and(|d| d.eq_ignore_ascii_case("file"))
}

/// Daily-rotated appender for `<dir>/<prefix>.<date>`, creating `dir` if needed.
fn daily_appender(dir: &Path, prefix: &str) -> Result<RollingFileAppender> {
    RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix(prefix)
        .build(dir)
        .with_context(|| format!("cannot open log directory {}", dir.display()))
}

// Startup-only exception: the writer thread is spawned once, before any work starts.
#[expect(clippy::disallowed_methods, reason = "startup-only; tracing-appender has no fallible spawn")]
fn spawn_log_writer(
    appender: RollingFileAppender,
) -> (tracing_appender::non_blocking::NonBlocking, tracing_appender::non_blocking::WorkerGuard) {
    tracing_appender::non_blocking(appender)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_log_directory_under_a_file_is_an_error() {
        let base = std::env::temp_dir().join(format!("agent-logging-{}", std::process::id()));
        std::fs::create_dir_all(&base).unwrap();
        let file = base.join("not-a-dir");
        std::fs::write(&file, b"x").unwrap();
        let err = daily_appender(&file.join("logs"), "agent").unwrap_err();
        assert!(format!("{err:#}").contains("cannot open log directory"), "{err:#}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A shipper whose batches land in the returned list.
    fn shipper() -> (std::sync::Arc<crate::store_logs::Shipper>, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let got = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let keep = std::sync::Arc::clone(&got);
        let send: crate::store_logs::Deliver = Box::new(move |batch| {
            keep.lock().unwrap().extend(batch.into_iter().map(|e| e.line));
            Ok(())
        });
        let limits = crate::store_logs::Limits { tick: std::time::Duration::from_secs(30), ..Default::default() };
        (crate::store_logs::Shipper::start(None, limits, Vec::new(), send).unwrap(), got)
    }

    // A RUST_LOG with no global level still lets a command's last error reach the store
    #[test]
    fn ar10_a_rust_log_without_a_global_level_keeps_the_last_error() {
        let (shipper, got) = shipper();
        let subscriber = tracing_subscriber::registry()
            .with(crate::store_logs::layer(&shipper))
            .with(filter(false, &["cloud_agent"], Some("cloud_agent=info")));
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: STORE_ONLY, "the last error");
            tracing::error!(target: "agent_logic::settlement", "not in RUST_LOG");
        });
        shipper.flush(std::time::Duration::from_secs(5));
        let lines = got.lock().unwrap().clone();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("the last error"), "{lines:?}");
        shipper.stop();
    }

    // The last error goes to the store, not to the console that already showed it
    #[test]
    fn ar16_the_last_error_reaches_the_store_but_not_the_console() {
        let console = crate::test_logs::LogBuf::default();
        let (shipper, got) = shipper();
        let subscriber = tracing_subscriber::registry()
            .with(fmt::layer().with_writer(console.clone()).with_ansi(false).with_filter(console_only()))
            .with(crate::store_logs::layer(&shipper))
            .with(filter(false, &["agent_logic"], None));
        tracing::subscriber::with_default(subscriber, || {
            tracing::error!(target: STORE_ONLY, "the last error");
            tracing::error!(target: "agent_logic::settlement", "on both");
        });
        shipper.flush(std::time::Duration::from_secs(5));
        assert_eq!((console.count("the last error"), console.count("on both")), (0, 1));
        let lines = got.lock().unwrap().clone();
        assert!(lines.iter().any(|l| l.contains("the last error")) && lines.iter().any(|l| l.contains("on both")), "{lines:?}");
        shipper.stop();
    }

    #[test]
    fn a_missing_log_directory_is_created() {
        let base = std::env::temp_dir().join(format!("agent-logging-new-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("nested").join("logs");
        let appender = daily_appender(&dir, "agent").unwrap();
        drop(appender);
        let entries: Vec<_> = std::fs::read_dir(&dir).unwrap().collect();
        assert_eq!(entries.len(), 1, "the first log file is created up front");
        let _ = std::fs::remove_dir_all(&base);
    }
}
