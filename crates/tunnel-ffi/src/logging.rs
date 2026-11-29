//! Routes `tracing` to logcat (tag `KithTunnel`) on Android, to the app's
//! [`LogSink`] where it gives one (the Mac's unified log), and to stderr
//! otherwise (tests). Panics are logged too: in an app stderr goes nowhere.

use std::io;
use std::sync::{Arc, Once};

use tracing::{Level, Metadata};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::fmt::MakeWriter;

/// Used unless [`init_logging`] is called first. tunnel-core's lines per
/// browser connection (`tunnel open`, `connect_ms=`, `dialling`) are at
/// debug level; debug builds of the app ask for them (e2e/check.py reads
/// them).
const DEFAULT_FILTER: &str = "info";

static INIT: Once = Once::new();

/// Sets up logging with an `EnvFilter` directive string, e.g.
/// `"info,tunnel_core=debug"`, unless the `debug.kith.log` system property
/// is set on Android (see below), which wins. Only the first call (or the
/// first `Tunnel`) takes effect.
#[uniffi::export]
pub fn init_logging(filter: String) {
    let filter = property().unwrap_or(filter);
    INIT.call_once(|| install(&filter));
}

/// How bad a [`LogSink`] line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

/// Implemented by an app whose stderr goes nowhere (the Mac's agent) to
/// get the library's log lines, for its platform's log; see
/// [`init_logging_to`].
#[uniffi::export(foreign)]
pub trait LogSink: Send + Sync {
    /// One line, without time or level (the platform's log has them),
    /// starting with its module (`tunnel_core::iroh_connector: ...`). Called
    /// from any thread; return quickly.
    fn log(&self, level: LogLevel, line: String);
}

/// [`init_logging`] to `sink` instead of stderr.
#[uniffi::export]
pub fn init_logging_to(filter: String, sink: Arc<dyn LogSink>) {
    INIT.call_once(|| {
        let filter = EnvFilter::try_new(&filter).unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
        let result = tracing_subscriber::fmt()
            .with_env_filter(filter)
            .with_ansi(false)
            .without_time()
            .with_level(false)
            .with_writer(Sink(sink))
            .try_init();
        if result.is_ok() {
            log_panics();
        }
    });
}

struct Sink(Arc<dyn LogSink>);

/// One event: `tracing_subscriber::fmt` formats it into the buffer and
/// writes it in one go, so each writer is one line for the sink.
struct SinkLine {
    sink: Arc<dyn LogSink>,
    level: LogLevel,
    buf: Vec<u8>,
}

impl io::Write for SinkLine {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for SinkLine {
    fn drop(&mut self) {
        let line = String::from_utf8_lossy(&self.buf);
        let line = line.trim_end();
        if !line.is_empty() {
            self.sink.log(self.level, line.to_owned());
        }
    }
}

impl<'a> MakeWriter<'a> for Sink {
    type Writer = SinkLine;

    fn make_writer(&'a self) -> SinkLine {
        SinkLine {
            sink: self.0.clone(),
            level: LogLevel::Info,
            buf: Vec::new(),
        }
    }

    fn make_writer_for(&'a self, meta: &Metadata<'_>) -> SinkLine {
        let level = match *meta.level() {
            Level::ERROR => LogLevel::Error,
            Level::WARN => LogLevel::Warn,
            Level::INFO => LogLevel::Info,
            Level::DEBUG | Level::TRACE => LogLevel::Debug,
        };
        SinkLine {
            sink: self.0.clone(),
            level,
            buf: Vec::new(),
        }
    }
}

/// The default filter, or on Android the `debug.kith.log` system property
/// if set (`adb shell setprop debug.kith.log 'info,n0_dns_resolver=trace'`,
/// then restart the app).
pub(crate) fn init_default() {
    let filter = property().unwrap_or_else(|| DEFAULT_FILTER.to_owned());
    INIT.call_once(|| install(&filter));
}

fn property() -> Option<String> {
    #[cfg(target_os = "android")]
    return logcat::filter_property();
    #[cfg(not(target_os = "android"))]
    None
}

fn install(filter: &str) {
    let filter = EnvFilter::try_new(filter).unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false);
    // Logcat has its own timestamps, levels and tag.
    #[cfg(target_os = "android")]
    let result = builder
        .without_time()
        .with_level(false)
        .with_writer(logcat::Logcat)
        .try_init();
    #[cfg(not(target_os = "android"))]
    let result = builder.with_writer(std::io::stderr).try_init();
    // Unless someone else installed a subscriber: then theirs is used.
    if result.is_ok() {
        log_panics();
    }
}

fn log_panics() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        tracing::error!("panic: {info}");
        previous(info);
    }));
}

#[cfg(target_os = "android")]
mod logcat {
    use std::ffi::{CString, c_char, c_int};
    use std::io;

    use tracing::{Level, Metadata};
    use tracing_subscriber::fmt::MakeWriter;

    /// Logcat tag of every line from the native library.
    const TAG: &str = "KithTunnel";

    // android/log.h
    const DEBUG: c_int = 3;
    const INFO: c_int = 4;
    const WARN: c_int = 5;
    const ERROR: c_int = 6;

    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }

    // bionic's sys/system_properties.h
    const PROP_VALUE_MAX: usize = 92;
    unsafe extern "C" {
        fn __system_property_get(name: *const c_char, value: *mut c_char) -> c_int;
    }

    /// The `debug.kith.log` system property, if set.
    pub fn filter_property() -> Option<String> {
        let mut value = [0 as c_char; PROP_VALUE_MAX];
        // SAFETY: a NUL-terminated name and a buffer of PROP_VALUE_MAX bytes,
        // as the API requires.
        let len = unsafe { __system_property_get(c"debug.kith.log".as_ptr(), value.as_mut_ptr()) };
        if len <= 0 {
            return None;
        }
        // SAFETY: the property API NUL-terminates the value.
        let value = unsafe { std::ffi::CStr::from_ptr(value.as_ptr()) };
        Some(value.to_string_lossy().into_owned())
    }

    pub struct Logcat;

    /// One event: `tracing_subscriber::fmt` formats it into a buffer and
    /// writes it in one go, so each writer is one logcat entry.
    pub struct Entry {
        priority: c_int,
        buf: Vec<u8>,
    }

    impl io::Write for Entry {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.buf.extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Drop for Entry {
        fn drop(&mut self) {
            while self.buf.last() == Some(&b'\n') {
                self.buf.pop();
            }
            if self.buf.is_empty() {
                return;
            }
            self.buf.retain(|&b| b != 0);
            let text = CString::new(std::mem::take(&mut self.buf)).expect("NULs removed");
            let tag = CString::new(TAG).expect("no NULs");
            // SAFETY: both are valid NUL-terminated strings.
            unsafe { __android_log_write(self.priority, tag.as_ptr(), text.as_ptr()) };
        }
    }

    impl<'a> MakeWriter<'a> for Logcat {
        type Writer = Entry;

        fn make_writer(&'a self) -> Entry {
            Entry {
                priority: INFO,
                buf: Vec::new(),
            }
        }

        fn make_writer_for(&'a self, meta: &Metadata<'_>) -> Entry {
            let priority = match *meta.level() {
                Level::ERROR => ERROR,
                Level::WARN => WARN,
                Level::INFO => INFO,
                Level::DEBUG | Level::TRACE => DEBUG,
            };
            Entry {
                priority,
                buf: Vec::new(),
            }
        }
    }
}
