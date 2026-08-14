//! Animation state machines (GC-2; `docs/gui.md` §4 "Animation & pacing"):
//! the scroll interpolator and the caret-blink phase math. Both are pure over
//! injected clocks — no `Instant::now()` here — so the §6 headless tests can
//! feed viewport states and ticks and assert offsets, clamp, and settle.

use std::time::Duration;

/// Exponential-decay time constant for the scroll offset. ~150 ms to settle
/// from a one-line scroll, ~370 ms from a full page — snappy for line moves,
/// readable for jumps.
const TAU: Duration = Duration::from_millis(50);

/// Below half a pixel the offset snaps to zero and the animation ends.
const SETTLE_PX: f32 = 0.5;

/// Caret blink half-period: visible for one interval, hidden for the next.
const BLINK_INTERVAL: Duration = Duration::from_millis(500);

/// Upper bound on one frame's `dt`: a compositor stall slows the animation
/// instead of teleporting it (GU-8's clamped dt).
pub(crate) const MAX_FRAME_DT: Duration = Duration::from_millis(50);

/// Smooth scrolling (GU-2): a pixel offset layered over the line-quantized
/// viewport, decaying to zero. The offset is where the *old* content sits
/// relative to the new `top_line` — paint adds it to every line's y — so a
/// scroll starts with the screen unmoved and slides it to rest.
pub(crate) struct ScrollAnim {
    offset_px: f32,
}

impl ScrollAnim {
    pub fn new() -> Self {
        ScrollAnim { offset_px: 0.0 }
    }

    /// The viewport moved by `delta` lines (positive = toward the end of the
    /// buffer). Small moves add their pixel distance to the offset —
    /// retargeting is additive, so wheel ticks compose — clamped to one
    /// viewport height. A move past a full screen snaps instead: the swept
    /// region was never in the client's line cache, and sliding blank rows
    /// through the window is worse than a cut.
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

    /// Cancel the animation: the geometry it was computed against changed
    /// (resize, scale, font), or animation is disabled.
    pub fn snap(&mut self) {
        self.offset_px = 0.0;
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

/// Time until the next phase flip — the `WaitUntil` deadline for a blinking
/// caret. Two wakes per second, not a frame stream.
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

    #[test]
    fn snap_cancels_and_zero_delta_is_inert() {
        let mut anim = ScrollAnim::new();
        anim.scrolled(0, LINE_H, ROWS);
        assert!(!anim.active());
        anim.scrolled(4, LINE_H, ROWS);
        anim.snap();
        assert!(!anim.active());
        assert_eq!(anim.offset(), 0.0);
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
