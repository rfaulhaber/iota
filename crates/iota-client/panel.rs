//! Where a floating panel goes in its window (docs/display.org DV-11): one
//! rule, in cells, so every client that draws panels puts them in the same
//! place and agrees on which row a pointer is over.

/// What a panel is placed next to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelSpot {
    /// The cell of a text anchor, relative to the window's text area.
    Cell { col: u16, row: u16 },
    /// The bottom of the window, for a panel of the echo area.
    Echo,
}

/// The cells a panel covers, relative to the window's text area.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelRect {
    pub x: u16,
    pub y: u16,
    pub width: u16,
    pub height: u16,
}

impl PanelRect {
    /// The row of the panel painted in cell `(col, row)`, counted from the
    /// panel's first; `None` outside it, where the cell is the text's.
    pub fn row_at(&self, col: u16, row: u16) -> Option<u16> {
        let across = col.checked_sub(self.x)?;
        let down = row.checked_sub(self.y)?;
        (across < self.width && down < self.height).then_some(down)
    }
}

/// Place a panel of `rows` rows, the widest `width` cells, in a text area of
/// `area` (columns, rows): below the spot's row when the rows fit, above when
/// they do not, else on the larger side and cut short, and moved left as far
/// as its width needs. `None` when there is nothing to show, or no row but the
/// spot's own to show it in.
pub fn place_panel(spot: PanelSpot, width: u16, rows: u16, area: (u16, u16)) -> Option<PanelRect> {
    let (area_width, area_height) = area;
    if rows == 0 || area_width == 0 || area_height == 0 {
        return None;
    }
    let (col, row) = match spot {
        PanelSpot::Cell { col, row } => (col, row),
        PanelSpot::Echo => (0, area_height - 1),
    };
    if row >= area_height {
        return None;
    }
    let width = width.clamp(1, area_width);
    let x = col.min(area_width - width);

    let below = area_height - row - 1;
    if below == 0 && row == 0 {
        return None;
    }
    let height = rows.min(area_height);
    let (y, height) = if height <= below {
        (row + 1, height)
    } else if height <= row {
        (row - height, height)
    } else if below >= row {
        (row + 1, below)
    } else {
        (0, row)
    };
    Some(PanelRect {
        x,
        y,
        width,
        height,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: (u16, u16) = (40, 10);

    fn at(col: u16, row: u16) -> PanelSpot {
        PanelSpot::Cell { col, row }
    }

    fn rect(x: u16, y: u16, width: u16, height: u16) -> Option<PanelRect> {
        Some(PanelRect {
            x,
            y,
            width,
            height,
        })
    }

    #[test]
    fn a_panel_opens_below_its_spot_when_the_rows_fit() {
        assert_eq!(place_panel(at(5, 2), 10, 4, AREA), rect(5, 3, 10, 4));
    }

    #[test]
    fn it_opens_above_when_the_rows_do_not_fit_below() {
        assert_eq!(place_panel(at(5, 8), 10, 4, AREA), rect(5, 4, 10, 4));
    }

    #[test]
    fn it_is_cut_short_on_the_larger_side() {
        assert_eq!(place_panel(at(5, 5), 10, 9, AREA), rect(5, 0, 10, 5));
        assert_eq!(place_panel(at(5, 3), 10, 9, AREA), rect(5, 4, 10, 6));
    }

    #[test]
    fn the_echo_areas_panel_grows_up_from_the_bottom() {
        assert_eq!(place_panel(PanelSpot::Echo, 10, 3, AREA), rect(0, 6, 10, 3));
    }

    #[test]
    fn it_stays_inside_the_window_sideways() {
        assert_eq!(place_panel(at(38, 2), 10, 1, AREA), rect(30, 3, 10, 1));
        assert_eq!(place_panel(at(38, 2), 90, 1, AREA), rect(0, 3, 40, 1));
        assert_eq!(place_panel(at(38, 2), 0, 1, AREA), rect(38, 3, 1, 1));
    }

    #[test]
    fn there_is_no_panel_without_a_row_and_a_cell_to_show_it_in() {
        assert_eq!(place_panel(at(0, 0), 10, 4, (40, 1)), None);
        assert_eq!(place_panel(PanelSpot::Echo, 10, 4, (40, 1)), None);
        assert_eq!(place_panel(PanelSpot::Echo, 10, 4, (40, 0)), None);
        assert_eq!(place_panel(at(0, 0), 10, 4, (0, 10)), None);
        assert_eq!(place_panel(at(0, 2), 10, 0, AREA), None);
        assert_eq!(place_panel(at(0, 10), 10, 4, AREA), None);
    }

    #[test]
    fn a_cell_names_the_row_painted_in_it() {
        let placed = PanelRect {
            x: 4,
            y: 2,
            width: 10,
            height: 3,
        };
        assert_eq!(placed.row_at(4, 2), Some(0));
        assert_eq!(placed.row_at(13, 4), Some(2));
        for (col, row) in [(3, 2), (14, 2), (4, 1), (4, 5)] {
            assert_eq!(placed.row_at(col, row), None, "cell {col},{row}");
        }
    }
}
