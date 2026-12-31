//! Persistent counters: NVS on device, memory in tests.

use std::collections::HashMap;

pub const KEY_BOOT: &str = "boot";
pub const KEY_MUTED: &str = "muted";
pub const KEY_DROPPED_MS: &str = "dropped_ms";

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StoreError(pub String);

pub trait Store {
    fn get_u64(&self, key: &str) -> Option<u64>;
    fn set_u64(&mut self, key: &str, v: u64) -> Result<(), StoreError>;
}

#[derive(Debug, Default)]
pub struct MemStore(pub HashMap<String, u64>);

impl Store for MemStore {
    fn get_u64(&self, key: &str) -> Option<u64> {
        self.0.get(key).copied()
    }
    fn set_u64(&mut self, key: &str, v: u64) -> Result<(), StoreError> {
        self.0.insert(key.to_owned(), v);
        Ok(())
    }
}

/// Reads `KEY_BOOT` (0 if absent), stores it plus one and returns the new
/// value, saturating at `u32::MAX`. A failed write is returned: the boot
/// number would repeat next time, so the caller should surface it.
pub fn next_boot(store: &mut dyn Store) -> Result<u32, StoreError> {
    let current = u32::try_from(store.get_u64(KEY_BOOT).unwrap_or(0)).unwrap_or(u32::MAX);
    let next = current.saturating_add(1);
    store.set_u64(KEY_BOOT, u64::from(next))?;
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_boot_starts_at_one_and_increments() {
        let mut s = MemStore::default();
        assert_eq!(next_boot(&mut s).unwrap(), 1);
        assert_eq!(next_boot(&mut s).unwrap(), 2);
        assert_eq!(s.get_u64(KEY_BOOT), Some(2));
    }

    #[test]
    fn next_boot_saturates_instead_of_overflowing() {
        let mut s = MemStore::default();
        s.set_u64(KEY_BOOT, u64::from(u32::MAX)).unwrap();
        assert_eq!(next_boot(&mut s).unwrap(), u32::MAX);
        s.set_u64(KEY_BOOT, u64::MAX).unwrap();
        assert_eq!(next_boot(&mut s).unwrap(), u32::MAX);
    }

    /// A store whose writes always fail, like a worn or full NVS.
    struct FailingStore;

    impl Store for FailingStore {
        fn get_u64(&self, _key: &str) -> Option<u64> {
            Some(4)
        }
        fn set_u64(&mut self, _key: &str, _v: u64) -> Result<(), StoreError> {
            Err(StoreError("nvs full".into()))
        }
    }

    #[test]
    fn next_boot_reports_a_failed_write() {
        let err = next_boot(&mut FailingStore).unwrap_err();
        assert_eq!(err.to_string(), "nvs full");
    }

    #[test]
    fn config_defaults_match_spec() {
        let c = crate::config::Config::default();
        assert_eq!(c.flush_interval_ms, 600_000);
        assert_eq!(c.talk_max_samples, 480_000);
        assert_eq!(c.talk_connect_grace_ms, 5_000);
        assert_eq!(c.talk_min_ms, 500);
        assert_eq!(c.language, None);
    }
}
