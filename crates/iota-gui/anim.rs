//! Animation state machines (GC-2; `docs/gui.org` §4 "Animation & pacing"):
//! the scroll interpolator and the caret-blink phase math. Both are pure over
//! injected clocks (no `Instant::now()` here), so the §6 headless tests can
//! feed viewport states and ticks and assert offsets, clamp, and settle.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use iota_client::ViewState;
use iota_client::layout::RowRef;
use iota_protocol::{LineHint, StyledSpan, ViewSnapshot};

/// Exponential-decay time constant for the scroll offset. ~150 ms to settle
/// from a one-line scroll, ~370 ms from a full page — snappy for line moves,
/// readable for jumps.
const TAU: Duration = Duration::from_millis(50);

/// Below half a pixel the offset snaps to zero and the animation ends.
const SETTLE_PX: f32 = 0.5;

/// Caret blink half-period: visible for one interval, hidden for the next.
const BLINK_INTERVAL: Duration = Duration::from_millis(500);

/// Upper bound on one frame's `dt`: a compositor stall slows the animation
/// instead of making it jump (GU-8's clamped dt).
pub(crate) const MAX_FRAME_DT: Duration = Duration::from_millis(50);

/// How many rows at most a window of `rows` follows its caret by without sliding.
/// Such a step is what a held key makes many times a second, each leaving the
/// caret at the edge: a slide from every one of them would add up to a caret that
/// stays behind it. A page or half of one is more, and too far to follow by eye
/// without a slide.
fn longest_step(rows: u64) -> u64 {
    (rows / 4).max(3)
}

/// How long an offset of `px` takes to settle.
fn slide_time(px: f32) -> Duration {
    TAU.mul_f32((px / SETTLE_PX).max(1.0).ln())
}

/// Smooth scrolling (GU-2): a pixel offset layered over the row-quantized
/// viewport, decaying to zero. The offset is the position of the *old* content
/// relative to the new first row. Paint adds it to every line's y, so a scroll
/// starts with the screen unmoved and slides it to rest.
pub(crate) struct ScrollAnim {
    offset_px: f32,
    /// When a slide after the caret comes to rest, or would have if the last
    /// way that long had been one.
    follows_until: Option<Instant>,
    /// Lines a snapshot left out while they still slide out of the window, by
    /// logical index. [`ViewState::lines`] stays what the server sent, because
    /// layout, clicks and readers go by it; these are for [`PaintedLines`].
    kept: BTreeMap<u64, (Vec<StyledSpan>, Vec<LineHint>)>,
}

impl ScrollAnim {
    pub fn new() -> Self {
        ScrollAnim {
            offset_px: 0.0,
            follows_until: None,
            kept: BTreeMap::new(),
        }
    }

    /// Take over the lines of `view` that `snapshot`, about to be applied to
    /// it, leaves out and an animation can still show in a window of `reach`
    /// rows: the offset is at most one window either way. `carried` is by how
    /// many lines an edit moved the window along with its text, and so the kept
    /// ones. The snapshot covers `sent` rows, which are fewer than `reach` when
    /// two windows of different heights show the view.
    ///
    /// An edit leaves kept lines as they were: they are on their way out, and
    /// old text is less of a disturbance than a blank row or a jump. Within the
    /// window it is the snapshot that says which lines there are.
    pub fn keep(
        &mut self,
        view: &ViewState,
        snapshot: &ViewSnapshot,
        carried: i64,
        sent: u64,
        reach: u64,
    ) {
        let top = snapshot.place.top_line;
        let covered = top..top.saturating_add(sent);
        let near = top.saturating_sub(reach)..=top.saturating_add(reach.saturating_mul(2));
        let slides_out = |line: u64| near.contains(&line) && !covered.contains(&line);
        let renumbered = |line: u64| {
            line.checked_add_signed(carried)
                .filter(|&to| slides_out(to))
        };
        self.kept = std::mem::take(&mut self.kept)
            .into_iter()
            .filter_map(|(line, kept)| Some((renumbered(line)?, kept)))
            .collect();
        for (&line, spans) in &view.lines {
            if let Some(to) = renumbered(line) {
                let hints = view.line_hints.get(&line).cloned().unwrap_or_default();
                self.kept.insert(to, (spans.clone(), hints));
            }
        }
    }

    /// Let go of the kept lines.
    pub fn forget(&mut self) {
        self.kept.clear();
    }

    /// The viewport moved by `delta` rows (positive = toward the end of the
    /// buffer). Small moves add their pixel distance to the offset, clamped to
    /// one viewport height (retargeting is additive, so wheel ticks compose). A
    /// move past a full screen snaps instead: the swept region was never in the
    /// client's line cache, and sliding blank rows through the window is worse
    /// than a cut.
    pub fn scrolled(&mut self, delta: i64, line_h: f32, rows: u64) {
        if delta == 0 {
            return;
        }
        if delta.unsigned_abs() > rows {
            self.offset_px = 0.0;
            return;
        }
        let max = rows as f32 * line_h;
        self.offset_px = (self.offset_px + delta as f32 * line_h).clamp(-max, max);
    }

    /// The viewport moved by `delta` rows to keep the caret in sight, which is
    /// therefore at the edge it moved towards. A step ([`longest_step`]) puts it
    /// there at once. A longer way slides, over its own length only: what is left
    /// of the slides before would keep the caret out of sight for longer. For the
    /// same reason one that comes before a slide of the last would be over does
    /// not slide: a held page key makes many a second. `sent` is the height the
    /// server goes by, `reach` the one an animation covers.
    pub fn followed(&mut self, delta: i64, line_h: f32, sent: u64, reach: u64, now: Instant) {
        if delta == 0 {
            return;
        }
        self.offset_px = 0.0;
        if delta.unsigned_abs() <= longest_step(sent) {
            return;
        }
        let distance = delta.unsigned_abs().min(reach) as f32 * line_h;
        let until = self.follows_until.replace(now + slide_time(distance));
        if until.is_none_or(|until| now >= until) {
            self.scrolled(delta, line_h, reach);
        }
    }

    /// Slide over no more than the `above` px of text there are before the
    /// window's first line.
    pub fn limit(&mut self, above: f32) {
        self.offset_px = self.offset_px.min(above);
    }

    /// Advance by `dt` (caller clamps to [`MAX_FRAME_DT`]) and report whether
    /// the animation is still live — i.e. whether the frame being painted
    /// needs a successor. A `dt` of zero paints the current offset unchanged
    /// (the first frame after idle).
    pub fn tick(&mut self, dt: Duration) -> bool {
        if self.offset_px == 0.0 {
            return false;
        }
        self.offset_px *= (-dt.as_secs_f32() / TAU.as_secs_f32()).exp();
        if self.offset_px.abs() < SETTLE_PX {
            self.offset_px = 0.0;
            self.forget();
        }
        self.offset_px != 0.0
    }

    /// The pixel offset paint adds to every document line's y this frame.
    pub fn offset(&self) -> f32 {
        self.offset_px
    }

    pub fn active(&self) -> bool {
        self.offset_px != 0.0
    }
}

/// How many rows `to` is below `from`, negative when it is above. Only as far as
/// an animation reaches: more than `most` rows, or a line on the way that
/// `row_count` has no answer for, is `most` and one.
pub(crate) fn rows_between(
    from: RowRef,
    to: RowRef,
    most: u64,
    row_count: impl Fn(u64) -> Option<u32>,
) -> i64 {
    if to < from {
        return -rows_between(to, from, most, row_count);
    }
    let most = i64::try_from(most).unwrap_or(i64::MAX - 1);
    let mut rows = i64::from(to.row) - i64::from(from.row);
    for line in from.line..to.line {
        match row_count(line) {
            Some(count) if rows <= most => rows += i64::from(count),
            _ => return most + 1,
        }
    }
    rows.clamp(0, most + 1)
}

/// The lines a frame paints for a view: those it holds, and beside them the
/// ones only its animation still shows.
#[derive(Clone, Copy)]
pub(crate) struct PaintedLines<'a> {
    pub view: &'a ViewState,
    pub anim: Option<&'a ScrollAnim>,
}

impl<'a> PaintedLines<'a> {
    pub fn spans(self, line: u64) -> Option<&'a [StyledSpan]> {
        let held = self.view.lines.get(&line);
        held.or_else(|| self.kept(line).map(|(spans, _)| spans))
            .map(Vec::as_slice)
    }

    pub fn hints(self, line: u64) -> &'a [LineHint] {
        let hints = if self.view.lines.contains_key(&line) {
            self.view.line_hints.get(&line)
        } else {
            self.kept(line).map(|(_, hints)| hints)
        };
        hints.map_or(&[], Vec::as_slice)
    }

    fn kept(self, line: u64) -> Option<&'a (Vec<StyledSpan>, Vec<LineHint>)> {
        self.anim?.kept.get(&line)
    }
}

/// The blink phase index `elapsed` after the last reset — even phases are
/// visible. Kept as an index (not a bool) so a repaint decision can compare
/// "phase painted" against "phase now".
pub(crate) fn blink_phase(elapsed: Duration) -> u64 {
    (elapsed.as_millis() / BLINK_INTERVAL.as_millis()) as u64
}

/// Whether the caret is in its visible phase.
pub(crate) fn blink_visible(elapsed: Duration) -> bool {
    blink_phase(elapsed).is_multiple_of(2)
}

/// Time until the next phase flip, used as the `WaitUntil` deadline for a
/// blinking caret. This gives two wakes per second, not a frame stream.
pub(crate) fn blink_next_flip(elapsed: Duration) -> Duration {
    let period = BLINK_INTERVAL.as_millis();
    Duration::from_millis((period - elapsed.as_millis() % period) as u64)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    const LINE_H: f32 = 20.0;
    const ROWS: u64 = 40;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn scroll_starts_at_the_old_position_and_settles_to_rest() {
        let mut anim = ScrollAnim::new();
        anim.scrolled(3, LINE_H, ROWS);
        // Offset equals the distance scrolled: paint shows the screen unmoved.
        assert_eq!(anim.offset(), 60.0);
        // dt = 0 (first frame after idle): no decay, still live.
        assert!(anim.tick(ms(0)));
        assert_eq!(anim.offset(), 60.0);
        // One time constant decays to 1/e.
        assert!(anim.tick(ms(50)));
        assert!((anim.offset() - 60.0 / std::f32::consts::E).abs() < 0.01);
        // Enough ticks settle exactly to zero and report the animation dead.
        for _ in 0..100 {
            anim.tick(ms(16));
        }
        assert_eq!(anim.offset(), 0.0);
        assert!(!anim.active());
        assert!(!anim.tick(ms(16)));
    }

    #[test]
    fn decay_is_frame_rate_independent() {
        let mut coarse = ScrollAnim::new();
        let mut fine = ScrollAnim::new();
        coarse.scrolled(-10, LINE_H, ROWS);
        fine.scrolled(-10, LINE_H, ROWS);
        coarse.tick(ms(32));
        fine.tick(ms(8));
        fine.tick(ms(8));
        fine.tick(ms(8));
        fine.tick(ms(8));
        assert!((coarse.offset() - fine.offset()).abs() < 0.01);
    }

    #[test]
    fn retargeting_is_additive_and_clamped() {
        let mut anim = ScrollAnim::new();
        anim.scrolled(2, LINE_H, ROWS);
        anim.tick(ms(10));
        let mid = anim.offset();
        // A second scroll mid-flight adds its distance to the live offset.
        anim.scrolled(2, LINE_H, ROWS);
        assert!((anim.offset() - (mid + 40.0)).abs() < 0.01);
        // Scrolling back the other way subtracts.
        anim.scrolled(-2, LINE_H, ROWS);
        assert!((anim.offset() - mid).abs() < 0.01);
        // The offset never exceeds one viewport height in either direction.
        for _ in 0..100 {
            anim.scrolled(30, LINE_H, ROWS);
        }
        assert_eq!(anim.offset(), ROWS as f32 * LINE_H);
        for _ in 0..100 {
            anim.scrolled(-30, LINE_H, ROWS);
        }
        assert_eq!(anim.offset(), -(ROWS as f32 * LINE_H));
    }

    #[test]
    fn a_jump_past_one_screen_snaps() {
        let mut anim = ScrollAnim::new();
        anim.scrolled(ROWS as i64 + 1, LINE_H, ROWS);
        assert!(!anim.active());
        // Even mid-animation: the jump discards the live offset entirely.
        anim.scrolled(5, LINE_H, ROWS);
        assert!(anim.active());
        anim.scrolled(-5000, LINE_H, ROWS);
        assert!(!anim.active());
        // Exactly one screen still animates (the C-v page case).
        anim.scrolled(ROWS as i64, LINE_H, ROWS);
        assert_eq!(anim.offset(), ROWS as f32 * LINE_H);
    }

    /// A quarter of the window is a step; more is a slide of its own length,
    /// whatever is left of the ones before.
    #[test]
    fn a_window_follows_its_caret_by_steps_and_slides() {
        for sign in [1, -1] {
            let mut anim = ScrollAnim::new();
            let mut now = Instant::now();
            let mut follow = |delta: i64| {
                now += ms(400);
                anim.followed(sign * delta, LINE_H, ROWS, ROWS, now);
                let offset = anim.offset();
                anim.tick(ms(33));
                offset * sign as f32 / LINE_H
            };
            assert_eq!([follow(1), follow(10), follow(11)], [0.0, 0.0, 11.0]);
            assert_eq!([follow(20), follow(20)], [20.0, 20.0]);
            // Until the window moves again a slide goes on.
            assert!((0.0..20.0).contains(&follow(0).abs()) && follow(0) != 0.0);
            assert_eq!(follow(1), 0.0);
            assert_eq!([follow(40), follow(41)], [40.0, 0.0]);
        }
        // However low the window is, it takes more than three rows.
        let (mut anim, now) = (ScrollAnim::new(), Instant::now());
        anim.followed(3, LINE_H, 5, 5, now);
        assert!(!anim.active());
        anim.followed(4, LINE_H, 5, 5, now);
        assert_eq!(anim.offset(), 80.0);
        // The lower of two windows on a view says what a step is.
        anim.followed(6, LINE_H, 12, 40, now + ms(400));
        assert_eq!(anim.offset(), 120.0);
    }

    /// However long it goes on, a move that comes before the last one could have
    /// come to rest is a cut.
    #[test]
    fn a_window_that_follows_its_caret_again_and_again_slides_once() {
        let mut anim = ScrollAnim::new();
        let start = Instant::now();
        let mut follow = |at, delta| {
            anim.followed(delta, LINE_H, ROWS, ROWS, start + ms(at));
            anim.offset() / LINE_H
        };
        assert_eq!(follow(0, 40), 40.0);
        for at in 1..40 {
            assert_eq!(follow(30 * at, 40), 0.0);
        }
        // Forty rows take 369 ms, twenty 334, and a step does not count.
        assert_eq!(follow(1170 + 365, -20), 0.0);
        assert_eq!(follow(1535 + 200, -1), 0.0);
        assert_eq!(follow(1535 + 340, -20), -20.0);
        assert_eq!(follow(1875 + 340, 40), 40.0);
    }

    #[test]
    fn a_slide_takes_as_long_as_it_is_said_to() {
        for rows in [4_u16, 20, 40] {
            let mut anim = ScrollAnim::new();
            anim.scrolled(rows.into(), LINE_H, ROWS);
            let time = slide_time(f32::from(rows) * LINE_H);
            assert!(anim.tick(time - ms(2)));
            assert!(!anim.tick(ms(4)));
        }
    }

    #[test]
    fn zero_delta_is_inert() {
        let mut anim = ScrollAnim::new();
        anim.scrolled(0, LINE_H, ROWS);
        assert!(!anim.active());
        assert_eq!(anim.offset(), 0.0);
    }

    /// Two windows of one view can be of different heights: the snapshot covers
    /// the lower one, and lines slide as far as the higher one shows.
    #[test]
    fn lines_are_kept_past_what_was_sent_and_as_far_as_the_window() {
        let view = ViewState {
            lines: (0..100).map(|line| (line, Vec::new())).collect(),
            ..ViewState::default()
        };
        let snapshot = ViewSnapshot {
            view: iota_protocol::ViewId(1),
            version: 1,
            place: iota_protocol::Place {
                top_line: 46,
                ..iota_protocol::Place::default()
            },
            lines: Vec::new(),
            cursors: Vec::new(),
        };
        let mut anim = ScrollAnim::new();
        anim.keep(&view, &snapshot, 0, 7, 19);
        let kept: Vec<u64> = anim.kept.keys().copied().collect();
        let expected: Vec<u64> = (27..46).chain(53..=84).collect();
        assert_eq!(kept, expected);
        // Moved by an edit, they have the numbers of where they are.
        anim.keep(&ViewState::default(), &snapshot, 5, 7, 19);
        let kept: Vec<u64> = anim.kept.keys().copied().collect();
        let expected: Vec<u64> = (32..46).chain(58..=84).collect();
        assert_eq!(kept, expected);
    }

    #[test]
    fn a_wrapped_scroll_is_as_long_as_the_rows_it_passes() {
        let at = |line, row| RowRef { line, row };
        // Lines of one row, two and three, again and again, up to line 30.
        let count = |line: u64| (line < 30).then_some(line as u32 % 3 + 1);
        let between = |from, to| rows_between(from, to, 12, count);
        assert_eq!(between(at(1, 0), at(1, 0)), 0);
        assert_eq!(between(at(2, 0), at(2, 2)), 2);
        assert_eq!(between(at(0, 0), at(3, 0)), 6);
        assert_eq!(between(at(1, 1), at(5, 2)), 9);
        assert_eq!(between(at(5, 2), at(1, 1)), -9);
        // A whole window is as far as it goes, and an unknown line further.
        assert_eq!(between(at(0, 0), at(6, 0)), 12);
        assert_eq!(between(at(0, 0), at(6, 1)), 13);
        assert_eq!(between(at(0, 0), at(u64::MAX, 0)), 13);
        assert_eq!(between(at(29, 0), at(31, 0)), 13);
        assert_eq!(between(at(31, 0), at(29, 0)), -13);
    }

    #[test]
    fn blink_phases_flip_every_interval() {
        assert!(blink_visible(ms(0)));
        assert!(blink_visible(ms(499)));
        assert!(!blink_visible(ms(500)));
        assert!(!blink_visible(ms(999)));
        assert!(blink_visible(ms(1000)));
        assert_eq!(blink_phase(ms(0)), 0);
        assert_eq!(blink_phase(ms(1499)), 2);
    }

    #[test]
    fn blink_next_flip_reaches_the_boundary() {
        assert_eq!(blink_next_flip(ms(0)), ms(500));
        assert_eq!(blink_next_flip(ms(499)), ms(1));
        // On the boundary the phase already flipped; the next one is a full
        // interval out.
        assert_eq!(blink_next_flip(ms(500)), ms(500));
        assert_eq!(blink_next_flip(ms(1250)), ms(250));
    }
}
