//! Drains the spool to the server's `POST /audio/ingest`, oldest-first.
//!
//! The HTTP transport is a trait so the policy here is host-testable; the
//! esp-idf implementation lives in the firmware crate.

use crate::clock::{StartedAt, WallClock};
use crate::config::{Config, SAMPLE_RATE};
use crate::spool::Spool;
use std::path::Path;

const BACKOFF_MIN_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 300_000;

/// Query parameters of one ingest request.
pub struct IngestRequest<'a> {
    pub segment: &'a str,
    pub started_at_ms: i64,
    pub live: bool,
}

impl IngestRequest<'_> {
    /// `segment=<id>&started_at=<ms>&rate=16000&live=<0|1>`
    pub fn query(&self) -> String {
        format!(
            "segment={}&started_at={}&rate={SAMPLE_RATE}&live={}",
            self.segment,
            self.started_at_ms,
            u8::from(self.live)
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransportError {
    Connect,
    Timeout,
    Io(String),
}

pub trait IngestTransport {
    /// POST {base}/audio/ingest?{query}, Content-Type audio/wav, Bearer auth,
    /// body = the file. Returns the HTTP status.
    fn post_ingest(&mut self, req: &IngestRequest, wav: &Path) -> Result<u16, TransportError>;
}

#[derive(Debug, PartialEq, Eq)]
pub enum PassOutcome {
    Drained,
    Backoff,
    AuthFailed,
    NotSynced,
}

pub fn run_pass(
    spool: &mut Spool,
    t: &mut dyn IngestTransport,
    clock: &WallClock,
    now_boot_ms: u64,
    live_window_ms: i64,
    log: &mut dyn FnMut(&str),
) -> PassOutcome {
    loop {
        let Some(entry) = spool.oldest() else {
            return PassOutcome::Drained;
        };
        let (id, path, started_at, duration_ms) = (
            entry.id.clone(),
            entry.path.clone(),
            entry.started_at,
            entry.duration_ms,
        );
        let Some((started_at_ms, exact)) = clock.resolve(started_at, now_boot_ms) else {
            return PassOutcome::NotSynced;
        };
        if !exact {
            log(&format!(
                "segment {id}: start time is a best estimate from an earlier boot"
            ));
        }
        // Live only with a real start time, measured from the segment's end so
        // a long segment uploaded as soon as it closes still counts.
        let ended_at_ms = started_at_ms.saturating_add(duration_ms as i64);
        let live = exact
            && clock
                .now_wall(now_boot_ms)
                .is_some_and(|now| now - ended_at_ms < live_window_ms);
        let req = IngestRequest {
            segment: &id,
            started_at_ms,
            live,
        };
        let moved = match t.post_ingest(&req, &path) {
            Ok(200) => spool.remove(&id),
            Ok(status @ (400 | 415)) => {
                log(&format!("segment {id}: rejected by server (HTTP {status})"));
                spool.reject(&id)
            }
            Ok(401 | 403) => return PassOutcome::AuthFailed,
            Ok(_) | Err(_) => return PassOutcome::Backoff,
        };
        if let Err(e) = moved {
            log(&format!("segment {id}: spool update failed: {e}"));
            return PassOutcome::Backoff;
        }
    }
}

/// Retry delay: 1 s, doubling per failure, capped at 300 s.
pub struct Backoff {
    next_ms: u64,
}

impl Backoff {
    pub fn new() -> Self {
        Backoff {
            next_ms: BACKOFF_MIN_MS,
        }
    }

    pub fn next_delay_ms(&mut self) -> u64 {
        let d = self.next_ms;
        self.next_ms = (d * 2).min(BACKOFF_MAX_MS);
        d
    }

    pub fn reset(&mut self) {
        self.next_ms = BACKOFF_MIN_MS;
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// Age of the oldest queued segment, as far as the clock can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OldestAge {
    Empty,
    /// Queued, but its age cannot be measured (clock unsynced, older boot).
    Unknown,
    Known(u64),
}

pub fn oldest_age(spool: &Spool, clock: &WallClock, now_boot_ms: u64) -> OldestAge {
    let Some(entry) = spool.oldest() else {
        return OldestAge::Empty;
    };
    match entry.started_at {
        StartedAt::Boot { boot, boot_ms } if boot == clock.boot() => {
            OldestAge::Known(now_boot_ms.saturating_sub(boot_ms))
        }
        StartedAt::Wall(ms) => match clock.now_wall(now_boot_ms) {
            Some(now) => OldestAge::Known(u64::try_from(now - ms).unwrap_or(0)),
            None => OldestAge::Unknown,
        },
        StartedAt::Boot { .. } => OldestAge::Unknown,
    }
}

/// Whether to bring the radio up and upload now. An unknown age is due at
/// once: bringing the radio up is also what syncs the clock.
pub fn flush_due(age: OldestAge, spool_bytes: u64, radio_up: bool, cfg: &Config) -> bool {
    match age {
        OldestAge::Empty => false,
        OldestAge::Unknown => true,
        OldestAge::Known(a) => {
            a >= cfg.flush_interval_ms || spool_bytes > cfg.flush_bytes || radio_up
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[derive(Debug, PartialEq, Eq, Clone)]
    struct Sent {
        segment: String,
        started_at_ms: i64,
        live: bool,
    }

    struct Fake {
        script: VecDeque<Result<u16, TransportError>>,
        sent: Vec<Sent>,
        paths: Vec<PathBuf>,
    }

    impl Fake {
        fn new(script: Vec<Result<u16, TransportError>>) -> Self {
            Fake {
                script: script.into(),
                sent: Vec::new(),
                paths: Vec::new(),
            }
        }
    }

    impl IngestTransport for Fake {
        fn post_ingest(&mut self, req: &IngestRequest, wav: &Path) -> Result<u16, TransportError> {
            assert!(wav.exists(), "file must exist at send time");
            self.sent.push(Sent {
                segment: req.segment.to_owned(),
                started_at_ms: req.started_at_ms,
                live: req.live,
            });
            self.paths.push(wav.to_owned());
            self.script.pop_front().expect("unscripted request")
        }
    }

    const T0: i64 = 1_800_000_000_000;

    fn synced_clock() -> WallClock {
        let mut c = WallClock::new(1);
        assert!(c.sync(10_000, T0));
        c
    }

    fn spool_with(starts: &[StartedAt]) -> (TempDir, Spool) {
        let dir = TempDir::new().unwrap();
        let mut spool = Spool::open(dir.path(), 1 << 20, 1, 0xa).unwrap();
        for s in starts {
            spool.write(*s, &[100i16; 1600]).unwrap();
        }
        (dir, spool)
    }

    fn wall_starts(n: usize) -> Vec<StartedAt> {
        (0..n as i64)
            .map(|i| StartedAt::Wall(T0 - 600_000 + i))
            .collect()
    }

    fn pass(spool: &mut Spool, t: &mut Fake, clock: &WallClock) -> PassOutcome {
        run_pass(spool, t, clock, 10_000, 5_000, &mut |_| {})
    }

    #[test]
    fn query_string_is_exact() {
        let req = IngestRequest {
            segment: "00000001-0000000a-00000002",
            started_at_ms: 1_800_000_000_000,
            live: false,
        };
        assert_eq!(
            req.query(),
            "segment=00000001-0000000a-00000002&started_at=1800000000000&rate=16000&live=0"
        );
        let live = IngestRequest { live: true, ..req };
        assert!(live.query().ends_with("&live=1"));
    }

    #[test]
    fn drains_oldest_first_and_deletes_on_200() {
        let (_d, mut spool) = spool_with(&wall_starts(3));
        let ids: Vec<String> = {
            let mut v = Vec::new();
            for i in 0..3u32 {
                v.push(format!("00000001-0000000a-{i:08x}"));
            }
            v
        };
        let mut t = Fake::new(vec![Ok(200), Ok(200), Ok(200)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Drained
        );
        let got: Vec<&str> = t.sent.iter().map(|s| s.segment.as_str()).collect();
        assert_eq!(got, ids.iter().map(String::as_str).collect::<Vec<_>>());
        assert_eq!(t.sent[0].started_at_ms, T0 - 600_000);
        assert!(spool.is_empty());
        assert!(t.paths.iter().all(|p| !p.exists()));
    }

    #[test]
    fn pass_stops_on_connect_failure_and_keeps_file() {
        let (_d, mut spool) = spool_with(&wall_starts(2));
        let mut t = Fake::new(vec![Ok(200), Err(TransportError::Connect)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Backoff
        );
        assert_eq!(t.sent.len(), 2);
        assert_eq!(spool.len(), 1);
        assert!(t.paths[1].exists());
    }

    #[test]
    fn bad_request_rejects_and_continues() {
        let (_d, mut spool) = spool_with(&wall_starts(2));
        let mut t = Fake::new(vec![Ok(400), Ok(200)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Drained
        );
        assert_eq!(t.sent.len(), 2);
        assert!(spool.is_empty());
        assert!(!t.paths[0].exists() && !t.paths[1].exists());
        let rejected = _d.path().join("rejected");
        assert_eq!(std::fs::read_dir(rejected).unwrap().count(), 1);
    }

    #[test]
    fn unsupported_media_type_also_rejects() {
        let (_d, mut spool) = spool_with(&wall_starts(1));
        let mut t = Fake::new(vec![Ok(415)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Drained
        );
        assert!(spool.is_empty());
        assert_eq!(
            std::fs::read_dir(_d.path().join("rejected"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn auth_failure_stops_and_keeps_spool() {
        for status in [401, 403] {
            let (_d, mut spool) = spool_with(&wall_starts(2));
            let mut t = Fake::new(vec![Ok(status)]);
            assert_eq!(
                pass(&mut spool, &mut t, &synced_clock()),
                PassOutcome::AuthFailed
            );
            assert_eq!(spool.len(), 2);
            assert_eq!(t.sent.len(), 1);
        }
    }

    #[test]
    fn too_many_requests_backs_off() {
        let (_d, mut spool) = spool_with(&wall_starts(2));
        let mut t = Fake::new(vec![Ok(429)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Backoff
        );
        assert_eq!(spool.len(), 2);
    }

    #[test]
    fn live_flag_only_within_window() {
        // now_boot_ms 10_000 == T0 on the wall clock; window 5_000.
        let (_d, mut spool) =
            spool_with(&[StartedAt::Wall(T0 - 6_000), StartedAt::Wall(T0 - 1_000)]);
        let mut t = Fake::new(vec![Ok(200), Ok(200)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Drained
        );
        assert!(!t.sent[0].live);
        assert!(t.sent[1].live);
    }

    #[test]
    fn older_boot_estimate_is_never_live() {
        // resolve() returns now_wall for an older boot: not a real start time.
        let (_d, mut spool) = spool_with(&[StartedAt::Boot {
            boot: 0,
            boot_ms: 500,
        }]);
        let mut clock = WallClock::new(1);
        assert!(clock.sync(10_000, T0));
        let mut t = Fake::new(vec![Ok(200)]);
        assert_eq!(pass(&mut spool, &mut t, &clock), PassOutcome::Drained);
        assert_eq!(t.sent[0].started_at_ms, T0);
        assert!(!t.sent[0].live);
    }

    #[test]
    fn live_window_is_measured_from_segment_end() {
        // An 8 s segment (longer than the 5 s window) that ended just now.
        let dir = TempDir::new().unwrap();
        let mut spool = Spool::open(dir.path(), 1 << 20, 1, 0xa).unwrap();
        spool
            .write(StartedAt::Wall(T0 - 8_000), &vec![100i16; 8 * 16_000])
            .unwrap();
        let mut t = Fake::new(vec![Ok(200)]);
        assert_eq!(
            pass(&mut spool, &mut t, &synced_clock()),
            PassOutcome::Drained
        );
        assert!(t.sent[0].live);
    }

    #[test]
    fn unsynced_boot_relative_waits() {
        let clock = WallClock::new(1);
        let (_d, mut spool) = spool_with(&[clock.stamp(1_000)]);
        assert!(matches!(clock.stamp(1_000), StartedAt::Boot { .. }));
        let mut t = Fake::new(vec![]);
        assert_eq!(pass(&mut spool, &mut t, &clock), PassOutcome::NotSynced);
        assert!(t.sent.is_empty());
        assert_eq!(spool.len(), 1);
    }

    #[test]
    fn older_boot_estimate_is_logged_with_segment_id() {
        // Segment from boot 1, clock now in boot 2 and synced: best estimate.
        let (_d, mut spool) = spool_with(&[StartedAt::Boot {
            boot: 1,
            boot_ms: 500,
        }]);
        let mut clock = WallClock::new(2);
        assert!(clock.sync(10_000, T0));
        let mut t = Fake::new(vec![Ok(200)]);
        let mut logs: Vec<String> = Vec::new();
        let out = run_pass(&mut spool, &mut t, &clock, 10_000, 5_000, &mut |m| {
            logs.push(m.to_owned())
        });
        assert_eq!(out, PassOutcome::Drained);
        assert_eq!(t.sent.len(), 1);
        assert!(
            logs.iter()
                .any(|m| m.contains("00000001-0000000a-00000000")),
            "{logs:?}"
        );
    }

    #[test]
    fn backoff_doubles_to_cap() {
        let mut b = Backoff::new();
        let got: Vec<u64> = (0..11).map(|_| b.next_delay_ms()).collect();
        assert_eq!(
            got,
            vec![
                1_000, 2_000, 4_000, 8_000, 16_000, 32_000, 64_000, 128_000, 256_000, 300_000,
                300_000
            ]
        );
        b.reset();
        assert_eq!(b.next_delay_ms(), 1_000);
    }

    #[test]
    fn flush_due_rules() {
        let cfg = Config::default();
        use OldestAge::*;
        assert!(flush_due(Known(600_000), 0, false, &cfg));
        assert!(!flush_due(Known(599_999), 0, false, &cfg));
        assert!(!flush_due(Known(0), 4 << 20, false, &cfg));
        assert!(flush_due(Known(0), (4 << 20) + 1, false, &cfg));
        assert!(flush_due(Known(0), 10, true, &cfg));
        assert!(!flush_due(Empty, 10_000_000, true, &cfg));
        // Unknown age (clock unsynced) must still bring the radio up, or
        // SNTP never runs and the spool never drains.
        assert!(flush_due(Unknown, 10, false, &cfg));
    }

    #[test]
    fn oldest_age_empty_spool() {
        let (_d, spool) = spool_with(&[]);
        assert_eq!(
            oldest_age(&spool, &WallClock::new(1), 5_000),
            OldestAge::Empty
        );
    }

    #[test]
    fn oldest_age_current_boot_is_known_even_unsynced() {
        let clock = WallClock::new(1);
        let (_d, spool) = spool_with(&[clock.stamp(1_000)]);
        assert_eq!(oldest_age(&spool, &clock, 4_000), OldestAge::Known(3_000));
    }

    #[test]
    fn oldest_age_wall_with_synced_clock() {
        let (_d, spool) = spool_with(&[StartedAt::Wall(T0 - 7_000)]);
        assert_eq!(
            oldest_age(&spool, &synced_clock(), 10_000),
            OldestAge::Known(7_000)
        );
        // A wall stamp in the future (clock stepped back) saturates at 0.
        let (_d, spool) = spool_with(&[StartedAt::Wall(T0 + 7_000)]);
        assert_eq!(
            oldest_age(&spool, &synced_clock(), 10_000),
            OldestAge::Known(0)
        );
    }

    #[test]
    fn unsynced_after_reboot_is_unknown_and_due() {
        // Boot-relative segment from boot 1; now boot 2 with no clock yet.
        let (_d, spool) = spool_with(&[StartedAt::Boot {
            boot: 1,
            boot_ms: 500,
        }]);
        let clock = WallClock::new(2);
        let age = oldest_age(&spool, &clock, 100);
        assert_eq!(age, OldestAge::Unknown);
        assert!(flush_due(age, spool.bytes(), false, &Config::default()));
        // A wall stamp with the clock unsynced is unknown too.
        let (_d, spool) = spool_with(&[StartedAt::Wall(T0)]);
        assert_eq!(oldest_age(&spool, &clock, 100), OldestAge::Unknown);
    }
}
