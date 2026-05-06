use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table};
use ratatui::Frame;

// ── data types ────────────────────────────────────────────────────────────────

pub struct NetworkData {
    pub interfaces: Vec<IfaceRow>,
    pub routes: Vec<RouteRow>,
    pub dns: Vec<String>,
}

pub struct IfaceRow {
    pub name: String,
    pub mac: String,
    pub operstate: String,
    pub mtu: String,
}

pub struct RouteRow {
    pub dest: String,
    pub gateway: String,
    pub iface: String,
    pub metric: String,
}

// ── data collection (synchronous sysfs / procfs reads) ───────────────────────

impl NetworkData {
    pub fn read() -> Self {
        Self {
            interfaces: read_interfaces(),
            routes: read_routes(),
            dns: read_dns(),
        }
    }
}

fn read_interfaces() -> Vec<IfaceRow> {
    let mut ifaces: Vec<IfaceRow> = Vec::new();
    let Ok(entries) = std::fs::read_dir("/sys/class/net") else {
        return ifaces;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let mac = sysfs_read(&name, "address");
        let operstate = sysfs_read(&name, "operstate");
        let mtu = sysfs_read(&name, "mtu");
        ifaces.push(IfaceRow {
            name,
            mac,
            operstate,
            mtu,
        });
    }
    ifaces.sort_by(|a, b| a.name.cmp(&b.name));
    ifaces
}

fn sysfs_read(iface: &str, attr: &str) -> String {
    std::fs::read_to_string(format!("/sys/class/net/{iface}/{attr}"))
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn read_routes() -> Vec<RouteRow> {
    let content = std::fs::read_to_string("/proc/net/route").unwrap_or_default();
    let mut rows = Vec::new();
    for line in content.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 11 {
            continue;
        }
        let iface = f[0].to_string();
        let dest = hex_ip_le(f[1]);
        let gw = hex_ip_le(f[2]);
        let metric = u32::from_str_radix(f[6], 16)
            .map(|v| v.to_string())
            .unwrap_or_else(|_| f[6].to_string());
        let mask = hex_ip_le(f[7]);
        let dest_cidr = if mask == "0.0.0.0" {
            "default".to_string()
        } else {
            let prefix = mask
                .split('.')
                .filter_map(|o| o.parse::<u8>().ok())
                .fold(0u32, |acc, b| (acc << 8) | b as u32)
                .count_ones();
            format!("{dest}/{prefix}")
        };
        rows.push(RouteRow {
            dest: dest_cidr,
            gateway: gw,
            iface,
            metric,
        });
    }
    rows
}

/// Decode a hex-encoded little-endian IPv4 address from /proc/net/route.
fn hex_ip_le(hex: &str) -> String {
    u32::from_str_radix(hex, 16)
        .map(|v| {
            let b = v.to_le_bytes();
            format!("{}.{}.{}.{}", b[0], b[1], b[2], b[3])
        })
        .unwrap_or_else(|_| hex.to_string())
}

fn read_dns() -> Vec<String> {
    // DhcpController always writes /run/resolv.conf (tmpfs — unconditionally
    // writable).  /etc/resolv.conf on a squashfs rootfs is read-only so the
    // DHCP write there may silently fail; check /run first.
    std::fs::read_to_string("/run/resolv.conf")
        .or_else(|_| std::fs::read_to_string("/etc/resolv.conf"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let l = l.trim();
            l.strip_prefix("nameserver").map(|s| s.trim().to_string())
        })
        .collect()
}

// ── rendering ─────────────────────────────────────────────────────────────────

pub fn render(frame: &mut Frame, area: Rect, data: &NetworkData) {
    // Split area: interfaces on top (fixed height), routes + DNS below
    let iface_height = (data.interfaces.len() as u16 + 3).min(area.height / 2);
    let chunks = Layout::vertical([
        Constraint::Length(iface_height),
        Constraint::Fill(1),
    ])
    .split(area);

    render_interfaces(frame, chunks[0], &data.interfaces);

    let lower = Layout::horizontal([Constraint::Percentage(60), Constraint::Percentage(40)])
        .split(chunks[1]);
    render_routes(frame, lower[0], &data.routes);
    render_dns(frame, lower[1], &data.dns);
}

fn render_interfaces(frame: &mut Frame, area: Rect, ifaces: &[IfaceRow]) {
    let header = Row::new(["INTERFACE", "MAC", "STATE", "MTU"]).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = ifaces
        .iter()
        .map(|i| {
            let state_color = if i.operstate.eq_ignore_ascii_case("up") {
                Color::Green
            } else if i.operstate.eq_ignore_ascii_case("down") {
                Color::Red
            } else {
                Color::Yellow
            };
            Row::new(vec![
                Cell::from(i.name.clone()).style(Style::default().fg(Color::Cyan)),
                Cell::from(i.mac.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(i.operstate.to_uppercase())
                    .style(Style::default().fg(state_color)),
                Cell::from(i.mtu.clone()),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(12),
        Constraint::Min(18),
        Constraint::Length(6),
        Constraint::Length(6),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(" INTERFACES ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    frame.render_widget(table, area);
}

fn render_routes(frame: &mut Frame, area: Rect, routes: &[RouteRow]) {
    let header = Row::new(["DESTINATION", "GATEWAY", "IFACE", "METRIC"]).style(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::BOLD),
    );

    let rows: Vec<Row<'_>> = routes
        .iter()
        .map(|r| {
            Row::new(vec![
                Cell::from(r.dest.clone()).style(Style::default().fg(Color::Cyan)),
                Cell::from(r.gateway.clone()),
                Cell::from(r.iface.clone()).style(Style::default().fg(Color::DarkGray)),
                Cell::from(r.metric.clone()).style(Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    let widths = [
        Constraint::Min(16),
        Constraint::Min(16),
        Constraint::Min(8),
        Constraint::Length(7),
    ];

    let table = Table::new(rows, widths)
        .header(header)
        .block(
            Block::default()
                .title(" ROUTING TABLE ")
                .borders(Borders::ALL)
                .border_style(Style::default().fg(Color::DarkGray)),
        );
    frame.render_widget(table, area);
}

fn render_dns(frame: &mut Frame, area: Rect, dns: &[String]) {
    let lines: Vec<Line<'static>> = if dns.is_empty() {
        vec![Line::from(Span::styled("(none)", Style::default().fg(Color::DarkGray)))]
    } else {
        dns.iter()
            .map(|s| Line::from(Span::styled(s.clone(), Style::default().fg(Color::Cyan))))
            .collect()
    };

    let widget = Paragraph::new(lines).block(
        Block::default()
            .title(" DNS SERVERS ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::DarkGray)),
    );
    frame.render_widget(widget, area);
}
