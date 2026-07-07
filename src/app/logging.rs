use std::path::PathBuf;

use flexi_logger::{
    AdaptiveFormat, Age, Cleanup, Criterion, DeferredNow, Duplicate, FileSpec, Logger,
    LoggerHandle, Naming, WriteMode, style,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingConfig {
    pub level: String,
    pub stdout: bool,
    pub file: LoggingFileConfig,
}

impl Default for LoggingConfig {
    fn default() -> Self {
        Self {
            level: "info".to_owned(),
            stdout: true,
            file: LoggingFileConfig::default(),
        }
    }
}

impl LoggingConfig {
    pub fn stdout_only(level: impl Into<String>) -> Self {
        Self {
            level: level.into(),
            stdout: true,
            file: LoggingFileConfig {
                enabled: false,
                ..LoggingFileConfig::default()
            },
        }
    }

    pub fn with_file(mut self, file: LoggingFileConfig) -> Self {
        self.file = file;
        self
    }

    pub fn validate(&self) -> Result<(), LoggingInitError> {
        if !self.stdout && !self.file.enabled {
            return Err(LoggingInitError::NoOutput);
        }

        if let LogRotation::SizeBytes(0) = self.file.rotation {
            return Err(LoggingInitError::InvalidRotationSize);
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggingFileConfig {
    pub enabled: bool,
    pub directory: PathBuf,
    pub rotation: LogRotation,
    pub keep_files: usize,
}

impl Default for LoggingFileConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            directory: PathBuf::from("logs"),
            rotation: LogRotation::Daily,
            keep_files: 14,
        }
    }
}

impl LoggingFileConfig {
    pub fn daily(directory: impl Into<PathBuf>, keep_files: usize) -> Self {
        Self {
            enabled: true,
            directory: directory.into(),
            rotation: LogRotation::Daily,
            keep_files,
        }
    }

    pub fn size_bytes(directory: impl Into<PathBuf>, size_bytes: u64, keep_files: usize) -> Self {
        Self {
            enabled: true,
            directory: directory.into(),
            rotation: LogRotation::SizeBytes(size_bytes),
            keep_files,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogRotation {
    Daily,
    SizeBytes(u64),
}

pub fn init_logging(config: &LoggingConfig) -> Result<LoggerHandle, LoggingInitError> {
    config.validate()?;

    // Concise lines (`YYYY-MM-DD HH:MM:SS` timestamp, no sub-seconds / timezone / file:line —
    // `detailed_format` is too noisy). stdout is colored when it is a terminal (via the adaptive
    // pair, restoring flexi_logger's default coloring that an explicit `.format` would have lost);
    // files stay plain so no ANSI escape codes land in the log file.
    let mut logger = Logger::try_with_env_or_str(&config.level)?
        .write_mode(WriteMode::BufferAndFlush)
        // Distinct per-level colors (palette order: error;warn;info;debug;trace) —
        // ERROR red, WARN amber, INFO green, DEBUG cyan, TRACE grey. Overridable via the
        // `FLEXI_LOGGER_PALETTE` env var.
        .set_palette("196;214;34;44;245".to_owned())
        .format_for_files(concise_log_format)
        .adaptive_format_for_stdout(AdaptiveFormat::Custom(
            concise_log_format,
            concise_log_format_colored,
        ));

    if config.file.enabled {
        logger = logger.log_to_file(FileSpec::default().directory(&config.file.directory));
        if config.stdout {
            logger = logger.duplicate_to_stdout(Duplicate::All);
        }
        logger = logger.rotate(
            rotation_criterion(config.file.rotation),
            Naming::Timestamps,
            Cleanup::KeepLogFiles(config.file.keep_files),
        );
    } else if config.stdout {
        logger = logger.log_to_stdout();
    }

    Ok(logger.start()?)
}

/// Concise log line: `[2026-06-17 10:39:21] INFO [module::path] message`. Trims the sub-second
/// precision, timezone offset, and `file:line` that `flexi_logger::detailed_format` would add.
fn concise_log_format(
    w: &mut dyn std::io::Write,
    now: &mut DeferredNow,
    record: &log::Record,
) -> std::io::Result<()> {
    write!(
        w,
        "[{}] {} [{}] {}",
        now.format("%Y-%m-%d %H:%M:%S"),
        record.level(),
        record.module_path().unwrap_or("<unknown>"),
        record.args(),
    )
}

/// Colored variant of [`concise_log_format`] used for stdout when it is a terminal: only the level
/// is colored (red/yellow/… per flexi_logger's palette), keeping the rest plain.
fn concise_log_format_colored(
    w: &mut dyn std::io::Write,
    now: &mut DeferredNow,
    record: &log::Record,
) -> std::io::Result<()> {
    let level = record.level();
    write!(
        w,
        "[{}] {} [{}] {}",
        now.format("%Y-%m-%d %H:%M:%S"),
        style(level).paint(level.to_string()),
        record.module_path().unwrap_or("<unknown>"),
        record.args(),
    )
}

fn rotation_criterion(rotation: LogRotation) -> Criterion {
    match rotation {
        LogRotation::Daily => Criterion::Age(Age::Day),
        LogRotation::SizeBytes(bytes) => Criterion::Size(bytes),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LoggingInitError {
    #[error("logging requires at least one output sink")]
    NoOutput,

    #[error("file log rotation size must be greater than zero")]
    InvalidRotationSize,

    #[error("failed to initialize logger: {0}")]
    FlexiLogger(#[from] flexi_logger::FlexiLoggerError),
}

#[cfg(test)]
mod tests {
    use super::{LogRotation, LoggingConfig, LoggingFileConfig, LoggingInitError};

    #[test]
    fn default_logging_writes_stdout_only() {
        let config = LoggingConfig::default();

        assert_eq!(config.level, "info");
        assert!(config.stdout);
        assert!(!config.file.enabled);
        assert_eq!(config.file.directory, std::path::PathBuf::from("logs"));
        assert_eq!(config.file.rotation, LogRotation::Daily);
        assert_eq!(config.file.keep_files, 14);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn file_logging_config_enables_daily_or_size_rotation() {
        let daily = LoggingConfig::stdout_only("debug")
            .with_file(LoggingFileConfig::daily("teleporter-logs", 7));
        let sized = LoggingConfig::stdout_only("warn").with_file(LoggingFileConfig::size_bytes(
            "teleporter-logs",
            1024,
            3,
        ));

        assert_eq!(daily.file.rotation, LogRotation::Daily);
        assert_eq!(daily.file.keep_files, 7);
        assert_eq!(sized.file.rotation, LogRotation::SizeBytes(1024));
        assert_eq!(sized.file.keep_files, 3);
        assert!(daily.validate().is_ok());
        assert!(sized.validate().is_ok());
    }

    #[test]
    fn logging_config_rejects_no_sink_and_zero_size_rotation() {
        let no_sink = LoggingConfig {
            stdout: false,
            ..LoggingConfig::default()
        };
        let zero_size =
            LoggingConfig::default().with_file(LoggingFileConfig::size_bytes("logs", 0, 1));

        assert!(matches!(
            no_sink.validate(),
            Err(LoggingInitError::NoOutput)
        ));
        assert!(matches!(
            zero_size.validate(),
            Err(LoggingInitError::InvalidRotationSize)
        ));
    }
}
