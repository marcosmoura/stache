//! Host logging to standard error and, optionally, a log file.
//!
//! The logger is injected into the registry; there is no process-wide logging
//! facade. The shared [`LogFilter`] is updated by accepted `global.toml`
//! reloads, so a level edit takes effect without restarting the host. The same
//! filter carries `[logging] debug`: while it is on, every record that passes
//! the level is also appended to `stache.log` in the build's log directory
//! (`~/Library/Logs/Stache`, or the development build's own folder beside it). The
//! file is rotated once to `stache.log.1` before it would pass
//! [`MAX_LOG_FILE_BYTES`] and is closed again when `debug` is turned off. A
//! file that cannot be opened or written is reported once on stderr and never
//! stops the host.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use stache_sdk::{LogFilter, LogRecord, Logger};

/// The log file name inside the log directory.
pub const LOG_FILE_NAME: &str = "stache.log";

/// The name the full log file is renamed to, replacing any earlier one.
pub const ROTATED_LOG_FILE_NAME: &str = "stache.log.1";

/// The size a log file may not pass: the next line that would exceed it
/// rotates the file first.
pub const MAX_LOG_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Writes filtered records to standard error and, while the filter's debug
/// switch is on, to the log file.
#[derive(Debug, Clone)]
pub struct StderrLogger {
    filter: Arc<LogFilter>,
    file: Option<Arc<LogFile>>,
}

impl StderrLogger {
    /// Creates a logger using the shared live filter. It never writes a file.
    #[must_use]
    pub const fn new(filter: Arc<LogFilter>) -> Self { Self { filter, file: None } }

    /// Adds the debug log file in `directory`, written only while the filter's
    /// debug switch is on.
    #[must_use]
    pub fn with_log_file(self, directory: PathBuf) -> Self {
        self.with_capped_log_file(directory, MAX_LOG_FILE_BYTES)
    }

    /// Like [`StderrLogger::with_log_file`] with an explicit rotation size. A
    /// test seam: production uses [`MAX_LOG_FILE_BYTES`].
    #[must_use]
    pub fn with_capped_log_file(mut self, directory: PathBuf, cap: u64) -> Self {
        self.file = Some(Arc::new(LogFile::new(directory, cap)));
        self
    }
}

impl Logger for StderrLogger {
    fn log(&self, record: LogRecord) {
        if !self.filter.allows(record.level) {
            return;
        }
        let text = format!(
            "stache: {} {}.{}: {}",
            record.level, record.module, record.operation, record.message
        );
        let _ = writeln!(std::io::stderr().lock(), "{text}");
        if let Some(file) = &self.file {
            file.write(self.filter.debug(), &text);
        }
    }
}

/// The optional log file: an open handle behind one mutex.
///
/// The lock is held only for one `write` of a short line (plus a rotation),
/// never across anything that waits on another party.
#[derive(Debug)]
struct LogFile {
    directory: PathBuf,
    cap: u64,
    state: Mutex<FileState>,
}

#[derive(Debug, Default)]
struct FileState {
    open: Option<OpenLog>,
    /// A failure was already reported since the file was last switched on.
    reported: bool,
}

#[derive(Debug)]
struct OpenLog {
    file: File,
    len: u64,
}

impl LogFile {
    fn new(directory: PathBuf, cap: u64) -> Self {
        Self {
            directory,
            cap,
            state: Mutex::new(FileState::default()),
        }
    }

    /// Appends one timestamped line while `enabled`; closes the file otherwise.
    fn write(&self, enabled: bool, text: &str) {
        let line = format!("{} {text}\n", format_timestamp(SystemTime::now()));
        let failure = self.update(enabled, &line);
        if let Some(error) = failure {
            let _ = writeln!(
                io::stderr().lock(),
                "stache: warn host.start: cannot write the debug log file in {}: {error}",
                self.directory.display()
            );
        }
    }

    /// Applies the switch and the line under the lock; returns the failure to
    /// report, once per time the file is switched on.
    fn update(&self, enabled: bool, line: &str) -> Option<io::Error> {
        let mut state = lock(&self.state);
        if !enabled {
            state.open = None;
            state.reported = false;
            return None;
        }
        let error = self.append(&mut state.open, line).err()?;
        if state.reported {
            return None;
        }
        state.reported = true;
        drop(state);
        Some(error)
    }

    /// Appends `line`, rotating first when it would pass the cap. On any
    /// failure the handle is dropped, so the next line retries from scratch.
    fn append(&self, slot: &mut Option<OpenLog>, line: &str) -> io::Result<()> {
        let mut log = match slot.take() {
            Some(log) => log,
            None => self.open()?,
        };
        let size = u64::try_from(line.len()).unwrap_or(u64::MAX);
        if log.len > 0 && log.len.saturating_add(size) > self.cap {
            drop(log);
            // A rename replaces any earlier `.1` without following it.
            fs::rename(
                self.directory.join(LOG_FILE_NAME),
                self.directory.join(ROTATED_LOG_FILE_NAME),
            )?;
            log = self.open()?;
        }
        log.file.write_all(line.as_bytes())?;
        log.len = log.len.saturating_add(size);
        *slot = Some(log);
        Ok(())
    }

    /// Opens the log in append mode, creating the private directory on demand.
    /// A symlinked directory or file is refused.
    fn open(&self) -> io::Result<OpenLog> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&self.directory)?;
        require_real(&self.directory, "directory")?;
        let path = self.directory.join(LOG_FILE_NAME);
        match fs::symlink_metadata(&path) {
            Ok(_) => require_real(&path, "file")?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        let file = OpenOptions::new().create(true).append(true).mode(0o600).open(&path)?;
        let len = file.metadata()?.len();
        Ok(OpenLog { file, len })
    }
}

/// Refuses a path that is a symlink or not the expected kind of entry.
fn require_real(path: &Path, what: &str) -> io::Result<()> {
    let kind = fs::symlink_metadata(path)?.file_type();
    let expected = if what == "directory" {
        kind.is_dir()
    } else {
        kind.is_file()
    };
    if expected {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "the log {what} is a symlink or not a regular {what}"
        )))
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `2026-11-28T12:34:56.789Z`: UTC, ISO-8601, millisecond precision.
fn format_timestamp(time: SystemTime) -> String {
    let since = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = since.as_secs();
    let (hour, minute, second) = (seconds / 3600 % 24, seconds / 60 % 60, seconds % 60);
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let shifted = seconds / 86_400 + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z",
        since.subsec_millis()
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use stache_sdk::{LogLevel, ModuleId, Operation};

    use super::*;

    fn logger(directory: &Path, cap: u64) -> (StderrLogger, Arc<LogFilter>) {
        let filter = Arc::new(LogFilter::new(LogLevel::Info));
        let logger = StderrLogger::new(Arc::clone(&filter))
            .with_capped_log_file(directory.to_path_buf(), cap);
        (logger, filter)
    }

    fn record(level: LogLevel, message: &str) -> LogRecord {
        LogRecord {
            level,
            module: ModuleId::new("host"),
            operation: Operation::Start,
            message: message.to_owned(),
        }
    }

    fn contents(directory: &Path, name: &str) -> String {
        fs::read_to_string(directory.join(name)).unwrap_or_default()
    }

    fn is_open(logger: &StderrLogger) -> bool {
        logger.file.as_ref().is_some_and(|file| lock(&file.state).open.is_some())
    }

    #[test]
    fn timestamps_are_utc_iso_8601_with_milliseconds() {
        let at =
            |seconds: u64, millis: u32| UNIX_EPOCH + Duration::new(seconds, millis * 1_000_000);
        assert_eq!(format_timestamp(at(0, 0)), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_timestamp(at(1_000_000_000, 7)),
            "2001-09-09T01:46:40.007Z"
        );
        // A leap day and the end of a year.
        assert_eq!(
            format_timestamp(at(1_709_208_000, 999)),
            "2024-02-29T12:00:00.999Z"
        );
        assert_eq!(
            format_timestamp(at(1_767_225_599, 0)),
            "2025-12-31T23:59:59.000Z"
        );
    }

    #[test]
    fn nothing_is_written_while_debug_is_off() {
        let root = tempfile::tempdir().expect("temp dir");
        let directory = root.path().join("logs");
        let (logger, _filter) = logger(&directory, MAX_LOG_FILE_BYTES);
        logger.log(record(LogLevel::Error, "ignored"));
        assert!(!directory.exists(), "no directory is created while debug is off");
        assert!(!is_open(&logger));
    }

    #[test]
    fn a_line_has_a_timestamp_and_the_stderr_text() {
        let root = tempfile::tempdir().expect("temp dir");
        let directory = root.path().join("Library/Logs/Stache");
        let (logger, filter) = logger(&directory, MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Warn, "tray ready"));
        let text = contents(&directory, LOG_FILE_NAME);
        let line = text.strip_suffix('\n').expect("one newline-terminated line");
        let (stamp, rest) = line.split_once(' ').expect("timestamp and text");
        assert_eq!(rest, "stache: warn host.start: tray ready");
        assert_eq!(stamp.len(), "2026-11-28T12:34:56.789Z".len());
        assert!(stamp.ends_with('Z') && stamp.as_bytes()[10] == b'T', "{stamp}");
    }

    #[test]
    fn the_level_filter_applies_to_the_file() {
        let root = tempfile::tempdir().expect("temp dir");
        let (logger, filter) = logger(root.path(), MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Debug, "below the level"));
        logger.log(record(LogLevel::Info, "at the level"));
        filter.set_level(LogLevel::Debug);
        logger.log(record(LogLevel::Debug, "now allowed"));
        filter.set_level(LogLevel::Error);
        logger.log(record(LogLevel::Warn, "now filtered"));
        let text = contents(root.path(), LOG_FILE_NAME);
        assert_eq!(text.lines().count(), 2, "{text}");
        assert!(text.contains("at the level") && text.contains("now allowed"));
        assert!(!text.contains("below the level") && !text.contains("now filtered"));
    }

    #[test]
    fn the_switch_opens_and_closes_the_file_live() {
        let root = tempfile::tempdir().expect("temp dir");
        let (logger, filter) = logger(root.path(), MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Info, "first"));
        assert!(is_open(&logger));
        filter.set_debug(false);
        logger.log(record(LogLevel::Info, "while off"));
        assert!(!is_open(&logger), "turning debug off closes the file");
        filter.set_debug(true);
        logger.log(record(LogLevel::Info, "again"));
        assert!(is_open(&logger));
        let text = contents(root.path(), LOG_FILE_NAME);
        assert!(text.contains("first") && text.contains("again"));
        assert!(!text.contains("while off"));
        assert_eq!(text.lines().count(), 2);
    }

    #[test]
    fn the_file_is_appended_to_across_launches() {
        let root = tempfile::tempdir().expect("temp dir");
        for message in ["launch one", "launch two"] {
            let (logger, filter) = logger(root.path(), MAX_LOG_FILE_BYTES);
            filter.set_debug(true);
            logger.log(record(LogLevel::Info, message));
        }
        let text = contents(root.path(), LOG_FILE_NAME);
        assert!(text.lines().next().expect("line").ends_with("launch one"));
        assert!(text.lines().nth(1).expect("line").ends_with("launch two"));
    }

    #[test]
    fn the_file_rotates_once_at_the_cap_replacing_the_previous_rotation() {
        let root = tempfile::tempdir().expect("temp dir");
        let cap = 200;
        let (logger, filter) = logger(root.path(), cap);
        filter.set_debug(true);
        for index in 0..30 {
            logger.log(record(
                LogLevel::Info,
                &format!("line {index:02} {}", "x".repeat(20)),
            ));
            let current = fs::metadata(root.path().join(LOG_FILE_NAME)).expect("current").len();
            assert!(current <= cap, "the live file stays within the cap: {current}");
        }
        let current = contents(root.path(), LOG_FILE_NAME);
        let rotated = contents(root.path(), ROTATED_LOG_FILE_NAME);
        assert!(!rotated.is_empty(), "a rotation happened");
        assert!(
            current.contains("line 29"),
            "the newest line is in the fresh file"
        );
        assert!(!rotated.contains("line 00"), "an older rotation was replaced");
        let entries = fs::read_dir(root.path()).expect("dir").count();
        assert_eq!(entries, 2, "only stache.log and stache.log.1 exist");
    }

    #[test]
    fn a_file_over_the_cap_from_an_earlier_launch_rotates_before_the_first_write() {
        let root = tempfile::tempdir().expect("temp dir");
        fs::write(root.path().join(LOG_FILE_NAME), "old\n".repeat(100)).expect("seed");
        let (logger, filter) = logger(root.path(), 100);
        filter.set_debug(true);
        logger.log(record(LogLevel::Info, "fresh"));
        assert_eq!(contents(root.path(), ROTATED_LOG_FILE_NAME), "old\n".repeat(100));
        assert!(contents(root.path(), LOG_FILE_NAME).ends_with("fresh\n"));
        assert_eq!(contents(root.path(), LOG_FILE_NAME).lines().count(), 1);
    }

    #[test]
    fn a_file_that_cannot_be_opened_is_tolerated_and_reported_once() {
        let root = tempfile::tempdir().expect("temp dir");
        let blocker = root.path().join("blocker");
        fs::write(&blocker, "not a directory").expect("blocker");
        let (logger, filter) = logger(&blocker.join("logs"), MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Error, "first"));
        logger.log(record(LogLevel::Error, "second"));
        assert!(!is_open(&logger));
        let reported = logger.file.as_ref().is_some_and(|file| lock(&file.state).reported);
        assert!(reported, "the failure is reported once");
        filter.set_debug(false);
        logger.log(record(LogLevel::Error, "off"));
        let cleared = logger.file.as_ref().is_some_and(|file| !lock(&file.state).reported);
        assert!(cleared, "turning the file off re-arms the report");
    }

    #[test]
    fn a_failure_is_retried_after_the_obstacle_goes_away() {
        let root = tempfile::tempdir().expect("temp dir");
        let directory = root.path().join("logs");
        fs::write(&directory, "in the way").expect("blocker");
        let (logger, filter) = logger(&directory, MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Error, "lost"));
        fs::remove_file(&directory).expect("remove blocker");
        logger.log(record(LogLevel::Error, "kept"));
        let text = contents(&directory, LOG_FILE_NAME);
        assert!(text.contains("kept") && !text.contains("lost"));
    }

    #[test]
    fn a_symlinked_directory_is_refused() {
        let root = tempfile::tempdir().expect("temp dir");
        let target = root.path().join("target");
        fs::create_dir(&target).expect("target");
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        let (logger, filter) = logger(&link, MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Error, "refused"));
        assert!(!is_open(&logger));
        assert_eq!(fs::read_dir(&target).expect("target").count(), 0);
    }

    #[test]
    fn a_symlinked_file_is_refused_and_its_target_untouched() {
        let root = tempfile::tempdir().expect("temp dir");
        let directory = root.path().join("logs");
        fs::create_dir(&directory).expect("directory");
        let outside = root.path().join("outside.txt");
        fs::write(&outside, "keep").expect("outside");
        std::os::unix::fs::symlink(&outside, directory.join(LOG_FILE_NAME)).expect("symlink");
        let (logger, filter) = logger(&directory, MAX_LOG_FILE_BYTES);
        filter.set_debug(true);
        logger.log(record(LogLevel::Error, "refused"));
        assert!(!is_open(&logger));
        assert_eq!(fs::read_to_string(&outside).expect("outside"), "keep");
    }

    #[test]
    fn a_logger_without_a_file_never_writes_one() {
        let filter = Arc::new(LogFilter::new(LogLevel::Info));
        filter.set_debug(true);
        let logger = StderrLogger::new(filter);
        logger.log(record(LogLevel::Error, "stderr only"));
        assert!(logger.file.is_none());
    }
}
