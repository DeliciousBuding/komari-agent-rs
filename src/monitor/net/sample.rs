//! One bounded per-interface baseline drives both speed and monthly accounting.
use crate::arena::{MAX_NETWORKS, SmallVec};
use std::time::{Duration, Instant, SystemTime};

const REBOUND_ACTIVE_SAMPLES: u8 = 30;
const SLEEP_SKEW: Duration = Duration::from_secs(15);
const ABSENT_RETENTION: Duration = Duration::from_secs(24 * 60 * 60);

#[cfg(windows)]
type InterfaceId = u64;
#[cfg(not(windows))]
type InterfaceId = [u8; 16];

#[derive(Default)]
pub struct NetInfo {
    name_buf: [u8; 16],
    #[cfg(windows)]
    pub luid: u64,
    pub total_up: u64,
    pub total_down: u64,
    pub up: u64,
    pub down: u64,
    pub delta_up: u64,
    pub delta_down: u64,
}

impl NetInfo {
    pub(super) fn new(name: &str, #[cfg(windows)] luid: u64, tx: u64, rx: u64) -> Self {
        let mut name_buf = [0; 16];
        let mut n = name.len().min(15);
        while !name.is_char_boundary(n) {
            n -= 1;
        }
        name_buf[..n].copy_from_slice(&name.as_bytes()[..n]);
        Self {
            name_buf,
            #[cfg(windows)]
            luid,
            total_up: tx,
            total_down: rx,
            ..Self::default()
        }
    }

    #[allow(dead_code)]
    pub fn name(&self) -> &str {
        std::str::from_utf8(&self.name_buf)
            .unwrap()
            .trim_end_matches('\0')
    }

    #[cfg(windows)]
    fn key(&self) -> InterfaceId {
        // Long Windows aliases may truncate to identical display names.
        self.luid
    }

    #[cfg(not(windows))]
    fn key(&self) -> InterfaceId {
        self.name_buf
    }
}

#[derive(Clone, Copy, Default)]
struct Counter {
    last: u64,
    high: u64,
    active: u8,
}

impl Counter {
    // Return (billable bytes, bytes/sec). A rebound spans an unknown interval:
    // count only the excess over the old high for billing, never as a rate.
    fn sample(&mut self, now: u64, secs: f64) -> (u64, u64) {
        let last = std::mem::replace(&mut self.last, now);
        if now < last {
            self.high = self.high.max(last);
            self.active = 0;
            return (0, 0);
        }
        let delta = now - last;
        if self.high != 0 {
            if now >= self.high {
                return (now - std::mem::take(&mut self.high), 0);
            }
            // Flat samples while suspended do not age out the high-water mark.
            if delta > 0 {
                self.active += 1;
                if self.active == REBOUND_ACTIVE_SAMPLES {
                    self.high = 0;
                }
            }
        }
        let rate = if secs >= 0.001 {
            (delta as f64 / secs) as u64
        } else {
            0
        };
        (delta, rate)
    }
}

#[derive(Clone, Copy)]
struct Baseline {
    id: InterfaceId,
    tx: Counter,
    rx: Counter,
    seen: Instant,
    present: bool,
}

pub struct PrevNetSnapshot {
    interfaces: SmallVec<Baseline, MAX_NETWORKS>,
    at: Option<(Instant, SystemTime)>,
}

impl PrevNetSnapshot {
    pub fn new() -> Self {
        Self {
            interfaces: SmallVec::new(),
            at: None,
        }
    }

    pub(super) fn update(&mut self, rows: &mut [NetInfo], now: Instant, wall: SystemTime) {
        let mut next = SmallVec::<Baseline, MAX_NETWORKS>::new();
        let secs = self.at.map_or(0.0, |(then, prev_wall)| {
            let elapsed = now.saturating_duration_since(then);
            // Some platforms pause the monotonic clock during system sleep.
            let wall_elapsed = wall.duration_since(prev_wall).unwrap_or_default();
            if wall_elapsed.saturating_sub(elapsed) > SLEEP_SKEW {
                0.0
            } else {
                elapsed.as_secs_f64()
            }
        });
        for row in rows {
            let prior = self.interfaces.iter().find(|s| {
                s.id == row.key()
                    && (s.present || now.saturating_duration_since(s.seen) <= ABSENT_RETENTION)
            });
            let mut state = prior.copied().unwrap_or(Baseline {
                id: row.key(),
                tx: Counter {
                    last: row.total_up,
                    ..Counter::default()
                },
                rx: Counter {
                    last: row.total_down,
                    ..Counter::default()
                },
                seen: now,
                present: false,
            });
            let interval = if state.present { secs } else { 0.0 };
            (row.delta_up, row.up) = state.tx.sample(row.total_up, interval);
            (row.delta_down, row.down) = state.rx.sample(row.total_down, interval);
            state.present = true;
            state.seen = now;
            let _ = next.push(state);
        }

        // Active rows always win. Keep recent missing adapters only in spare
        // slots: a driver can disappear, return at zero, then restore its total.
        for old in self.interfaces.iter() {
            if next.len() == MAX_NETWORKS {
                break;
            }
            if now.saturating_duration_since(old.seen) <= ABSENT_RETENTION
                && !next.iter().any(|s| s.id == old.id)
            {
                let _ = next.push(Baseline {
                    present: false,
                    ..*old
                });
            }
        }
        self.interfaces = next;
        self.at = Some((now, wall));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nic(id: u8, tx: u64, rx: u64) -> NetInfo {
        NetInfo::new(
            &format!("eth{id}"),
            #[cfg(windows)]
            u64::from(id),
            tx,
            rx,
        )
    }

    struct Samples {
        prev: PrevNetSnapshot,
        start: Instant,
    }

    impl Samples {
        fn new() -> Self {
            Self {
                prev: PrevNetSnapshot::new(),
                start: Instant::now(),
            }
        }

        // Return rates separately from bytes payable for the interval.
        fn tick(&mut self, t: u64, rows: &mut [NetInfo]) -> (u64, u64, u64, u64) {
            self.at(t, t, rows)
        }

        fn at(&mut self, t: u64, wall: u64, rows: &mut [NetInfo]) -> (u64, u64, u64, u64) {
            let now = self.start + Duration::from_secs(t);
            let wall = SystemTime::UNIX_EPOCH + Duration::from_secs(wall);
            self.prev.update(rows, now, wall);
            rows.iter().fold((0, 0, 0, 0), |(up, down, tx, rx), n| {
                (up + n.up, down + n.down, tx + n.delta_up, rx + n.delta_down)
            })
        }
    }

    #[test]
    fn rebound_preserves_only_excess_and_leaves_the_other_direction_alone() {
        let mut s = Samples::new();
        let high = 228_470_000_000;
        assert_eq!(s.tick(0, &mut [nic(1, 0, high)]), (0, 0, 0, 0));
        assert_eq!(s.tick(2, &mut [nic(1, 200, high + 60)]), (100, 30, 200, 60));
        for t in 3..50 {
            assert_eq!(s.tick(t, &mut [nic(1, 100 * t, 0)]), (100, 0, 100, 0));
        }
        let mut back = [nic(1, 5000, high + 80)];
        assert_eq!(s.tick(50, &mut back), (100, 0, 100, 20));
        assert_eq!(back[0].total_down, high + 80);
        assert_eq!(
            s.tick(52, &mut [nic(1, 5100, high + 140)]),
            (50, 30, 100, 60)
        );
    }

    #[test]
    fn active_samples_expire_a_real_reset_but_repeated_dips_keep_the_high() {
        let mut counter = Counter {
            last: 1000,
            ..Counter::default()
        };
        assert_eq!(counter.sample(10, 1.0), (0, 0));
        assert_eq!(counter.sample(20, 1.0), (10, 10));
        assert_eq!(counter.sample(5, 1.0), (0, 0));
        assert_eq!(counter.sample(1003, 1.0), (3, 0));
        assert_eq!(counter.sample(0, 1.0), (0, 0));
        for i in 1..=30 {
            assert_eq!(counter.sample(i, 1.0), (1, 1));
        }
        assert_eq!(counter.sample(1100, 1.0), (1070, 1070));
    }

    #[test]
    fn interface_removal_addition_reset_and_reordering_are_independent() {
        let mut s = Samples::new();
        s.tick(0, &mut [nic(1, 1000, 2000), nic(2, 500, 600)]);
        assert_eq!(
            s.tick(1, &mut [nic(1, 1250, 2300), nic(3, 9999, 8888)]),
            (250, 300, 250, 300)
        );
        assert_eq!(
            s.tick(2, &mut [nic(2, 0, 0), nic(1, 100, 50)]),
            (0, 0, 0, 0)
        );
        assert_eq!(
            s.tick(3, &mut [nic(1, 101, 52), nic(2, 520, 610)]),
            (1, 2, 21, 12)
        );
        assert_eq!(
            s.tick(4, &mut [nic(2, 530, 620), nic(1, 104, 55)]),
            (13, 13, 13, 13)
        );
    }

    #[test]
    fn sleep_suppresses_rates_not_bytes_or_the_next_normal_tick() {
        let mut s = Samples::new();
        s.at(1, 1, &mut [nic(1, 10, 200)]);
        assert_eq!(s.at(3, 3603, &mut [nic(1, 110, 0)]), (0, 0, 100, 0));
        assert_eq!(s.at(4, 3604, &mut [nic(1, 120, 220)]), (10, 0, 10, 20));
        assert_eq!(s.at(5, 3605, &mut [nic(1, 125, 250)]), (5, 30, 5, 30));
        assert_eq!(s.at(6, 3621, &mut [nic(1, 130, 280)]), (5, 30, 5, 30));
        assert_eq!(s.at(7, 3619, &mut [nic(1, 135, 310)]), (5, 30, 5, 30));
    }

    #[test]
    fn current_adapters_win_capacity_and_stale_baselines_expire() {
        let mut s = Samples::new();
        s.tick(0, &mut [nic(255, 400, 500)]);
        let mut rows: [NetInfo; MAX_NETWORKS] = std::array::from_fn(|i| nic(i as u8, 10, 20));
        s.tick(1, &mut rows);
        assert_eq!(s.prev.interfaces.len(), MAX_NETWORKS);
        assert_eq!(s.tick(2, &mut [nic(255, 500, 700)]), (0, 0, 0, 0));
        s.tick(3, &mut []);
        s.tick(86_403, &mut []);
        assert!(s.prev.interfaces.is_empty());
        assert_eq!(s.tick(86_404, &mut [nic(255, 800, 900)]), (0, 0, 0, 0));
    }
}
