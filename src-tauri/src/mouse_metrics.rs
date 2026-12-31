//! Optional per-sample input diagnostics. No coordinates or key data are retained.
use std::{
    sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    time::Instant,
};

static ENABLED: AtomicBool = AtomicBool::new(false);
static SENT: Stream = Stream::new();
static RECEIVED: Stream = Stream::new();

struct Stream {
    count: AtomicU64,
    last_us: AtomicU64,
    max_gap_us: AtomicU64,
}

impl Stream {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            last_us: AtomicU64::new(0),
            max_gap_us: AtomicU64::new(0),
        }
    }

    fn observe(&self, now: Instant) {
        static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let us = now
            .saturating_duration_since(*BASE.get_or_init(|| now))
            .as_micros() as u64
            + 1;
        self.count.fetch_add(1, Relaxed);
        let previous = self.last_us.fetch_max(us, Relaxed);
        if previous != 0 {
            self.max_gap_us
                .fetch_max(us.saturating_sub(previous), Relaxed);
        }
    }

    fn take_gap(&self) -> u64 {
        self.last_us.store(0, Relaxed);
        self.max_gap_us.swap(0, Relaxed)
    }
}
static MERGED: AtomicU64 = AtomicU64::new(0);
static DISPATCHED: AtomicU64 = AtomicU64::new(0);
static MAX_DISPATCH_US: AtomicU64 = AtomicU64::new(0);

#[derive(Default)]
pub(crate) struct Sample {
    pub sent: u64,
    pub received: u64,
    pub send_gap_us: u64,
    pub receive_gap_us: u64,
    pub merged: u64,
    pub dispatched: u64,
    pub max_dispatch_us: u64,
}

pub(crate) fn sample(enabled: bool) -> Sample {
    if !ENABLED.swap(enabled, Relaxed) && !enabled {
        return Sample::default();
    }
    Sample {
        sent: SENT.count.swap(0, Relaxed),
        received: RECEIVED.count.swap(0, Relaxed),
        send_gap_us: SENT.take_gap(),
        receive_gap_us: RECEIVED.take_gap(),
        merged: MERGED.swap(0, Relaxed),
        dispatched: DISPATCHED.swap(0, Relaxed),
        max_dispatch_us: MAX_DISPATCH_US.swap(0, Relaxed),
    }
}

pub(crate) fn sent() {
    if ENABLED.load(Relaxed) {
        SENT.observe(Instant::now());
    }
}

#[cfg(any(target_os = "macos", test))]
pub(crate) fn coalesced() {
    if ENABLED.load(Relaxed) {
        MERGED.fetch_add(1, Relaxed);
    }
}

pub(crate) fn received() -> Option<Instant> {
    ENABLED.load(Relaxed).then(|| {
        let now = Instant::now();
        RECEIVED.observe(now);
        now
    })
}

pub(crate) fn dispatched(start: Instant) {
    DISPATCHED.fetch_add(1, Relaxed);
    MAX_DISPATCH_US.fetch_max(start.elapsed().as_micros() as u64, Relaxed);
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timing_uses_only_intervals_within_one_sample() {
        let stream = Stream::new();
        let now = Instant::now();
        for us in [0, 1000, 12000, 13500] {
            stream.observe(now + std::time::Duration::from_micros(us));
        }
        assert_eq!(stream.take_gap(), 11000);
        stream.observe(now + std::time::Duration::from_secs(1));
        assert_eq!(stream.take_gap(), 0);
    }
}
