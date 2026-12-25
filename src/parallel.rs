//! Shared upload and download limits with a combined process-wide ceiling.
use std::sync::{Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

pub const MAX: usize = 48;
const WINDOW: Duration = Duration::from_secs(4);

static TOTAL: LazyLock<Limit> = LazyLock::new(|| Limit::with_initial(MAX));
pub static UPLOADS: LazyLock<Limit> = LazyLock::new(Limit::new);
pub static DOWNLOADS: LazyLock<Limit> = LazyLock::new(|| Limit::with_initial(12));

pub struct Limit {
    state: Mutex<State>,
    changed: Condvar,
}

struct State {
    limit: usize,
    active: usize,
    saturated: bool,
    since: Instant,
    requests: usize,
    bytes: u64,
    // Before a probe: limit, requests/second, bytes/second.
    baseline: Option<(usize, f64, f64)>,
    hold: usize,
    probe_lower: bool,
    resume: Instant,
}

impl State {
    fn new(now: Instant) -> Self {
        Self {
            limit: 24,
            active: 0,
            saturated: false,
            since: now,
            requests: 0,
            bytes: 0,
            baseline: None,
            hold: 0,
            probe_lower: false,
            resume: now,
        }
    }

    fn record(&mut self, bytes: u64, now: Instant) {
        self.requests += 1;
        self.bytes += bytes;
        let elapsed = now.saturating_duration_since(self.since);
        if elapsed < WINDOW || self.requests < 8 {
            return;
        }
        let rps = self.requests as f64 / elapsed.as_secs_f64();
        let bps = self.bytes as f64 / elapsed.as_secs_f64();
        if self.saturated && now >= self.resume {
            if let Some((previous, old_rps, old_bps)) = self.baseline.take() {
                let (current, old) = if self.bytes / self.requests as u64 >= 65536 && old_bps > 0. {
                    (bps, old_bps)
                } else {
                    (rps, old_rps)
                };
                if self.limit < previous {
                    if current < old * 0.95 {
                        self.limit = previous;
                    }
                    self.hold = 3;
                } else if current <= old * 1.05 {
                    self.limit = previous;
                    self.hold = 3;
                    self.probe_lower = true;
                }
            }
            if self.hold > 0 {
                self.hold -= 1;
            } else if (self.probe_lower || self.limit == MAX) && self.limit > 1 {
                self.probe_lower = false;
                self.baseline = Some((self.limit, rps, bps));
                self.limit -= self.limit.div_ceil(4).min(self.limit - 1);
            } else if self.limit < MAX {
                self.baseline = Some((self.limit, rps, bps));
                self.limit = (self.limit + self.limit.div_ceil(2)).min(MAX);
            }
        }
        self.since = now;
        self.requests = 0;
        self.bytes = 0;
        self.saturated = false;
    }
    fn throttle(&mut self, now: Instant, delay: Duration) {
        if now >= self.resume {
            self.limit = (self.limit / 2).max(1);
        }
        self.resume = self.resume.max(now + delay);
        self.since = self.resume;
        self.baseline = None;
        self.hold = 2;
        self.probe_lower = false;
        self.requests = 0;
        self.bytes = 0;
        self.saturated = false;
    }
}

impl Limit {
    pub fn new() -> Self {
        Self::with_initial(24)
    }
    pub fn with_initial(initial: usize) -> Self {
        Self {
            state: Mutex::new(State {
                limit: initial.clamp(1, MAX),
                ..State::new(Instant::now())
            }),
            changed: Condvar::new(),
        }
    }
    pub fn enter_transfer(&self, stop: impl Fn() -> bool) -> Option<TransferPermit<'_>> {
        self.enter_with_total(&TOTAL, stop)
    }

    fn enter_with_total<'a>(
        &'a self,
        total: &'a Limit,
        stop: impl Fn() -> bool,
    ) -> Option<TransferPermit<'a>> {
        // A throttled direction must not reserve space from the other one.
        let direction = self.enter(&stop)?;
        let combined = total.enter(stop)?;
        Some(TransferPermit {
            direction,
            _combined: combined,
        })
    }

    fn enter(&self, stop: impl Fn() -> bool) -> Option<Permit<'_>> {
        let mut s = self.state.lock().unwrap();
        loop {
            if stop() {
                return None;
            }
            if Instant::now() >= s.resume && s.active < s.limit {
                s.active += 1;
                s.saturated |= s.active == s.limit;
                return Some(Permit(self));
            }
            if s.active >= s.limit {
                s.saturated = true;
            }
            s = self
                .changed
                .wait_timeout(s, Duration::from_millis(100))
                .unwrap()
                .0;
        }
    }
}
pub struct TransferPermit<'a> {
    direction: Permit<'a>,
    _combined: Permit<'a>,
}

impl TransferPermit<'_> {
    pub fn success(&self, bytes: u64) {
        self.direction.success(bytes);
    }

    pub fn throttle(&self, delay: Duration) {
        self.direction.throttle(delay);
    }
}

pub struct Permit<'a>(&'a Limit);
impl Permit<'_> {
    pub fn success(&self, bytes: u64) {
        self.0.state.lock().unwrap().record(bytes, Instant::now());
    }
    pub fn throttle(&self, delay: Duration) {
        self.0.state.lock().unwrap().throttle(Instant::now(), delay);
    }
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().active -= 1;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_tasks_share_ceiling_and_cancel_without_leaking_slots() {
        let total = Limit::with_initial(2);
        let uploads = Limit::new();
        let downloads = Limit::new();
        let up = uploads.enter_with_total(&total, || false).unwrap();
        let down = downloads.enter_with_total(&total, || false).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let stop = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            let waiter = scope.spawn(|| {
                downloads
                    .enter_with_total(&total, || {
                        let _ = tx.send(());
                        stop.load(std::sync::atomic::Ordering::Acquire)
                    })
                    .is_none()
            });
            // One check at each gate, followed by a check after waiting at the ceiling.
            for _ in 0..3 {
                rx.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            stop.store(true, std::sync::atomic::Ordering::Release);
            assert!(waiter.join().unwrap());
        });
        assert_eq!(downloads.state.lock().unwrap().active, 1);
        assert_eq!(total.state.lock().unwrap().active, 2);
        drop((up, down));
        assert_eq!(total.state.lock().unwrap().active, 0);
    }

    #[test]
    fn download_starts_lower_and_probes_fewer_requests_at_the_ceiling() {
        let l = Limit::with_initial(12);
        assert_eq!(l.state.lock().unwrap().limit, 12);
        let mut now = Instant::now();
        let mut s = State::new(now);
        s.limit = MAX;
        for (ms, target) in [(500, 36), (1000, 48)] {
            s.saturated = true;
            for _ in 0..8 {
                now += Duration::from_millis(ms);
                s.record(1000, now);
            }
            assert_eq!(s.limit, target);
        }
    }
    #[test]
    fn probes_and_rolls_back_on_plateau() {
        let mut now = Instant::now();
        let mut s = State::new(now);
        for expected in [36, 24] {
            s.saturated = true;
            for _ in 0..8 {
                now += Duration::from_millis(500);
                s.record(1000, now);
            }
            assert_eq!(s.limit, expected);
        }
    }
    #[test]
    fn raises_limit_on_fast_link_but_not_without_demand() {
        let mut now = Instant::now();
        let mut s = State::new(now);
        for (pressure, ms, count, expected) in
            [(false, 500, 8, 24), (true, 500, 8, 36), (true, 250, 16, 48)]
        {
            s.saturated = pressure;
            for _ in 0..count {
                now += Duration::from_millis(ms);
                s.record(100000, now);
            }
            assert_eq!(s.limit, expected);
        }
    }
    #[test]
    fn throttled_siblings_reduce_once_and_wait_can_be_cancelled() {
        let l = Limit::new();
        let p = l.enter(|| false).unwrap();
        p.throttle(Duration::from_secs(5));
        p.throttle(Duration::from_secs(5));
        assert_eq!(l.state.lock().unwrap().limit, 12);
        drop(p);
        assert!(l.enter(|| true).is_none());
    }
}
