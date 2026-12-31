//! Where a line wider than its window breaks into rows (docs/display.org
//! DV-8): at the last space that fits, or between grapheme clusters when none
//! does. In cells, for a client that paints in them: the terminal client hands
//! over the clusters its `width` module measures, each tab already expanded to
//! the width it has counted from the start of the line. The GUI breaks lines
//! with its text library and does not use this module, as clients need not
//! break at the same places.

/// One grapheme cluster, as far as breaking is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cell {
    /// The cells it paints.
    pub width: u16,
    /// Whether a row may break after it.
    pub space: bool,
}

/// The index of the first cluster of each row of a line of `clusters` in a
/// window `width` cells wide. Never empty; the first is 0.
///
/// A space past the edge stays on its row, where it is not painted. A row
/// takes at least one cluster, so one wider than the window has a row of its
/// own, and a cluster of no width never makes a break. A `width` of 0 is
/// treated as 1.
pub fn break_rows(clusters: &[Cell], width: u16) -> Vec<usize> {
    let width = usize::from(width.max(1));
    let mut rows = vec![0];
    // The cells the row holds, and where its last space would break it: the
    // cluster after that space, and the cells up to and including it.
    let mut used = 0;
    let mut after_space = None;
    for (index, cluster) in clusters.iter().enumerate() {
        let cells = usize::from(cluster.width);
        // A space wider than the window takes a row like any other cluster.
        let hangs = cluster.space && cells <= width;
        if cells > 0 && !hangs {
            // The word this cluster is part of moves down whole. A space is
            // part of none, so the word before it stays.
            if !cluster.space
                && used + cells > width
                && let Some((next, taken)) = after_space.take()
            {
                rows.push(next);
                used -= taken;
            }
            if used > 0 && used + cells > width {
                rows.push(index);
                used = 0;
            }
        }
        used += cells;
        // Breaking after nothing but spaces of no width would leave an empty row.
        if cluster.space && used > 0 {
            after_space = Some((index + 1, used));
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    const LETTER: Cell = Cell {
        width: 1,
        space: false,
    };
    const WIDE: Cell = Cell {
        width: 2,
        space: false,
    };
    const NOTHING: Cell = Cell {
        width: 0,
        space: false,
    };
    const SPACE: Cell = tab(1);

    const fn tab(width: u16) -> Cell {
        Cell { width, space: true }
    }

    /// The clusters of a text of spaces and one-cell letters.
    fn cells(text: &str) -> Vec<Cell> {
        text.chars()
            .map(|c| if c == ' ' { SPACE } else { LETTER })
            .collect()
    }

    #[test]
    fn a_row_breaks_after_the_last_space_that_fits() {
        assert_eq!(break_rows(&cells("hello brave new world"), 10), [0, 6, 16]);
    }

    #[test]
    fn a_word_no_row_can_hold_breaks_between_clusters() {
        assert_eq!(break_rows(&cells("abcdefghijkl"), 10), [0, 10]);
    }

    #[test]
    fn a_space_past_the_edge_stays_on_its_row() {
        assert_eq!(break_rows(&cells("abcdefghij x"), 10), [0, 11]);
        assert_eq!(break_rows(&cells("abcdefghij    "), 10), [0]);
        // A tab that a row could hold hangs like any space.
        let line = [LETTER, LETTER, LETTER, tab(3), LETTER];
        assert_eq!(break_rows(&line, 4), [0, 4]);
    }

    #[test]
    fn wide_clusters_break_by_their_cells() {
        assert_eq!(break_rows(&[WIDE; 5], 5), [0, 2, 4]);
        assert_eq!(break_rows(&[WIDE; 5], 1), [0, 1, 2, 3, 4]);
    }

    #[test]
    fn a_window_of_no_width_is_one_cell_wide() {
        assert_eq!(break_rows(&cells("abc"), 0), [0, 1, 2]);
        assert_eq!(break_rows(&cells("a  b"), 0), [0, 3]);
    }

    #[test]
    fn an_empty_line_has_one_row() {
        assert_eq!(break_rows(&[], 10), [0]);
    }

    #[test]
    fn a_cluster_wider_than_the_window_takes_a_row_of_its_own() {
        // The word before a tab has ended, so it stays where it fits.
        let line = [LETTER, SPACE, LETTER, tab(8), LETTER];
        assert_eq!(break_rows(&line, 4), [0, 3, 4]);
        // A space after it hangs on its row.
        let line = [LETTER, tab(8), SPACE, LETTER];
        assert_eq!(break_rows(&line, 4), [0, 1, 3]);
    }

    #[test]
    fn a_cluster_of_no_width_never_makes_a_break() {
        assert_eq!(break_rows(&[LETTER, LETTER, NOTHING], 2), [0]);
        assert_eq!(break_rows(&[LETTER, LETTER, NOTHING, LETTER], 2), [0, 3]);
        assert_eq!(break_rows(&[LETTER, LETTER, SPACE, NOTHING], 2), [0]);
        assert_eq!(break_rows(&[NOTHING, WIDE], 1), [0]);
        assert_eq!(break_rows(&[tab(0), WIDE], 1), [0]);
    }

    fn xorshift(state: &mut u64) -> u64 {
        *state ^= *state << 13;
        *state ^= *state >> 7;
        *state ^= *state << 17;
        *state
    }

    #[test]
    fn random_lines_fill_their_rows_and_no_more() {
        let seed = 0x9e37_79b9_7f4a_7c15_u64;
        let mut rng = seed;
        for case in 0..200 {
            let width = (xorshift(&mut rng) % 12) as u16;
            let len = xorshift(&mut rng) % 60;
            let line: Vec<Cell> = (0..len)
                .map(|_| match xorshift(&mut rng) % 10 {
                    0..=4 => LETTER,
                    5..=6 => SPACE,
                    7 => WIDE,
                    8 => NOTHING,
                    _ => tab(1 + (xorshift(&mut rng) % 8) as u16),
                })
                .collect();
            let rows = break_rows(&line, width);
            let width = usize::from(width.max(1));
            let at = format!("seed {seed:#x} case {case}: width {width}, {line:?} -> {rows:?}");
            let taken = |row: &[Cell]| row.iter().map(|c| usize::from(c.width)).sum::<usize>();

            // Starts that rise and stay inside the line put every cluster on
            // exactly one row.
            assert_eq!(rows.first(), Some(&0), "{at}");
            assert!(
                rows.windows(2).all(|p| p[0] < p[1] && p[1] < line.len()),
                "{at}"
            );
            let ends = rows.iter().skip(1).copied().chain([line.len()]);
            for (&start, end) in rows.iter().zip(ends) {
                let row = &line[start..end];
                assert!(rows.len() == 1 || taken(row) > 0, "{at}: blank at {start}");

                let hanging = row
                    .iter()
                    .rev()
                    .take_while(|c| c.width == 0 || c.space && usize::from(c.width) <= width)
                    .count();
                let body = &row[..row.len() - hanging];
                let painted = body.iter().filter(|c| c.width > 0).count();
                assert!(
                    taken(body) <= width || painted == 1,
                    "{at}: too wide at {start}"
                );

                if end == line.len() {
                    continue;
                }
                // What opens the next row did not fit this one: the whole word
                // where the break is between words, one cluster inside a word
                // too long for any row.
                let between_words = line[end - 1].space || line[end].space;
                let word = if between_words {
                    let rest = &line[end..];
                    rest.iter()
                        .position(|c| c.space)
                        .unwrap_or(rest.len())
                        .max(1)
                } else {
                    assert!(!row.iter().any(|c| c.space), "{at}: cut word at {end}");
                    1
                };
                assert!(
                    taken(row) + taken(&line[end..end + word]) > width,
                    "{at}: room left at {start}"
                );
            }
        }
    }
}
