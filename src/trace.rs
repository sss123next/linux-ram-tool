//! Простой файловый логгер: пишет `log::debug!()` и выше в файл, заданный
//! `--log-file`. Не зависит от внешних крейтов сверх `log`.
//!
//! Активируется опцией `--log-file <ПУТЬ>`. Вывод — однострочные записи:
//! `[DEBUG|INFO|WARN|ERROR] <target> <сообщение>`
//!
//! Использование в коде:
//! ```ignore
//! log::debug!("[du::remove] at={at:?}");
//! log::info!("снято файлов {}", n);
//! ```

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

use log::{Level, LevelFilter, Log, Metadata, Record};

struct FileLogger {
    inner: Mutex<File>,
}

impl Log for FileLogger {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let level = match record.level() {
            Level::Error => "ERROR",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DEBUG",
            Level::Trace => "TRACE",
        };
        let msg = format!("[{level}] {} {}\n", record.target(), record.args());
        if let Ok(mut f) = self.inner.lock() {
            let _ = f.write_all(msg.as_bytes());
            let _ = f.flush();
        }
    }

    fn flush(&self) {
        if let Ok(mut f) = self.inner.lock() {
            let _ = f.flush();
        }
    }
}

/// Инициализировать файловый логгер. Путь открывается на дозапись (`append`).
/// Можно вызвать только один раз; повторные вызовы игнорируются.
pub fn init(path: &str) -> Result<(), String> {
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("не открыть {path}: {e}"))?;
    let logger = Box::new(FileLogger {
        inner: Mutex::new(file),
    });
    log::set_logger(Box::leak(logger)).map_err(|_| "логгер уже инициализирован".to_owned())?;
    log::set_max_level(LevelFilter::Debug);
    Ok(())
}
