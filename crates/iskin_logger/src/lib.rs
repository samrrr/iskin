//! iskin_logger -- singleton, write-and-flush logger for all IskIn streams.
//!
//! Call [`init`] once at startup with the log file path. Then use the
//! [`log!`] macro from any crate. Every entry is written and flushed
//! immediately -- safe for crash forensics.
//!
//! ```ignore
//! iskin_logger::init("iskin.log");
//! log!(Level::Error, "cannot open {}: {}", path, err);
//! ```

use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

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

/// Initialise the logger. Call once at startup, before any `log!()` calls.
///
/// # Panics
///
/// Panics if called more than once or if the log file cannot be opened.
/// Both are startup programmer/environment errors that must surface
/// immediately (P17), not be papered over with a logger that silently
/// drops everything.
pub fn init(path: &str) {
    let inner = LoggerInner::open(path)
        .unwrap_or_else(|error| panic!("iskin_logger: cannot open log file '{path}': {error}"));
    INSTANCE
        .set(Mutex::new(inner))
        .unwrap_or_else(|_| panic!("iskin_logger::init called more than once"));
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
/// Format: `[SEC.MSEC] [THREAD] [FILE:LINE] [LEVEL] "MESSAGE"\n`
pub fn emit(level: Level, message: &str, file: &str, line: u32, thread: &str) {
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
        "[{}.{:03}] [{}] [{}:{}] [{level}] \"{message}\"\n",
        timestamp.as_secs(),
        timestamp.subsec_millis(),
        thread,
        file,
        line,
    );

    match INSTANCE.get() {
        Some(guard) => {
            // A poisoned mutex only means another thread panicked mid-write;
            // the inner writer is still usable, so recover it and keep logging.
            let mut logger = guard
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            logger.write(&entry);
        }
        None => {
            // Logger not initialised -- leave a trace on stderr (TR2) so the
            // entry is not lost without a witness.
            eprint!("iskin_logger (uninitialised): {entry}");
        }
    }
}

// ── Inner writer ────────────────────────────────────────────────────────

struct LoggerInner {
    writer: BufWriter<File>,
}

impl LoggerInner {
    fn open(path: &str) -> Result<Self, std::io::Error> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Self {
            writer: BufWriter::new(file),
        })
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

// ── Tests ───────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    // The logger is a process-global singleton (`OnceLock`), so every test
    // touching it must run in one deterministic sequence -- parallel
    // `#[test]` functions would race on `init`. A single lifecycle test
    // drives: log-before-init → init → log → read-back (same approach as
    // iskin_config).
    #[test]
    fn logger_lifecycle() {
        let path = "/tmp/iskin-logger-test.log";
        let _ = std::fs::remove_file(path);

        // 1. Logging before init must not panic (entry goes to stderr).
        log!(Level::Debug, "before init -- dropped to stderr");

        // 2. Init opens the file and installs the singleton.
        init(path);

        // 3. Entries with varied format arguments are written and flushed.
        log!(Level::Info, "test message {}", 42);
        log!(Level::Error, "error: {}", "disk full");
        log!(Level::Warning, "{} plus {} equals {}", 1, 2, 1 + 2);

        // 4. Read back -- flush already happened, no drop/close needed.
        let mut contents = String::new();
        std::fs::File::open(path)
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
        let second_init = std::panic::catch_unwind(|| init(path));
        assert!(second_init.is_err(), "second init call must panic");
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
}
