//! iskin_logger -- singleton, write-and-flush logger for all IskIn streams.
//!
//! Call [`init`] once at startup with the directory that will hold the log
//! files. Each process run writes to its own file, named after the UTC
//! start time with second precision. Name collisions (two runs started in
//! the same second) are resolved by appending `_1`, `_2`, ... to the name.
//!
//! Every entry is written and flushed immediately -- safe for crash forensics.
//!
//! ```ignore
//! let log_path = iskin_logger::init(&storage_path.join("logs"));
//! log!(Level::Error, "cannot open {}: {}", path, err);
//! ```

// The logger's last-resort fallback writes straight to stderr when it
// cannot write to its own log file (avoids recursive failure).
#![allow(clippy::print_stderr)]

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Seconds in a day -- used to split epoch seconds into date + time.
const SECONDS_PER_DAY: u64 = 86_400;

/// Upper bound on collision suffixes tried before giving up. Reaching it
/// means the same second produced an absurd number of runs -- almost
/// certainly a bug elsewhere, so fail fast (P17) rather than loop forever.
const MAX_COLLISION_SUFFIX: u32 = 1000;

// ── Level ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Debug,
    Info,
    Warning,
    Error,
    Critical,
}

impl std::fmt::Display for Level {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Level::Debug => write!(formatter, "DEBUG"),
            Level::Info => write!(formatter, "INFO"),
            Level::Warning => write!(formatter, "WARN"),
            Level::Error => write!(formatter, "ERROR"),
            Level::Critical => write!(formatter, "CRIT"),
        }
    }
}

// ── Singleton ───────────────────────────────────────────────────────────

static INSTANCE: std::sync::OnceLock<Mutex<LoggerInner>> = std::sync::OnceLock::new();

/// Best-effort hostname: `HOSTNAME` on Unix, `COMPUTERNAME` on Windows.
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .unwrap_or_else(|_| "unknown".to_string())
}

/// One-line startup header describing the machine the process runs on.
fn startup_header() -> String {
    let cpus = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(0);
    format!(
        "[{}] === host={} os={} arch={} cpus={cpus} pid={} ===\n",
        format_timestamp(now_epoch_secs(), 0),
        hostname(),
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::process::id(),
    )
}

/// Initialise the logger. Call once at startup, before any `log!()` calls.
///
/// `logs_dir` is the directory that will hold the log files. The logger
/// creates it if missing, then opens a new per-run log file inside it,
/// named `<UTC timestamp>.log` (second precision). Returns the path of the
/// file actually created so the caller can tell the user where logs go.
///
/// # Panics
///
/// Panics if called more than once, or if the directory/file cannot be
/// created. Both are startup programmer/environment errors that must
/// surface immediately (P17), not be papered over with a logger that
/// silently drops everything.
pub fn init(logs_dir: &Path) -> PathBuf {
    if INSTANCE.get().is_some() {
        panic!("iskin_logger::init called more than once");
    }
    let (mut inner, path) = LoggerInner::open(logs_dir).unwrap_or_else(|error| {
        panic!(
            "iskin_logger: cannot create log file in '{}': {error}",
            logs_dir.display()
        )
    });
    inner.write(&startup_header());
    INSTANCE
        .set(Mutex::new(inner))
        .unwrap_or_else(|_| panic!("iskin_logger::init called more than once"));
    path
}

/// The write-and-flush log macro. Use like `format!()`:
///
/// ```ignore
/// log!(Level::Error, "cannot open {}: {}", path, err);
/// log!(Level::Debug, "selector returned {} facts", count);
/// ```
#[macro_export]
macro_rules! log {
    ($level:expr, $($arg:tt)*) => {
        $crate::emit(
            $level,
            &format!($($arg)*),
            file!(),
            line!(),
            std::thread::current().name().unwrap_or("unnamed"),
        );
    };
}

/// Emit a log entry. Called by the `log!` macro -- you can also call it
/// directly when the format string is built by the caller.
///
/// Format: `[YYYY-MM-DD HH:MM:SS.mmm] [THREAD_ID THREAD_NAME] [FILE:LINE] [LEVEL] "MESSAGE"\n`
pub fn emit(level: Level, message: &str, file: &str, line: u32, thread_name: &str) {
    // std's ThreadId is the platform-independent thread identifier
    // (process-local, not the OS tid). `as_u64()` is still unstable, so we
    // render its Debug form `ThreadId(N)`.
    let thread_id = std::thread::current().id();
    let timestamp = match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration,
        Err(error) => {
            // Clock is before the Unix epoch -- cannot produce a timestamp.
            // Leave a trace on stderr (TR2) instead of silently dropping.
            eprintln!("iskin_logger: system clock before Unix epoch ({error}); entry dropped: {file}:{line} [{level}] {message}");
            return;
        }
    };

    let entry = format!(
        "[{ts}] [{thread_id:?} {thread_name}] [{file}:{line}] [{level}] \"{message}\"\n",
        ts = format_timestamp(timestamp.as_secs(), timestamp.subsec_millis()),
    );

    match INSTANCE.get() {
        Some(guard) => {
            // A poisoned mutex means another thread panicked mid-write. Fail
            // fast -- we cannot log through a logger whose own mutex is poisoned.
            // (`expect_log` is NOT used here: it logs via this same logger,
            // which would deadlock on re-entering `emit`.)
            let mut logger = guard
                .lock()
                .unwrap_or_else(|poisoned| panic!("iskin_logger mutex poisoned: {poisoned:?}"));
            logger.write(&entry);
        }
        None => {
            // Logger not initialised -- leave a trace on stderr (TR2) so the
            // entry is not lost without a witness.
            eprint!("iskin_logger (uninitialised): {entry}");
        }
    }
}

/// Extension trait: like [`Result::expect`] / [`Option::expect`], but logs the
/// failure through `iskin_logger` before panicking, so the error is visible in
/// the log file and not only on stderr.
///
/// `#[track_caller]` makes the log entry and panic point at the call site,
/// not at this helper.
pub trait ExpectLog<T> {
    #[track_caller]
    fn expect_log(self, msg: &str) -> T;
}

impl<T, E: std::fmt::Debug> ExpectLog<T> for Result<T, E> {
    #[track_caller]
    fn expect_log(self, msg: &str) -> T {
        match self {
            Ok(value) => value,
            Err(error) => {
                log!(Level::Error, "{msg}: {error:?}");
                panic!("{msg}: {error:?}");
            }
        }
    }
}

impl<T> ExpectLog<T> for Option<T> {
    #[track_caller]
    fn expect_log(self, msg: &str) -> T {
        match self {
            Some(value) => value,
            None => {
                log!(Level::Error, "{msg}");
                panic!("{msg}");
            }
        }
    }
}

// ── Inner writer ────────────────────────────────────────────────────────

struct LoggerInner {
    writer: BufWriter<File>,
}

impl LoggerInner {
    /// Open a new per-run log file inside `logs_dir`.
    ///
    /// Creates the directory if missing, derives the file name from the
    /// current UTC time, and resolves any name collision by appending a
    /// numeric suffix. Returns the writer and the path of the created file.
    fn open(logs_dir: &Path) -> Result<(Self, PathBuf), std::io::Error> {
        Self::open_with_timestamp(logs_dir, now_epoch_secs())
    }

    /// Like [`Self::open`], but with an explicit timestamp. Test-only hook
    /// that lets collision resolution be exercised deterministically.
    fn open_with_timestamp(
        logs_dir: &Path,
        epoch_secs: u64,
    ) -> Result<(Self, PathBuf), std::io::Error> {
        std::fs::create_dir_all(logs_dir)?;

        let base_name = format_log_name(epoch_secs);

        for suffix in 0..MAX_COLLISION_SUFFIX {
            let file_name = if suffix == 0 {
                format!("{base_name}.log")
            } else {
                format!("{base_name}_{suffix}.log")
            };
            let path = logs_dir.join(file_name);
            // create_new is atomic -- a concurrent process cannot win the
            // same name (no check-then-create race).
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => {
                    return Ok((
                        Self {
                            writer: BufWriter::new(file),
                        },
                        path,
                    ))
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error),
            }
        }

        Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "no free log file name in '{}' after {MAX_COLLISION_SUFFIX} attempts",
                logs_dir.display()
            ),
        ))
    }

    fn write(&mut self, entry: &str) {
        // A failing log write has no recovery path -- the log IS the error
        // channel. Leave a trace on stderr (TR2) and carry on.
        if let Err(error) = self.writer.write_all(entry.as_bytes()) {
            eprintln!("iskin_logger: write failed: {error}");
            return;
        }
        if let Err(error) = self.writer.flush() {
            eprintln!("iskin_logger: flush failed: {error}");
        }
    }
}

// ── File naming ─────────────────────────────────────────────────────────

/// Current time as whole seconds since the Unix epoch (UTC).
///
/// Falls back to `0` (1970-01-01) if the system clock is before the epoch --
/// an unrecoverable clock state where no meaningful filename is possible.
fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Split epoch seconds into UTC calendar components: year, month, day,
/// hour, minute, second.
fn civil_components(epoch_secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (epoch_secs / SECONDS_PER_DAY) as i64;
    let seconds_of_day = epoch_secs % SECONDS_PER_DAY;

    let (year, month, day) = civil_from_days(days);
    let hour = (seconds_of_day / 3600) as u32;
    let minute = ((seconds_of_day % 3600) / 60) as u32;
    let second = (seconds_of_day % 60) as u32;

    (year, month, day, hour, minute, second)
}

/// Render UTC calendar date+time from epoch seconds as `YYYY-MM-DD_HH-MM-SS`.
///
/// Second precision, no colons (colons are illegal in file names on Windows).
fn format_log_name(epoch_secs: u64) -> String {
    let (year, month, day, hour, minute, second) = civil_components(epoch_secs);
    format!("{year:04}-{month:02}-{day:02}_{hour:02}-{minute:02}-{second:02}")
}

/// Render UTC calendar date+time from epoch seconds and milliseconds as
/// `YYYY-MM-DD HH:MM:SS.mmm` -- the human-readable log-entry timestamp.
fn format_timestamp(epoch_secs: u64, millis: u32) -> String {
    let (year, month, day, hour, minute, second) = civil_components(epoch_secs);
    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}.{millis:03}")
}

/// Convert days since the Unix epoch to a proleptic Gregorian calendar date.
///
/// Howard Hinnant's `civil_from_days` -- the standard constant-free
/// conversion, chosen so the crash-forensics logger stays dependency-free.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u64; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365; // [0, 399]
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100); // [0, 365]
    let month_prime = (5 * day_of_year + 2) / 153; // [0, 11]
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32; // [1, 31]
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32; // [1, 12]
    (year + if month <= 2 { 1 } else { 0 }, month, day)
}

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    // The logger is a process-global singleton (`OnceLock`), so every test
    // touching `init` must run in one deterministic sequence -- parallel
    // `#[test]` functions would race on `init`. A single lifecycle test
    // drives: log-before-init → init → log → read-back. Pure helpers
    // (`format_log_name`, collision resolution) are tested separately.

    #[test]
    fn logger_lifecycle() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_dir = tmp.path();

        // 1. Logging before init must not panic (entry goes to stderr),
        //    and must not create any file.
        log!(Level::Debug, "before init -- dropped to stderr");
        let entries_before: Vec<PathBuf> = std::fs::read_dir(logs_dir)
            .expect("read logs dir")
            .map(|entry| entry.expect("dir entry").path())
            .collect();
        assert!(entries_before.is_empty(), "no files before init");

        // 2. Init creates the log file and returns its path.
        let path = init(logs_dir);
        assert!(path.exists(), "log file must exist after init");
        assert!(
            path.starts_with(logs_dir),
            "log file must live inside the logs dir"
        );
        assert!(
            is_base_log_name(path.file_name().unwrap().to_str().unwrap()),
            "unexpected log file name: {}",
            path.display()
        );

        // 3. Entries with varied format arguments are written and flushed.
        log!(Level::Info, "test message {}", 42);
        log!(Level::Error, "error: {}", "disk full");
        log!(Level::Warning, "{} plus {} equals {}", 1, 2, 1 + 2);

        // 4. Read back -- flush already happened, no drop/close needed.
        let mut contents = String::new();
        std::fs::File::open(&path)
            .unwrap()
            .read_to_string(&mut contents)
            .unwrap();

        assert!(contents.contains("INFO"), "should have INFO entry");
        assert!(
            contents.contains("\"test message 42\""),
            "should have message text"
        );
        assert!(contents.contains("ERROR"), "should have ERROR entry");
        assert!(
            contents.contains("\"error: disk full\""),
            "should have error text"
        );
        assert!(
            contents.contains("\"1 plus 2 equals 3\""),
            "should format multiple args"
        );
        assert!(
            !contents.contains("before init"),
            "pre-init entry must not reach the file"
        );
        assert!(contents.contains("lib.rs"), "should have file name");
        assert!(
            contents.contains("logger_lifecycle"),
            "should have thread (test) name"
        );

        // 5. A second init must panic.
        let second_init = std::panic::catch_unwind(|| init(logs_dir));
        assert!(second_init.is_err(), "second init call must panic");
    }

    #[test]
    fn open_resolves_collisions_with_numeric_suffix() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path();
        let epoch = 951_782_400; // 2000-02-29 00:00:00 UTC

        // Pre-create the base name and the `_1` name.
        std::fs::File::create(dir.join("2000-02-29_00-00-00.log")).expect("create base");
        std::fs::File::create(dir.join("2000-02-29_00-00-00_1.log")).expect("create _1");

        let (inner, path) = LoggerInner::open_with_timestamp(dir, epoch).expect("open");
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            "2000-02-29_00-00-00_2.log"
        );
        assert!(path.exists(), "resolved file must be created");
        drop(inner);
    }

    #[test]
    fn format_log_name_epoch_zero() {
        assert_eq!(format_log_name(0), "1970-01-01_00-00-00");
    }

    #[test]
    fn format_log_name_last_second_of_day() {
        assert_eq!(format_log_name(86_399), "1970-01-01_23-59-59");
    }

    #[test]
    fn format_log_name_rolls_to_next_day() {
        assert_eq!(format_log_name(86_400), "1970-01-02_00-00-00");
    }

    #[test]
    fn format_log_name_leap_day() {
        // 2000-02-29 00:00:00 UTC (2000 is a leap year).
        assert_eq!(format_log_name(951_782_400), "2000-02-29_00-00-00");
    }

    #[test]
    fn format_log_name_day_after_leap_day() {
        assert_eq!(format_log_name(951_868_800), "2000-03-01_00-00-00");
    }

    #[test]
    fn format_timestamp_readable_utc() {
        // 2000-02-29 00:00:00.123 UTC.
        assert_eq!(
            format_timestamp(951_782_400, 123),
            "2000-02-29 00:00:00.123"
        );
    }

    #[test]
    fn level_display() {
        assert_eq!(Level::Debug.to_string(), "DEBUG");
        assert_eq!(Level::Info.to_string(), "INFO");
        assert_eq!(Level::Warning.to_string(), "WARN");
        assert_eq!(Level::Error.to_string(), "ERROR");
        assert_eq!(Level::Critical.to_string(), "CRIT");
    }

    #[test]
    fn level_ordering() {
        assert!(Level::Debug < Level::Info);
        assert!(Level::Info < Level::Warning);
        assert!(Level::Warning < Level::Error);
        assert!(Level::Error < Level::Critical);
    }

    /// Whether `name` looks like `YYYY-MM-DD_HH-MM-SS.log` (a base log name,
    /// no collision suffix -- a fresh directory always produces one).
    fn is_base_log_name(name: &str) -> bool {
        let Some(stem) = name.strip_suffix(".log") else {
            return false;
        };
        let bytes = stem.as_bytes();
        bytes.len() == 19
            && bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[10] == b'_'
            && bytes[13] == b'-'
            && bytes[16] == b'-'
            && bytes
                .iter()
                .enumerate()
                .all(|(i, &byte)| [4, 7, 10, 13, 16].contains(&i) || byte.is_ascii_digit())
    }
}
