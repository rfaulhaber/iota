//! Frame statistics: set `IOTA_GUI_STATS=1` and the GUI records per-frame prep
//! time, surface-acquire wait, and frame-to-frame interval, split by whether an
//! animation was live, then logs a percentile summary at exit. What to look
//! for: prep should stay well inside the keystroke budget (DESIGN §6.5),
//! animating intervals should match the display's refresh period, and a
//! quiescent editor should record no frames at all.

use std::time::{Duration, Instant};

/// Recording stops here (a memory bound, not a sampling policy; ~200k frames
/// is nearly an hour of continuous 60 Hz animation).
const MAX_FRAMES: usize = 200_000;

struct Frame {
    prep_us: u64,
    acquire_us: u64,
    /// Frame start (the paint entry point); consecutive starts approximate
    /// the present cadence while animating.
    at: Instant,
    animating: bool,
}

pub(crate) struct FrameStats {
    enabled: bool,
    frames: Vec<Frame>,
}

impl FrameStats {
    pub fn from_env() -> Self {
        let enabled = std::env::var_os("IOTA_GUI_STATS").is_some_and(|v| v != "0");
        FrameStats {
            enabled,
            frames: Vec::new(),
        }
    }

    pub fn record(&mut self, at: Instant, prep: Duration, acquire: Duration, animating: bool) {
        if !self.enabled || self.frames.len() >= MAX_FRAMES {
            return;
        }
        self.frames.push(Frame {
            prep_us: prep.as_micros() as u64,
            acquire_us: acquire.as_micros() as u64,
            at,
            animating,
        });
    }

    /// Log the summary; called once when the event loop ends.
    pub fn log_summary(&self) {
        if !self.enabled {
            return;
        }
        log::info!("frame stats: {} frames total", self.frames.len());
        for (label, animating) in [("animating", true), ("quiescent", false)] {
            let bucket: Vec<&Frame> = self
                .frames
                .iter()
                .filter(|f| f.animating == animating)
                .collect();
            if bucket.is_empty() {
                log::info!("frame stats [{label}]: 0 frames");
                continue;
            }
            let prep: Vec<u64> = bucket.iter().map(|f| f.prep_us).collect();
            let acquire: Vec<u64> = bucket.iter().map(|f| f.acquire_us).collect();
            // Intervals only between *consecutive recorded* frames in the same
            // regime, so a gap through the other regime is not a sample. Idle
            // time between two quiescent frames is counted, which leaves only
            // the animating intervals measuring cadence.
            let intervals: Vec<u64> = self
                .frames
                .windows(2)
                .filter(|w| w[0].animating == animating && w[1].animating == animating)
                .map(|w| w[1].at.duration_since(w[0].at).as_micros() as u64)
                .collect();
            log::info!(
                "frame stats [{label}]: {} frames; prep µs p50/p95 {}/{}; acquire µs p50/p95 {}/{}; interval µs p50/p95 {}/{} ({} samples)",
                bucket.len(),
                percentile(&prep, 50),
                percentile(&prep, 95),
                percentile(&acquire, 50),
                percentile(&acquire, 95),
                percentile(&intervals, 50),
                percentile(&intervals, 95),
                intervals.len(),
            );
        }
    }
}

/// Nearest-rank percentile; 0 for an empty set.
fn percentile(values: &[u64], pct: u32) -> u64 {
    if values.is_empty() {
        return 0;
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let rank = (sorted.len() as u64 * u64::from(pct)).div_ceil(100);
    sorted[(rank.max(1) as usize - 1).min(sorted.len() - 1)]
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn percentile_is_nearest_rank() {
        assert_eq!(percentile(&[], 50), 0);
        assert_eq!(percentile(&[7], 50), 7);
        assert_eq!(percentile(&[1, 2, 3, 4], 50), 2);
        assert_eq!(percentile(&[4, 3, 2, 1], 95), 4);
        assert_eq!(
            percentile(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100], 95),
            100
        );
        assert_eq!(
            percentile(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 100], 90),
            90
        );
    }
}
