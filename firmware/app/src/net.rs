//! Wi-Fi station and SNTP. The radio is up only while a batch upload or a
//! talk turn needs it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sntp::{EspSntp, SntpConf};
use esp_idf_svc::sys;
use esp_idf_svc::wifi::{AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi};

pub struct Net {
    wifi: BlockingWifi<EspWifi<'static>>,
    sntp: Option<EspSntp<'static>>,
    synced: Arc<AtomicBool>,
}

impl Net {
    pub fn new(
        modem: Modem<'static>,
        sysloop: EspSystemEventLoop,
        nvs: EspDefaultNvsPartition,
        ssid: &str,
        psk: &str,
    ) -> anyhow::Result<Self> {
        let wifi = EspWifi::new(modem, sysloop.clone(), Some(nvs))?;
        let mut wifi = BlockingWifi::wrap(wifi, sysloop)?;
        wifi.set_configuration(&Configuration::Client(ClientConfiguration {
            ssid: ssid
                .try_into()
                .map_err(|_| anyhow::anyhow!("wifi_ssid is longer than 32 bytes"))?,
            password: psk
                .try_into()
                .map_err(|_| anyhow::anyhow!("wifi_psk is longer than 64 bytes"))?,
            auth_method: if psk.is_empty() {
                AuthMethod::None
            } else {
                AuthMethod::WPA2Personal
            },
            ..Default::default()
        }))?;
        Ok(Self {
            wifi,
            sntp: None,
            synced: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Connects, waits up to `timeout_ms` for an address, and starts SNTP.
    /// A missing hotspot is normal: returns `false` and leaves the radio off.
    pub fn up(&mut self, timeout_ms: u32) -> bool {
        if self.is_up() {
            return true;
        }
        match self.try_up(timeout_ms) {
            Ok(()) => true,
            Err(e) => {
                log::info!("wifi up failed: {e}");
                self.down();
                false
            }
        }
    }

    fn try_up(&mut self, timeout_ms: u32) -> anyhow::Result<()> {
        if !self.wifi.is_started()? {
            self.wifi.start()?;
        }
        self.wifi.connect()?;
        let wifi = &self.wifi;
        wifi.ip_wait_while(
            || wifi.is_up().map(|up| !up),
            Some(Duration::from_millis(u64::from(timeout_ms))),
        )?;
        // SAFETY: plain esp-idf call on a started station.
        sys::esp!(unsafe { sys::esp_wifi_set_ps(sys::wifi_ps_type_t_WIFI_PS_MIN_MODEM) })?;
        let synced = self.synced.clone();
        self.sntp = Some(EspSntp::new_with_callback(&SntpConf::default(), move |_| {
            synced.store(true, Ordering::Release);
        })?);
        log::info!("wifi up: {:?}", self.wifi.wifi().sta_netif().get_ip_info()?.ip);
        Ok(())
    }

    pub fn down(&mut self) {
        self.sntp = None;
        if self.wifi.is_connected().unwrap_or(false) {
            let _ = self.wifi.disconnect();
        }
        if self.wifi.is_started().unwrap_or(false) {
            let _ = self.wifi.stop();
        }
    }

    pub fn is_up(&self) -> bool {
        self.wifi.is_up().unwrap_or(false)
    }

    /// Wall time, once SNTP has set the system clock in this boot.
    pub fn sntp_unix_ms(&self) -> Option<i64> {
        if !self.synced.load(Ordering::Acquire) {
            return None;
        }
        let d = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
        i64::try_from(d.as_millis()).ok()
    }
}
