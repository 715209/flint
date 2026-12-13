pub(crate) const GRID_COLUMN_WIDTH: f32 = 160.0;
pub(crate) const GRID_GAP: f32 = 8.0;
pub(crate) const LIST_PADDING: f32 = 6.0;
pub(crate) const ROW_HEIGHT: f32 = 40.0;

#[derive(Clone, Copy)]
pub(crate) struct GridMetrics {
    pub(crate) columns: usize,
    pub(crate) visible_rows: usize,
    pub(crate) cell_size: f32,
}

pub(crate) fn grid_metrics(width: f32, max_results: usize) -> GridMetrics {
    let columns = (width.max(1.0) / GRID_COLUMN_WIDTH).floor().max(1.0) as usize;
    let content_width = (width - 2.0 * LIST_PADDING).max(1.0);
    let cell_size =
        ((content_width - GRID_GAP * columns.saturating_sub(1) as f32) / columns as f32).max(1.0);
    let available_height = max_results.max(1) as f32 * ROW_HEIGHT;
    let visible_rows = ((available_height + GRID_GAP) / (cell_size + GRID_GAP))
        .floor()
        .max(1.0) as usize;
    GridMetrics {
        columns,
        visible_rows,
        cell_size,
    }
}
