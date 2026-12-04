//! Wall clock for segment `started_at`, with a boot-relative fallback.

/// Earliest unix time (ms) accepted as valid: 2025-01-01T00:00:00Z.
const MIN_VALID_UNIX_MS: i64 = 1_735_689_600_000;

/// When a segment started: wall time if known when recorded, else boot-relative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartedAt {
    Wall(i64),
    Boot { boot: u32, boot_ms: u64 },
}

/// Maps boot-relative milliseconds to unix milliseconds once synced.
pub struct WallClock {
    boot: u32,
    offset_ms: Option<i64>, // wall = boot_ms + offset
}

impl WallClock {
    pub fn new(boot: u32) -> Self {
        Self {
            boot,
            offset_ms: None,
        }
    }

    /// The boot this clock belongs to.
    pub fn boot(&self) -> u32 {
        self.boot
    }

    pub fn is_synced(&self) -> bool {
        self.offset_ms.is_some()
    }

    /// From SNTP or a valid RTC. Returns false (clock unchanged) if `unix_ms` is
    /// below the 2025-01-01 floor.
    pub fn sync(&mut self, now_boot_ms: u64, unix_ms: i64) -> bool {
        if unix_ms < MIN_VALID_UNIX_MS {
            return false;
        }
        self.offset_ms = Some(unix_ms - now_boot_ms as i64);
        true
    }

    pub fn now_wall(&self, now_boot_ms: u64) -> Option<i64> {
        self.offset_ms.map(|o| now_boot_ms as i64 + o)
    }

    pub fn stamp(&self, boot_ms: u64) -> StartedAt {
        match self.offset_ms {
            Some(o) => StartedAt::Wall(boot_ms as i64 + o),
            None => StartedAt::Boot {
                boot: self.boot,
                boot_ms,
            },
        }
    }

    /// Resolve for upload to `(unix_ms, exact)`. Boot-relative from this boot is
    /// exact; from an older boot it is `now_wall` and `false`. `None` if the
    /// stamp is boot-relative and the clock is not synced.
    pub fn resolve(&self, at: StartedAt, now_boot_ms: u64) -> Option<(i64, bool)> {
        match at {
            StartedAt::Wall(ms) => Some((ms, true)),
            StartedAt::Boot { boot, boot_ms } => {
                let o = self.offset_ms?;
                if boot == self.boot {
                    Some((boot_ms as i64 + o, true))
                } else {
                    Some((now_boot_ms as i64 + o, false))
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsynced_stamps_boot_relative() {
        let c = WallClock::new(3);
        assert!(!c.is_synced());
        assert_eq!(
            c.stamp(1000),
            StartedAt::Boot {
                boot: 3,
                boot_ms: 1000
            }
        );
        assert_eq!(c.now_wall(1000), None);
    }

    #[test]
    fn rtc_before_2025_is_rejected() {
        let mut c = WallClock::new(1);
        assert!(!c.sync(5000, 1_600_000_000_000));
        assert!(!c.is_synced());
        c.sync(5000, 1_800_000_000_000);
        assert!(!c.sync(6000, 1_600_000_000_000));
        assert_eq!(c.now_wall(5000), Some(1_800_000_000_000));
    }

    #[test]
    fn resolve_same_boot_is_exact() {
        let mut c = WallClock::new(1);
        let at = c.stamp(1000);
        assert!(c.sync(5000, 1_800_000_000_000));
        assert_eq!(c.resolve(at, 5000), Some((1_799_999_996_000, true)));
        assert_eq!(c.stamp(5000), StartedAt::Wall(1_800_000_000_000));
    }

    #[test]
    fn resolve_older_boot_uses_now_and_flags() {
        let mut c = WallClock::new(2);
        c.sync(5000, 1_800_000_000_000);
        let old = StartedAt::Boot {
            boot: 1,
            boot_ms: 1000,
        };
        assert_eq!(c.resolve(old, 7000), Some((1_800_000_002_000, false)));
        assert_eq!(c.now_wall(7000), Some(1_800_000_002_000));
    }

    #[test]
    fn wall_passes_through() {
        let mut c = WallClock::new(1);
        let at = StartedAt::Wall(1_800_000_000_123);
        assert_eq!(c.resolve(at, 10), Some((1_800_000_000_123, true)));
        c.sync(5000, 1_800_000_000_000);
        assert_eq!(c.resolve(at, 10), Some((1_800_000_000_123, true)));
    }

    #[test]
    fn unsynced_boot_stamp_does_not_resolve() {
        let c = WallClock::new(1);
        assert_eq!(c.resolve(c.stamp(10), 20), None);
    }

    #[test]
    fn resync_overwrites_offset() {
        let mut c = WallClock::new(1);
        c.sync(1000, 1_800_000_000_000);
        c.sync(2000, 1_800_000_005_000);
        assert_eq!(c.now_wall(2000), Some(1_800_000_005_000));
        assert_eq!(c.stamp(3000), StartedAt::Wall(1_800_000_006_000));
    }
}
