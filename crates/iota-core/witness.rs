//! Whether a caret was moved since it was last looked at (docs/display.org
//! DV-13): what makes a window follow it.

use crate::buffer::Buffer;
use crate::error::Result;
use crate::mark::{Bias, MarkId};

/// Where a view's caret was last seen.
#[derive(Debug)]
pub struct CaretWitness {
    /// With a caret's own gravity: edits made elsewhere carry the two alike, so
    /// a caret still on it was not moved.
    mark: MarkId,
    /// The line and byte column.
    at: (usize, usize),
    /// The view's count of its own edits
    /// ([`View::own_edits`](crate::view::View::own_edits)), `None` before the
    /// first look.
    own_edits: Option<u64>,
}

impl CaretWitness {
    /// One for a caret at the offset `caret`.
    pub fn new(buffer: &mut Buffer, caret: usize) -> Result<Self> {
        let at = buffer.byte_to_line_col(caret)?;
        let mark = buffer.create_mark(caret, Bias::After)?;
        Ok(Self {
            mark,
            at,
            own_edits: None,
        })
    }

    /// Whether the caret, at the offset `caret` by now, was moved. Typing carries
    /// the mark along with it, so after an edit of the view's own it is the line
    /// and column that tell.
    pub fn moved(&self, buffer: &Buffer, caret: usize, own_edits: u64) -> bool {
        let edited = self.own_edits.is_some_and(|seen| seen != own_edits);
        buffer.mark_offset(self.mark) != Some(caret)
            || (edited && buffer.byte_to_line_col(caret).ok() != Some(self.at))
    }

    /// Remember where the caret is, and return whether it was moved.
    pub fn look(&mut self, buffer: &mut Buffer, caret: usize, own_edits: u64) -> bool {
        let Ok(at) = buffer.byte_to_line_col(caret) else {
            return false;
        };
        let moved = self.moved(buffer, caret, own_edits);
        self.own_edits = Some(own_edits);
        self.at = at;
        // A caret is always where a mark can be.
        let _ = buffer.set_mark(self.mark, caret);
        moved
    }

    /// The line the caret was last seen on.
    pub fn line(&self) -> usize {
        self.at.0
    }

    pub fn release(&self, buffer: &mut Buffer) {
        buffer.remove_mark(self.mark);
    }
}
