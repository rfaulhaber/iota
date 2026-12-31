//! Startup and memory statistics (docs/releasing.org).
//! With `IOTA_STATS=1` the server logs, under the [`TARGET`] log target, how
//! long each bootstrap phase took, when the first render went out, and the
//! resident set at that point and at exit. The binary adds its own lines for
//! the client side (connecting, restoring the session). The GUI's
//! `IOTA_GUI_STATS` frame statistics are separate.
//!
//! Next to no cost when the variable is unset: recording and logging check one
//! flag and return, though `phase` still reads the clock for the instant it
//! hands back. The recorder is process-global because the server thread records
//! its phases and the client thread its own steps against one clock, and
//! because there is one server per process.

use std::sync::OnceLock;
use std::time::{Duration, Instant};

use parking_lot::Mutex;

/// The log target the statistics go out under; the binary raises this
/// target to `info` when the variable is set, so `IOTA_STATS=1` alone shows
/// them without a `RUST_LOG`.
pub const TARGET: &str = "iota_server::stats";

/// The recorder: the flag, the origin of the clock, the phases in the order
/// they ended, and when the first render went out.
pub struct Stats {
    enabled: bool,
    start: Instant,
    phases: Mutex<Vec<(&'static str, Duration)>>,
    first_render: OnceLock<Duration>,
}

static GLOBAL: OnceLock<Stats> = OnceLock::new();

impl Stats {
    fn new(enabled: bool) -> Self {
        Stats {
            enabled,
            start: Instant::now(),
            phases: Mutex::new(Vec::new()),
            first_render: OnceLock::new(),
        }
    }

    fn from_env() -> Self {
        let enabled = std::env::var_os("IOTA_STATS").is_some_and(|v| !v.is_empty() && v != "0");
        Self::new(enabled)
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    /// Record `name` as the phase that began at `began` and ends now; the
    /// returned instant is the next phase's start.
    pub fn phase(&self, name: &'static str, began: Instant) -> Instant {
        let now = Instant::now();
        if self.enabled {
            self.phases.lock().push((name, now.duration_since(began)));
        }
        now
    }

    /// The phases recorded so far, in order.
    pub fn phases(&self) -> Vec<(&'static str, Duration)> {
        self.phases.lock().clone()
    }

    /// Log one line now with the time `name` took since `began` and the time
    /// elapsed since the start. For the client side, whose steps come after
    /// the server's first render and are not phases of it.
    pub fn note(&self, name: &'static str, began: Instant) {
        if !self.enabled {
            return;
        }
        log::info!(
            target: TARGET,
            "{name} {} (at {} since start)",
            ms(began.elapsed()),
            ms(self.start.elapsed())
        );
    }

    /// The first render of any connection: log the phases, the time since
    /// the start and the resident set. Idempotent: only the first call logs.
    /// Returns the recorded time of that first render.
    pub fn first_render(&self) -> Option<Duration> {
        if !self.enabled {
            return None;
        }
        let mut logged = false;
        let at = *self.first_render.get_or_init(|| {
            logged = true;
            self.start.elapsed()
        });
        if logged {
            let phases = self.phases();
            let line: Vec<String> = phases
                .iter()
                .map(|(name, took)| format!("{name} {}", ms(*took)))
                .collect();
            let total: Duration = phases.iter().map(|(_, took)| *took).sum();
            log::info!(target: TARGET, "phases: {} (sum {})", line.join(" · "), ms(total));
            log::info!(
                target: TARGET,
                "first render at {} · rss {}",
                ms(at),
                mib(rss_bytes())
            );
        }
        Some(at)
    }

    /// When the first render went out, if it has.
    pub fn first_render_at(&self) -> Option<Duration> {
        self.first_render.get().copied()
    }

    /// The server loop has returned: log the time since the start and the
    /// resident set now.
    pub fn exit(&self) {
        if !self.enabled {
            return;
        }
        log::info!(
            target: TARGET,
            "exit at {} · rss {}",
            ms(self.start.elapsed()),
            mib(rss_bytes())
        );
    }
}

/// The process's recorder, created from the environment on first use.
pub fn global() -> &'static Stats {
    GLOBAL.get_or_init(Stats::from_env)
}

/// Whether statistics are being collected.
pub fn enabled() -> bool {
    global().enabled()
}

/// Start the clock. The binary calls this first thing; a server built
/// without it counts from its first phase.
pub fn start() {
    let _ = global();
}

/// See [`Stats::phase`].
pub fn phase(name: &'static str, began: Instant) -> Instant {
    global().phase(name, began)
}

/// See [`Stats::note`].
pub fn note(name: &'static str, began: Instant) {
    global().note(name, began);
}

/// See [`Stats::first_render`].
pub fn first_render() {
    global().first_render();
}

/// See [`Stats::exit`].
pub fn exit() {
    global().exit();
}

fn ms(d: Duration) -> String {
    format!("{:.1} ms", d.as_secs_f64() * 1000.0)
}

fn mib(bytes: Option<u64>) -> String {
    match bytes {
        Some(bytes) => format!("{:.1} MiB", bytes as f64 / (1024.0 * 1024.0)),
        None => "unknown".to_string(),
    }
}

/// The process's resident set size in bytes, or `None` where the platform
/// gives no answer. One small function with a platform arm each: Linux's
/// `/proc/self/status` (`VmRSS`, in kB), macOS's `task_info`, Windows's
/// `GetProcessMemoryInfo`.
#[cfg(target_os = "linux")]
pub fn rss_bytes() -> Option<u64> {
    let status = fs_err::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|n| n.parse().ok())?;
    Some(kib * 1024)
}

#[cfg(target_os = "macos")]
pub fn rss_bytes() -> Option<u64> {
    let mut info: libc::mach_task_basic_info = unsafe { std::mem::zeroed() };
    let mut count = libc::MACH_TASK_BASIC_INFO_COUNT;
    // SAFETY: `mach_task_self` names this process; `info` is a zeroed struct
    // of the flavor's own type and `count` its size in integers, which is
    // the contract `task_info` documents for MACH_TASK_BASIC_INFO.
    let rc = unsafe {
        libc::task_info(
            libc::mach_task_self(),
            libc::MACH_TASK_BASIC_INFO,
            std::ptr::addr_of_mut!(info).cast(),
            &mut count,
        )
    };
    (rc == libc::KERN_SUCCESS).then_some(info.resident_size)
}

#[cfg(windows)]
pub fn rss_bytes() -> Option<u64> {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut counters: PROCESS_MEMORY_COUNTERS = unsafe { std::mem::zeroed() };
    // SAFETY: the current process's pseudo-handle needs no closing, and
    // `counters` is a zeroed struct of the size passed, as the call requires.
    let ok = unsafe {
        GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut counters,
            std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        )
    };
    (ok != 0).then_some(counters.WorkingSetSize as u64)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
pub fn rss_bytes() -> Option<u64> {
    None
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    /// The probe works on Linux and returns more than 1 MiB, which any
    /// process that has loaded a Lua runtime exceeds.
    #[cfg(target_os = "linux")]
    #[test]
    fn rss_bytes_is_some_on_linux() {
        let rss = rss_bytes().unwrap();
        assert!(rss > 1 << 20, "{rss}");
    }

    /// With the variable unset, the recorder records and reports nothing. With
    /// it set, it keeps the phases in order and records the first render once.
    #[test]
    fn the_stats_path_is_inert_when_unset() {
        let off = Stats::new(false);
        let began = Instant::now();
        let next = off.phase("tokio", began);
        assert!(next >= began);
        assert!(off.phases().is_empty());
        assert_eq!(off.first_render(), None);
        assert_eq!(off.first_render_at(), None);
        off.exit();

        let on = Stats::new(true);
        let mark = on.phase("tokio", Instant::now());
        on.phase("lua runtime", mark);
        let names: Vec<&str> = on.phases().iter().map(|(n, _)| *n).collect();
        assert_eq!(names, ["tokio", "lua runtime"]);
        let first = on.first_render().unwrap();
        assert_eq!(on.first_render(), Some(first));
        assert_eq!(on.first_render_at(), Some(first));
    }

    /// The process recorder reads the environment once; under `cargo test`
    /// the variable is unset, so the global is off.
    #[test]
    fn the_global_recorder_follows_the_environment() {
        let set = std::env::var_os("IOTA_STATS").is_some_and(|v| !v.is_empty() && v != "0");
        assert_eq!(enabled(), set);
    }
}
