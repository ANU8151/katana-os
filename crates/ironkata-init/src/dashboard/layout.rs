use ratatui::layout::{Constraint, Direction, Layout, Rect};

/// Pre-computed layout regions for the dashboard.
pub struct DashboardLayout {
    pub top_bar: Rect,
    pub left_panel: Rect,
    pub middle_panel: Rect,
    pub right_panel: Rect,
    pub cpu_gauge: Rect,
    pub ram_gauge: Rect,
    pub tenant_panel: Rect,
    pub log_panel: Rect,
    pub footer: Rect,
}

impl DashboardLayout {
    /// Compute layout for a given terminal area. Responsive to resize.
    pub fn compute(area: Rect) -> Self {
        // Main vertical split: top_bar | info_row | resource_bar | bottom_row | footer
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),  // top bar
                Constraint::Length(9),  // info panels (3 columns)
                Constraint::Length(3),  // resource gauges
                Constraint::Min(6),    // bottom panels (tenants + logs)
                Constraint::Length(1),  // footer
            ])
            .split(area);

        let top_bar = main_chunks[0];

        // Info row: 3 equal columns
        let info_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([
                Constraint::Percentage(33),
                Constraint::Percentage(34),
                Constraint::Percentage(33),
            ])
            .split(main_chunks[1]);

        let left_panel = info_cols[0];
        let middle_panel = info_cols[1];
        let right_panel = info_cols[2];

        // Resource bar: 2 gauges side by side
        let gauge_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(main_chunks[2]);

        let cpu_gauge = gauge_cols[0];
        let ram_gauge = gauge_cols[1];

        // Bottom row: tenants left, logs right
        let bottom_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(45), Constraint::Percentage(55)])
            .split(main_chunks[3]);

        let tenant_panel = bottom_cols[0];
        let log_panel = bottom_cols[1];

        let footer = main_chunks[4];

        Self {
            top_bar,
            left_panel,
            middle_panel,
            right_panel,
            cpu_gauge,
            ram_gauge,
            tenant_panel,
            log_panel,
            footer,
        }
    }
}
