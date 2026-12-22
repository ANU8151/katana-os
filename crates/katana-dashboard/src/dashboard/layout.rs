use ratatui::layout::{Constraint, Layout, Rect};

/// Pre-computed widget areas for one terminal frame.
pub struct DashboardLayout {
    // Fixed top section
    pub top_bar: Rect,
    pub info_left: Rect,
    pub info_middle: Rect,
    pub info_right: Rect,
    pub cpu_gauge: Rect,
    pub ram_gauge: Rect,
    // Dynamic bottom section
    pub tab_bar: Rect,
    pub tab_content: Rect,
    // Footer
    pub footer: Rect,
}

impl DashboardLayout {
    /// Compute all widget areas from the full terminal `area`.
    ///
    /// Fixed-top (~30%) / tabbed-bottom (~70%) split:
    ///
    /// ```text
    /// ┌─ top_bar (1 row) ────────────────────────────────────────────────────┐
    /// ├─ info_left ─┬─ info_middle ─┬─ info_right ─ (9 rows) ───────────────┤
    /// ├─ cpu_gauge ─┴─ ram_gauge    (3 rows) ────────────────────────────────┤
    /// ├─ tab_bar [1] Logs  [2] Network  [3] Storage  [4] Services  (1 row) ──┤
    /// ├─ tab_content  (Fill — takes all remaining rows, ≥70% on 40+ rows) ───┤
    /// └─ footer (1 row) ─────────────────────────────────────────────────────┘
    /// ```
    pub fn compute(area: Rect) -> Self {
        let main = Layout::vertical([
            Constraint::Length(1), // top_bar
            Constraint::Length(9), // 3-column info panels
            Constraint::Length(3), // CPU + RAM gauges
            Constraint::Length(1), // tab selector bar
            Constraint::Fill(1),   // dynamic tab content
            Constraint::Length(1), // footer keybinds
        ])
        .split(area);

        let info_cols = Layout::horizontal([
            Constraint::Length(area.width.div_ceil(3)),
            Constraint::Fill(1),
            Constraint::Fill(1),
        ])
        .split(main[1]);

        let gauge_cols =
            Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                .split(main[2]);

        Self {
            top_bar: main[0],
            info_left: info_cols[0],
            info_middle: info_cols[1],
            info_right: info_cols[2],
            cpu_gauge: gauge_cols[0],
            ram_gauge: gauge_cols[1],
            tab_bar: main[3],
            tab_content: main[4],
            footer: main[5],
        }
    }
}
