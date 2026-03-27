use ratatui::layout::{Constraint, Direction, Layout, Rect};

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
    pub fn compute(area: Rect) -> Self {
        let main_chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Length(9),
                Constraint::Length(3),
                Constraint::Min(6),
                Constraint::Length(1),
            ])
            .split(area);

        let top_bar = main_chunks[0];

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

        let gauge_cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .split(main_chunks[2]);

        let cpu_gauge = gauge_cols[0];
        let ram_gauge = gauge_cols[1];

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
