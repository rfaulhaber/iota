//! Cell metrics (GU-4): the GUI's terminal-unit mapping, derived from its font.
//!
//! The wire uses cell units in three places (`Resize`, `Layout` and `Mouse`),
//! and all three map losslessly for monospace: a cell is the advance width of
//! a reference glyph by the font's line height. This module does the mapping as
//! pure math over an already-probed [`CellMetrics`]; the probing itself (which
//! needs a font system) is in `gfx`.

/// One cell's pixel dimensions, in physical pixels (probed at the current
/// scale factor; a scale change re-probes).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct CellMetrics {
    pub cell_w: f32,
    pub line_h: f32,
}

impl CellMetrics {
    /// The `Resize` grid for a drawable pixel area: `floor(px / cell)` with
    /// one row excluded for the status bar, which is chrome that the server
    /// never lays buffer text into (as in the TUI's `rows - 1`, G1-5). `None`
    /// when the window is too small for a text row plus the status row (the
    /// TUI's `height < 2` guard): nothing is reported, so the server's
    /// last-known size stands.
    pub fn grid(self, px_width: f32, px_height: f32) -> Option<(u32, u32)> {
        let cols = (px_width / self.cell_w) as u32;
        let rows = (px_height / self.line_h) as u32;
        if cols < 1 || rows < 2 {
            return None;
        }
        Some((cols, rows - 1))
    }

    /// Visible text rows for the current pixel height, with the same status-row
    /// exclusion as [`grid`](Self::grid) and a floor of one row so paint always
    /// has something to draw into, even mid-resize.
    pub fn text_rows(self, px_height: f32) -> u64 {
        u64::from(((px_height / self.line_h) as u32).saturating_sub(1).max(1))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const M: CellMetrics = CellMetrics {
        cell_w: 10.0,
        line_h: 20.0,
    };

    #[test]
    fn grid_floors_and_reserves_the_status_row() {
        // 1896 px / 10 = 189 cols; 2048 / 20 = 102 rows, minus the status row.
        assert_eq!(M.grid(1896.0, 2048.0), Some((189, 101)));
        // A partial trailing cell never counts.
        assert_eq!(M.grid(109.9, 59.9), Some((10, 1)));
    }

    #[test]
    fn too_small_reports_nothing() {
        // One row tall: room for either the status bar or text, so no report.
        assert_eq!(M.grid(500.0, 39.0), None);
        assert_eq!(M.grid(9.0, 500.0), None);
    }

    #[test]
    fn text_rows_matches_grid_and_floors_at_one() {
        assert_eq!(M.text_rows(2048.0), 101);
        // Below the reportable minimum, paint still gets one row.
        assert_eq!(M.text_rows(25.0), 1);
    }
}
