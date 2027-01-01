//! How many VMs may exist, and how many of them may answer at the same time.
//!
//! Once every CPU is busy, one more VM makes nothing faster, and the switching between them costs.
//! Requests wait for their turn then. VMs that wait for something else, such as a database, leave the
//! CPU alone and may be as many as they like.
//!
//! On a Mac, VMs run inside another one, and more VMs than CPUs slow all of them down so much that 10
//! on 8 CPUs answer a fiftieth of what 8 can, even if most of them sleep.

use std::fs;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

/// Long work must not keep others out for good: if nothing ends for this long, one more may start.
const STUCK: Duration = Duration::from_secs(1);
const LONGEST: Duration = Duration::from_secs(5);

struct State {
    running: usize,
    ended: Instant,
    measured: Instant,
    /// Time without work, and all time.
    times: (u64, u64),
    full: bool,
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| {
    let now = Instant::now();
    Mutex::new(State { running: 0, ended: now, measured: now, times: times(), full: false })
});
static CPUS: LazyLock<usize> = LazyLock::new(|| std::thread::available_parallelism().map_or(1, |cpus| cpus.get()));

static APPLE: LazyLock<bool> = LazyLock::new(|| {
    let text = fs::read_to_string("/proc/cpuinfo").unwrap_or_default();
    text.lines().any(|line| line.starts_with("CPU implementer") && line.ends_with("0x61"))
});

/// How many VMs the functions may have together.
pub fn most_vms() -> usize {
    if *APPLE { *CPUS } else { usize::MAX }
}

/// Lasts while a VM answers.
pub struct Turn(());

impl Turn {
    /// None if it is better to wait. `since` is when the request came.
    pub fn take(since: Instant) -> Option<Turn> {
        let mut state = STATE.lock().unwrap();
        if state.measured.elapsed() > Duration::from_millis(200) {
            let times = times();
            state.full = is_full(state.times, times);
            (state.times, state.measured) = (times, Instant::now());
        }
        let patient = state.ended.elapsed() < STUCK && since.elapsed() < LONGEST;
        if state.running >= *CPUS && state.full && patient {
            return None;
        }
        state.running += 1;
        // The next one gives this one some time as well.
        state.ended = Instant::now();
        Some(Turn(()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut state = STATE.lock().unwrap();
        state.running -= 1;
        state.ended = Instant::now();
    }
}

fn is_full(before: (u64, u64), now: (u64, u64)) -> bool {
    let (free, all) = (now.0.saturating_sub(before.0), now.1.saturating_sub(before.1));
    all > 0 && free * 100 < all * 15
}

fn times() -> (u64, u64) {
    let text = fs::read_to_string("/proc/stat").unwrap_or_default();
    // user nice system idle iowait irq softirq steal
    let numbers: Vec<u64> = text.lines().next().unwrap_or("").split_whitespace().skip(1).take(8).flat_map(str::parse).collect();
    (numbers.iter().skip(3).take(2).sum(), numbers.iter().sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_cpu_is_full() {
        assert!(is_full((100, 1000), (110, 1100)));
        assert!(!is_full((100, 1000), (150, 1100)));
        assert!(!is_full((100, 1000), (100, 1000)));
    }
}
