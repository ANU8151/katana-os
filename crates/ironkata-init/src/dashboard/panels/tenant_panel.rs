use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Cell, Row, Table, TableState};
use ratatui::Frame;

/// Stub tenant data — populated from TenantManager in Part 5.
#[derive(Debug, Clone)]
pub struct TenantRow {
    pub name: String,
    pub vms: u32,
    pub network: String,
    pub cpu_pct: f32,
    pub ram_gib: f64,
    pub storage_gib: f64,
    pub healthy: bool,
}

/// State for the tenant table panel.
pub struct TenantPanel {
    pub rows: Vec<TenantRow>,
    pub table_state: TableState,
}

impl TenantPanel {
    pub fn new() -> Self {
        // Stub tenants for visual testing — real data comes in Part 5.
        let rows = vec![
            TenantRow {
                name: "default".into(),
                vms: 0,
                network: "10.0.0.0/24".into(),
                cpu_pct: 0.0,
                ram_gib: 0.0,
                storage_gib: 0.0,
                healthy: true,
            },
        ];

        Self {
            rows,
            table_state: TableState::default(),
        }
    }

    pub fn next(&mut self) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        let i = self.table_state.selected().map(|s| (s + 1) % len).unwrap_or(0);
        self.table_state.select(Some(i));
    }

    pub fn previous(&mut self) {
        let len = self.rows.len();
        if len == 0 {
            return;
        }
        let i = self
            .table_state
            .selected()
            .map(|s| if s == 0 { len - 1 } else { s - 1 })
            .unwrap_or(0);
        self.table_state.select(Some(i));
    }

    pub fn render(&mut self, frame: &mut Frame, area: Rect) {
        let header = Row::new(vec![
            Cell::from("NAME"),
            Cell::from("VMs"),
            Cell::from("NETWORK"),
            Cell::from("CPU%"),
            Cell::from("RAM"),
            Cell::from("DISK"),
            Cell::from("HEALTH"),
        ])
        .style(
            Style::default()
                .fg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        );

        let rows: Vec<Row<'_>> = self
            .rows
            .iter()
            .map(|t| {
                let health = if t.healthy {
                    Cell::from("✓").style(Style::default().fg(Color::Green))
                } else {
                    Cell::from("✗").style(Style::default().fg(Color::Red))
                };

                Row::new(vec![
                    Cell::from(t.name.clone()),
                    Cell::from(t.vms.to_string()),
                    Cell::from(t.network.clone()).style(Style::default().fg(Color::Cyan)),
                    Cell::from(format!("{:.1}", t.cpu_pct)),
                    Cell::from(format!("{:.1}G", t.ram_gib)),
                    Cell::from(format!("{:.1}G", t.storage_gib)),
                    health,
                ])
            })
            .collect();

        let widths = [
            Constraint::Min(10),
            Constraint::Length(4),
            Constraint::Min(14),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(7),
        ];

        let table = Table::new(rows, widths)
            .header(header)
            .block(
                Block::default()
                    .title(" TENANTS ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(Color::DarkGray)),
            )
            .row_highlight_style(Style::default().bg(Color::DarkGray));

        frame.render_stateful_widget(table, area, &mut self.table_state);
    }
}
