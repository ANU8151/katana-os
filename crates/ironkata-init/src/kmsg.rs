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
/// Format: `<PRIORITY>ironkata-init: [RFC3339] [TARGET] MESSAGE\n`
pub struct KmsgLayer {
    writer: Mutex<Box<dyn Write + Send>>,
}

impl KmsgLayer {
    /// Open /dev/kmsg for writing. Falls back to stderr if /dev/kmsg is unavailable.
    pub fn new() -> Self {
        let writer: Box<dyn Write + Send> = match OpenOptions::new()
            .write(true)
            .open("/dev/kmsg")
        {
            Ok(f) => Box::new(f),
            Err(_) => Box::new(std::io::stderr()),
        };

        Self {
            writer: Mutex::new(writer),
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
            "{priority}ironkata-init: [{now}] [{target}] {msg}\n",
            msg = visitor.message,
        );

        if let Ok(mut w) = self.writer.lock() {
            let _ = w.write_all(line.as_bytes());
        }
    }
}
