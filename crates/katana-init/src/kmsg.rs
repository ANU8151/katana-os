use std::fmt;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;

use tracing::field::{Field, Visit};
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::Context;
use tracing_subscriber::Layer;

/// Syslog priority levels for /dev/kmsg.
fn syslog_priority(level: &Level) -> &'static str {
    match *level {
        Level::ERROR => "<3>",
        Level::WARN => "<4>",
        Level::INFO => "<6>",
        Level::DEBUG => "<7>",
        Level::TRACE => "<7>",
    }
}

/// A tracing Layer that writes structured log lines to /dev/kmsg.
///
/// Format: `<PRIORITY>katana-machine: [RFC3339] [TARGET] MESSAGE\n`
pub struct KmsgLayer {
    writers: Mutex<Vec<Box<dyn Write + Send>>>,
}

impl KmsgLayer {
    /// Open boot log sinks for writing.  /dev/kmsg feeds kernel consoles when
    /// printk allows it; /dev/ttyS0 keeps serial boot diagnostics visible even
    /// when PID 1 lowers printk for the VGA dashboard.
    pub fn new() -> Self {
        let mut writers: Vec<Box<dyn Write + Send>> = Vec::new();

        if let Ok(f) = OpenOptions::new().write(true).open("/dev/kmsg") {
            writers.push(Box::new(f));
        }

        if let Ok(f) = OpenOptions::new().write(true).open("/dev/ttyS0") {
            writers.push(Box::new(f));
        }

        if writers.is_empty() {
            writers.push(Box::new(std::io::stderr()));
        }

        Self {
            writers: Mutex::new(writers),
        }
    }
}

/// Visitor that collects the `message` field from a tracing event.
struct MessageVisitor {
    message: String,
}

impl MessageVisitor {
    fn new() -> Self {
        Self {
            message: String::new(),
        }
    }
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.message = format!("{:?}", value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message = value.to_string();
        }
    }
}

impl<S: Subscriber> Layer<S> for KmsgLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: Context<'_, S>) {
        let metadata = event.metadata();
        let priority = syslog_priority(metadata.level());
        let target = metadata.target();

        let mut visitor = MessageVisitor::new();
        event.record(&mut visitor);

        let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true);

        let line = format!(
            "{priority}katana-machine: [{now}] [{target}] {msg}\n",
            msg = visitor.message,
        );

        if let Ok(mut writers) = self.writers.lock() {
            for writer in writers.iter_mut() {
                let _ = writer.write_all(line.as_bytes());
            }
        }
    }
}
