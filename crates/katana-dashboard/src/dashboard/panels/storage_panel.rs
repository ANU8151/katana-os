use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Cell, Row, Table};
use ratatui::Frame;

// ── data types ────────────────────────────────────────────────────────────────

pub struct StorageData {
    pub block_devices: Vec<BlockDevice>,
    pub mounts: Vec<MountEntry>,
}

pub struct BlockDevice {
    pub name: String,
    pub size_gib: f64,
    pub dm_name: String, // non-empty for dm devices
    pub dm_uuid: String, // non-empty if dm-verity / LUKS
}

pub struct MountEntry {
    pub device: String,
    pub mountpoint: String,
    pub fstype: String,
    pub options_summary: String,
}

// ── data collection ───────────────────────────────────────────────────────────

impl StorageData {
    pub fn read() -> Self {
        Self {
            block_devices: read_block_devices(),
            mounts: read_mounts(),
        }
    }
}

fn read_block_devices() -> Vec<BlockDevice> {
    let mut devs: Vec<BlockDevice> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/block") else {
        return devs;
    };

    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        // Skip loop devices
        if name.starts_with("loop") {
            continue;
        }

        let size_sectors: u64 = std::fs::read_to_string(format!("/sys/block/{name}/size"))
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap_or(0);
        let size_gib = size_sectors as f64 * 512.0 / (1024.0 * 1024.0 * 1024.0);

        let dm_name = std::fs::read_to_string(format!("/sys/block/{name}/dm/name"))
            .unwrap_or_default()
            .trim()
            .to_string();

        let dm_uuid = std::fs::read_to_string(format!("/sys/block/{name}/dm/uuid"))
            .unwrap_or_default()
            .trim()
            .to_string();

        devs.push(BlockDevice {
            name,
            size_gib,
            dm_name,
            dm_uuid,
        });
    }

    devs.sort_by(|a, b| a.name.cmp(&b.name));
    devs
}

fn read_mounts() -> Vec<MountEntry> {
    let content = std::fs::read_to_string("/proc/mounts").unwrap_or_default();
    let mut entries: Vec<MountEntry> = Vec::new();
    let skip_fs = [
        "proc",
        "sysfs",
        "devtmpfs",
        "devpts",
        "cgroup2",
        "cgroup",
        "pstore",
        "securityfs",
        "bpf",
        "debugfs",
        "tracefs",
        "hugetlbfs",
        "mqueue",
        "fusectl",
    ];

    for line in content.lines() {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 4 {
            continue;
        }
        let device = f[0];
        let mountpoint = f[1];
        let fstype = f[2];
        let options = f[3];

        if skip_fs.contains(&fstype) {
            continue;
        }

        // Summarise options to rw/ro + first interesting flag
        let rw = if options.split(',').any(|o| o == "ro") {
            "ro"
        } else {
            "rw"
        };
        let options_summary = rw.to_string();

        entries.push(MountEntry {
            device: device.to_string(),
            mountpoint: mountpoint.to_string(),
            fstype: fstype.to_string(),
            options_summary,
        });
    }

    entries
}

// ── rendering ─────────────────────────────────────────────────────────────────

pub fn render(frame: &mut Frame, area: Rect, data: &StorageData) {
    let dev_height = (data.block_devices.len() as u16 + 3)
        .min(area.height / 3)
        .max(5);
    let chunks =
        Layout::vertical([Constraint::Length(dev_height), Constraint::Fill(1)]).split(area);

    render_block_devices(frame, chunks[0], &data.block_devices);
    render_mounts(frame, chunks[1], &data.mounts);
}

fn render_block_devices(frame: &mut Frame, area: Rect, devs: &[BlockDevice]) {
    let header = Row::new(["DEVICE", "SIZE", "TYPE / DM NAME", "UUID PREFIX"]).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = devs
        .iter()
        .map(|d| {
            let size = if d.size_gib >= 1.0 {
                format!("{:.1} GiB", d.size_gib)
            } else {
                format!("{:.0} MiB", d.size_gib * 1024.0)
            };

            let (type_str, type_color) = if !d.dm_name.is_empty() {
                let t = if d.dm_uuid.starts_with("CRYPT") {
                    "dm-crypt (LUKS)"
                } else if d.dm_uuid.starts_with("VERITY") {
                    "dm-verity"
                } else {
                    "device-mapper"
                };
                (format!("{} ({})", t, d.dm_name), Color::Yellow)
            } else {
                ("block device".to_string(), Color::White)
            };

            let uuid_prefix = if d.dm_uuid.len() > 16 {
                d.dm_uuid[..16].to_string()
            } else {
                d.dm_uuid.clone()
            };

            Row::new(vec![
                Cell::from(d.name.clone()).style(Style::default().fg(Color::Cyan)),
                Cell::from(size),
                Cell::from(type_str).style(Style::default().fg(type_color)),
                Cell::from(uuid_prefix).style(Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Length(10),
        Constraint::Length(9),
        Constraint::Min(20),
        Constraint::Min(16),
    ];

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .title(" BLOCK DEVICES ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(table, area);
}

fn render_mounts(frame: &mut Frame, area: Rect, mounts: &[MountEntry]) {
    let header = Row::new(["DEVICE", "MOUNTPOINT", "FS", "MODE"]).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = mounts
        .iter()
        .map(|m| {
            let dev_color = if m.device.starts_with("/dev/mapper") || m.device.starts_with("/dev/")
            {
                Color::Cyan
            } else {
                Color::DarkGray
            };
            let mode_color = if m.options_summary == "ro" {
                Color::Green
            } else {
                Color::White
            };

            Row::new(vec![
                Cell::from(shorten(&m.device, 24)).style(Style::default().fg(dev_color)),
                Cell::from(m.mountpoint.clone()).style(Style::default().fg(Color::White)),
                Cell::from(m.fstype.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(m.options_summary.clone()).style(Style::default().fg(mode_color)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(24),
        Constraint::Min(20),
        Constraint::Length(10),
        Constraint::Length(4),
    ];

    let table = Table::new(rows, widths).header(header).block(
        Block::default()
            .title(" MOUNTS ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(table, area);
}

fn shorten(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        format!("…{}", &s[s.len().saturating_sub(max - 1)..])
    }
}
