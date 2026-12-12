//! Native collector replay through the production sums, ledger and JSON writer.
use super::*;
#[cfg(target_os = "linux")]
use net::linux::ReplaySnapshot;
#[cfg(windows)]
use net::windows::ReplaySnapshot;
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const TX: u64 = 1_000_000_000;
const RX: u64 = 2_000_000_000;
const JAN_END: u64 = 1_769_903_993; // 2026-01-31 23:59:53 UTC

struct LedgerDir(PathBuf);

impl LedgerDir {
    fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static ID: AtomicUsize = AtomicUsize::new(0);
        let n = ID.fetch_add(1, Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("komari-net-replay-{}-{n}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn file(&self) -> PathBuf {
        self.0.join("traffic.json")
    }
}

impl Drop for LedgerDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn encoded(network: &NetReport, buf: &mut [u8]) -> usize {
    let mut json = JsonBuf::new(buf);
    json.begin_obj().unwrap();
    network.write(&mut json).unwrap();
    json.end_obj().unwrap();
    json.finish().len()
}

fn wire(network: &NetReport) -> [u64; 4] {
    let mut buf = [0; 256];
    let len = encoded(network, &mut buf);
    let net = crate::json::object_field(&buf[..len], "network").unwrap();
    ["up", "down", "totalUp", "totalDown"].map(|field| {
        let value = crate::json::object_field(net, field).unwrap();
        std::str::from_utf8(value).unwrap().parse().unwrap()
    })
}

fn replay(
    snapshot: &ReplaySnapshot,
    mon: &mut Monitor,
    cfg: &Config,
    now: Instant,
    wall: SystemTime,
) -> NetReport {
    let rows = snapshot.collect(cfg, &mut mon.prev_net, now, wall);
    report_network(mon, rows.as_slice(), cfg, || wall)
}

#[test]
fn reported_network_replay() {
    let dir = LedgerDir::new();
    let path = dir.file();
    let mut ledger = netstatic::NetStatic::new(path.to_str().unwrap());
    ledger.month = "2026-01".into();
    ledger.update(5_000, 6_000); // prior samples already persisted this month
    let mut monthly = Monitor::new();
    monthly.netstatic = Some(ledger);
    let mut raw = Monitor::new();
    let monthly_cfg = Config {
        month_rotate: 1,
        ..Config::default()
    };
    let raw_cfg = Config::default();
    let start = Instant::now();
    // Fixture counters (adapter id, TX, RX), expected rates, monthly totals.
    // On the boundary tick the existing UTC rollover resets both totals to 0;
    // no claim about exact attribution of bytes on either side of midnight.
    type Tick = (&'static str, &'static [(u8, u64, u64)], [u64; 2], [u64; 2]);
    let samples: &[Tick] = &[
        (
            "seed",
            &[(1, TX, RX), (2, 1_000, 2_000)],
            [0, 0],
            [5_000, 6_000],
        ),
        (
            "normal, reordered",
            &[(2, 1_030, 2_060), (1, TX + 100, RX + 200)],
            [130, 260],
            [5_130, 6_260],
        ),
        (
            "one direction resets",
            &[(1, 0, RX + 400), (2, 1_060, 2_120)],
            [30, 260],
            [5_160, 6_520],
        ),
        (
            "one disappears",
            &[(2, 1_090, 2_180)],
            [30, 60],
            [5_190, 6_580],
        ),
        (
            "reappears below high-water",
            &[(1, 0, RX + 500), (2, 1_120, 2_240)],
            [30, 60],
            [5_220, 6_740],
        ),
        (
            "restores accumulated counters",
            &[(1, TX + 150, RX + 600), (2, 1_150, 2_300)],
            [30, 160],
            [5_300, 6_900],
        ),
        (
            "normal after restoration",
            &[(1, TX + 170, RX + 640), (2, 1_180, 2_360)],
            [50, 100],
            [5_350, 7_000],
        ),
        (
            "rollover",
            &[(1, TX + 190, RX + 680), (2, 1_210, 2_420)],
            [50, 100],
            [0, 0],
        ),
        (
            "new month",
            &[(1, TX + 210, RX + 720), (2, 1_240, 2_480)],
            [50, 100],
            [50, 100],
        ),
        ("all absent", &[], [0, 0], [50, 100]),
        (
            "all reappear",
            &[(1, TX + 250, RX + 800), (2, 1_300, 2_600)],
            [0, 0],
            [150, 300],
        ),
        (
            "normal again",
            &[(1, TX + 270, RX + 840), (2, 1_330, 2_660)],
            [50, 100],
            [200, 400],
        ),
    ];
    let mut differences = Vec::new();
    for (i, &(name, counters, [up, down], [tx, rx])) in samples.iter().enumerate() {
        let step = Duration::from_secs(i as u64);
        let now = start + step;
        let wall = UNIX_EPOCH + Duration::from_secs(JAN_END) + step;
        let snapshot = ReplaySnapshot::new(counters);
        let raw = wire(&replay(&snapshot, &mut raw, &raw_cfg, now, wall));
        let monthly_report = wire(&replay(&snapshot, &mut monthly, &monthly_cfg, now, wall));
        persist_network(&mut monthly);
        let loaded = netstatic::NetStatic::load(path.to_str().unwrap()).unwrap();
        assert_eq!(
            loaded.month,
            if i < 7 { "2026-01" } else { "2026-02" },
            "{name}"
        );
        assert_eq!(
            [loaded.tx_bytes, loaded.rx_bytes],
            monthly_report[2..],
            "{name}: disk vs wire"
        );
        let raw_expected = [
            up,
            down,
            counters.iter().map(|c| c.1).sum(),
            counters.iter().map(|c| c.2).sum(),
        ];
        let month_expected = [up, down, tx, rx];
        println!("{i:02} {name}: raw={raw:?} month={monthly_report:?}");
        if raw != raw_expected || monthly_report != month_expected {
            differences.push((name, raw, raw_expected, monthly_report, month_expected));
        }
    }
    assert!(
        differences.is_empty(),
        "raw/expected, month/expected: {differences:?}"
    );
}

#[test]
fn month_clock_rewind_does_not_erase_ledger() {
    let dir = LedgerDir::new();
    let path = dir.file();
    let path = path.to_str().unwrap();
    let mut ledger = netstatic::NetStatic::new(path);
    ledger.month = "2026-01".into();
    ledger.update(100, 200);
    let mut monitor = Monitor::new();
    monitor.netstatic = Some(ledger);
    let cfg = Config {
        month_rotate: 1,
        ..Config::default()
    };
    let start = Instant::now();
    let wall = UNIX_EPOCH + Duration::from_secs(JAN_END + 6);
    let ticks = [
        (0, 1_000, 2_000, "2026-01", [0, 0, 100, 200]),
        (1, 1_030, 2_040, "2026-02", [30, 40, 0, 0]),
        (2, 1_050, 2_065, "2026-02", [20, 25, 20, 25]),
        (0, 1_057, 2_076, "2026-02", [7, 11, 27, 36]),
        (3, 1_062, 2_091, "2026-02", [5, 15, 32, 51]),
    ];
    let mut differences = Vec::new();
    for (i, (seconds, tx, rx, month, expected)) in ticks.into_iter().enumerate() {
        let snapshot = ReplaySnapshot::new(&[(1, tx, rx)]);
        let now = start + Duration::from_secs(i as u64);
        let report = wire(&replay(
            &snapshot,
            &mut monitor,
            &cfg,
            now,
            wall + Duration::from_secs(seconds),
        ));
        persist_network(&mut monitor);
        let saved = netstatic::NetStatic::load(path).unwrap();
        assert_eq!([saved.tx_bytes, saved.rx_bytes], report[2..], "tick {i}");
        if saved.month != month || report != expected {
            differences.push((i, saved.month, report, month, expected));
        }
    }
    assert!(
        differences.is_empty(),
        "month and wire report: {differences:?}"
    );
}

const RESTART_RECOVERY: &str = "KOMARI_NETSTATIC_TEST_RECOVERY_SECS";

#[test]
fn month_ledger_survives_restart_before_wall_clock_recovers() {
    let dir = LedgerDir::new();
    let path = dir.0.join("komari-netstatic.json");
    let mut ledger = netstatic::NetStatic::new(path.to_str().unwrap());
    let cfg = Config {
        month_rotate: 1,
        ..Config::default()
    };
    // Put the saved month ahead of the real clock without changing host time.
    let recovery = SystemTime::now() + Duration::from_secs(35 * 86_400);
    ledger.maybe_reset_at(&cfg, recovery);
    ledger.update(27, 36);
    ledger.save().unwrap();

    // Restart through the real startup entry point with a private temp dir.
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "monitor::net_replay::month_ledger_restart_child",
            "--ignored",
            "--nocapture",
        ])
        .env("TMPDIR", &dir.0)
        .env("TMP", &dir.0)
        .env("TEMP", &dir.0)
        .env(
            RESTART_RECOVERY,
            recovery
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs()
                .to_string(),
        )
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    assert_eq!(
        std::fs::read_to_string(path).unwrap(),
        format!(
            r#"{{"month":"{}","tx_bytes":32,"rx_bytes":51}}"#,
            ledger.month
        )
    );
}

#[test]
#[ignore = "only the restart replay subprocess has an isolated ledger"]
fn month_ledger_restart_child() {
    let Ok(seconds) = std::env::var(RESTART_RECOVERY) else {
        return;
    };
    let dir = PathBuf::from(std::env::var_os("TMPDIR").unwrap());
    assert!(
        dir.file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("komari-net-replay-")
    );
    assert_eq!(
        std::env::temp_dir().canonicalize().unwrap(),
        dir.canonicalize().unwrap(),
        "refuse to use a non-fixture ledger"
    );
    let seeded =
        netstatic::NetStatic::load(dir.join("komari-netstatic.json").to_str().unwrap()).unwrap();
    assert_eq!([seeded.tx_bytes, seeded.rx_bytes], [27, 36]);
    let recovery = UNIX_EPOCH + Duration::from_secs(seconds.parse().unwrap());
    let cfg = Config {
        month_rotate: 1,
        ..Config::default()
    };
    let mut monitor = Monitor::new_with_config(&cfg);
    let ledger = monitor.netstatic.as_ref().unwrap();
    let startup = [ledger.tx_bytes, ledger.rx_bytes];

    let start = Instant::now();
    let step = Duration::from_secs(1);
    let initial = wire(&replay(
        &ReplaySnapshot::new(&[(1, 10, 20)]),
        &mut monitor,
        &cfg,
        start,
        recovery,
    ));
    let later = wire(&replay(
        &ReplaySnapshot::new(&[(1, 15, 35)]),
        &mut monitor,
        &cfg,
        start + step,
        recovery + step,
    ));
    persist_network(&mut monitor);
    assert_eq!(
        (startup, initial, later),
        ([27, 36], [0, 0, 27, 36], [5, 15, 32, 51])
    );
}

#[test]
#[ignore = "same-host synthetic network replay benchmark; no OS traffic or disk I/O"]
fn network_replay_benchmark() {
    use std::hint::black_box;
    const TICKS: u64 = 512;
    const TRIALS: usize = 11;
    let start = Instant::now();
    let wall = UNIX_EPOCH + Duration::from_secs(JAN_END - 86_400);
    for count in [1, 4, 16] {
        let snapshots = (0..=TICKS)
            .map(|t| {
                let counters: Vec<_> = (1..=count)
                    .map(|i| {
                        (
                            i,
                            TX + u64::from(i) * (t + 1),
                            RX + 2 * u64::from(i) * (t + 1),
                        )
                    })
                    .collect();
                ReplaySnapshot::new(&counters)
            })
            .collect::<Vec<_>>();
        for month_rotate in [0, 1] {
            let config = Config {
                month_rotate,
                ..Config::default()
            };
            let mut times = [0u128; TRIALS];
            for (trial, time) in std::iter::once(None)
                .chain(times.iter_mut().map(Some))
                .enumerate()
            {
                let mut monitor = Monitor::new();
                if month_rotate != 0 {
                    let mut ledger = netstatic::NetStatic::new("unused");
                    ledger.month = "2026-01".into();
                    monitor.netstatic = Some(ledger);
                }
                let base = start + Duration::from_secs(trial as u64 * (TICKS + 1));
                let mut buf = [0; 256];
                let before = Instant::now();
                for (i, snapshot) in snapshots.iter().enumerate() {
                    let step = Duration::from_secs(i as u64);
                    let report = replay(
                        black_box(snapshot),
                        &mut monitor,
                        &config,
                        base + step,
                        wall + step,
                    );
                    let written = encoded(&report, &mut buf);
                    black_box(&buf[..written]);
                }
                if let Some(time) = time {
                    *time = before.elapsed().as_nanos() / u128::from(TICKS + 1);
                }
            }
            times.sort_unstable();
            println!(
                "network_replay nics={count} month={month_rotate} median_ns={} p90_ns={}",
                times[5], times[9]
            );
        }
    }
}
