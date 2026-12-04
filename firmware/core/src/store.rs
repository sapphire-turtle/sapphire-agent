//! Persistent counters: NVS on device, memory in tests.

use std::collections::HashMap;

pub const KEY_BOOT: &str = "boot";
pub const KEY_MUTED: &str = "muted";
pub const KEY_DROPPED_MS: &str = "dropped_ms";

pub trait Store {
    fn get_u64(&self, key: &str) -> Option<u64>;
    fn set_u64(&mut self, key: &str, v: u64);
}

#[derive(Debug, Default)]
pub struct MemStore(pub HashMap<String, u64>);

impl Store for MemStore {
    fn get_u64(&self, key: &str) -> Option<u64> {
        self.0.get(key).copied()
    }
    fn set_u64(&mut self, key: &str, v: u64) {
        self.0.insert(key.to_owned(), v);
    }
}

/// Reads `KEY_BOOT` (0 if absent), stores it plus one and returns the new value.
pub fn next_boot(store: &mut dyn Store) -> u32 {
    let next = store.get_u64(KEY_BOOT).unwrap_or(0) as u32 + 1;
    store.set_u64(KEY_BOOT, u64::from(next));
    next
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_boot_starts_at_one_and_increments() {
        let mut s = MemStore::default();
        assert_eq!(next_boot(&mut s), 1);
        assert_eq!(next_boot(&mut s), 2);
        assert_eq!(s.get_u64(KEY_BOOT), Some(2));
    }

    #[test]
    fn config_defaults_match_spec() {
        let c = crate::config::Config::default();
        assert_eq!(c.flush_interval_ms, 600_000);
        assert_eq!(c.talk_max_samples, 480_000);
        assert_eq!(c.talk_connect_grace_ms, 5_000);
        assert_eq!(c.language, None);
    }
}
