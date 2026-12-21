//! `recorder_core::store::Store` over the default NVS partition.

use esp_idf_svc::nvs::{EspDefaultNvsPartition, EspNvs, NvsDefault};
use recorder_core::store::{Store, StoreError};

const NAMESPACE: &str = "recorder";

pub struct NvsStore(EspNvs<NvsDefault>);

impl NvsStore {
    pub fn new(partition: EspDefaultNvsPartition) -> anyhow::Result<Self> {
        Ok(Self(EspNvs::new(partition, NAMESPACE, true)?))
    }
}

impl Store for NvsStore {
    fn get_u64(&self, key: &str) -> Option<u64> {
        match self.0.get_u64(key) {
            Ok(v) => v,
            Err(e) => {
                log::warn!("nvs read {key}: {e}");
                None
            }
        }
    }

    fn set_u64(&mut self, key: &str, v: u64) -> Result<(), StoreError> {
        self.0
            .set_u64(key, v)
            .map_err(|e| StoreError(format!("nvs write {key}: {e}")))
    }
}
