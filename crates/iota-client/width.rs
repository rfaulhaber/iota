//! The cells of one grapheme cluster (docs/text-units.org TU-7): the rule the
//! terminal client paints and counts by. A client that draws with a font needs
//! it only for a cell grid (docs/display.org DV-9), whose text has the places a
//! terminal would give it.

use std::borrow::Cow;

use unicode_width::UnicodeWidthStr;

use crate::printable;

/// The cells one cluster paints when it starts at display column `col`: a tab
/// reaches the next multiple of `tab_width`, anything else the string width of
/// what [`painted`] writes for it. A `tab_width` of 0 is treated as 1 (every
/// column is a stop) so the math never divides by zero; the flag is clamped to
/// 1..16 long before this.
pub fn cluster_width(cluster: &str, col: usize, tab_width: u16) -> usize {
    if cluster == "\t" {
        let stop = usize::from(tab_width.max(1));
        stop - col % stop
    } else {
        printable(cluster).width()
    }
}

/// What the painter writes for a cluster [`cluster_width`] sized at `width`
/// cells: a tab as that many blanks, a line ending as one (it is not the
/// painter's to act on), a control character spelled out.
pub fn painted(cluster: &str, width: usize) -> Cow<'_, str> {
    match cluster {
        "\t" => Cow::Owned(" ".repeat(width)),
        "\n" | "\r\n" => Cow::Borrowed(" "),
        _ => printable(cluster),
    }
}
