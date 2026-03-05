#![allow(dead_code)]

use comfy_table::modifiers::UTF8_ROUND_CORNERS;
use comfy_table::presets::UTF8_FULL;
use comfy_table::{Cell, CellAlignment, Color, ContentArrangement, Table};

/// Output format for CLI commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Table,
    Json,
    Yaml,
}

impl Default for OutputFormat {
    fn default() -> Self {
        Self::Table
    }
}

/// Trait for types that can be printed in multiple formats.
pub trait Printable: serde::Serialize {
    fn print_table(&self);
}

/// Print a value in the requested format.
pub fn print<T: Printable + serde::Serialize>(value: &T, format: OutputFormat) {
    match format {
        OutputFormat::Table => value.print_table(),
        OutputFormat::Json => {
            if let Ok(json) = serde_json::to_string_pretty(value) {
                println!("{json}");
            }
        }
        OutputFormat::Yaml => {
            if let Ok(yaml) = serde_yaml::to_string(value) {
                print!("{yaml}");
            }
        }
    }
}

/// Create a styled table with the IronKata look.
pub fn styled_table(headers: &[&str]) -> Table {
    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_content_arrangement(ContentArrangement::Dynamic);

    let header_cells: Vec<Cell> = headers
        .iter()
        .map(|h| Cell::new(h).fg(Color::White).set_alignment(CellAlignment::Left))
        .collect();
    table.set_header(header_cells);

    table
}

/// Colorize a state/health string.
pub fn state_cell(value: &str) -> Cell {
    let lower = value.to_lowercase();
    let color = if lower.contains("running")
        || lower.contains("healthy")
        || lower.contains("true")
        || lower.contains("ok")
        || lower.contains("up")
        || lower.contains("serving")
    {
        Color::Green
    } else if lower.contains("failed")
        || lower.contains("error")
        || lower.contains("false")
        || lower.contains("down")
        || lower.contains("critical")
    {
        Color::Red
    } else if lower == "n/a" || lower == "-" || lower.is_empty() {
        Color::DarkGrey
    } else {
        Color::Yellow
    };
    Cell::new(value).fg(color)
}

/// Colorize an IP address string.
pub fn ip_cell(value: &str) -> Cell {
    Cell::new(value).fg(Color::Cyan)
}

/// Ask for confirmation via /dev/tty (not stdin, so piped input won't confirm).
pub fn confirm(prompt: &str) -> bool {
    use std::io::{BufRead, Write};

    // Try /dev/tty first (safe against piped input).
    let tty = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty");

    match tty {
        Ok(tty_file) => {
            let mut writer = std::io::BufWriter::new(&tty_file);
            let _ = write!(writer, "{prompt} [y/N] ");
            let _ = writer.flush();

            let mut reader = std::io::BufReader::new(&tty_file);
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                return false;
            }
            matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
        }
        Err(_) => {
            // Fallback to stderr/stdin if no tty.
            eprint!("{prompt} [y/N] ");
            let mut line = String::new();
            if std::io::stdin().read_line(&mut line).is_err() {
                return false;
            }
            matches!(line.trim().to_lowercase().as_str(), "y" | "yes")
        }
    }
}

/// Format bytes as human-readable (GiB).
pub fn format_gib(gib: f64) -> String {
    if gib < 0.1 {
        format!("{:.0} MiB", gib * 1024.0)
    } else {
        format!("{:.1} GiB", gib)
    }
}
