//! Build-time settings from `cfg.toml` (see `cfg.toml.example`), passed in by
//! `build.rs`.

pub struct Settings {
    pub wifi_ssid: &'static str,
    pub wifi_psk: &'static str,
    pub server_url: &'static str,
    pub token: &'static str,
    pub device_label: &'static str,
    language: &'static str,
}

pub const SETTINGS: Settings = Settings {
    wifi_ssid: env!("RECORDER_CFG_WIFI_SSID"),
    wifi_psk: env!("RECORDER_CFG_WIFI_PSK"),
    server_url: env!("RECORDER_CFG_SERVER_URL"),
    token: env!("RECORDER_CFG_TOKEN"),
    device_label: env!("RECORDER_CFG_DEVICE_LABEL"),
    language: env!("RECORDER_CFG_LANGUAGE"),
};

impl Settings {
    /// `language` as the optional hint `recorder_core` expects.
    pub fn language(&self) -> Option<&'static str> {
        (!self.language.is_empty()).then_some(self.language)
    }
}

/// Logs the settings with the secrets left out.
pub fn log_redacted(s: &Settings) {
    log::info!(
        "settings: wifi_ssid={:?} wifi_psk={} server_url={:?} token={} device_label={:?} language={:?}",
        s.wifi_ssid,
        if s.wifi_psk.is_empty() { "<empty>" } else { "<set>" },
        s.server_url,
        if s.token.is_empty() { "<empty>" } else { "<set>" },
        s.device_label,
        s.language(),
    );
}
