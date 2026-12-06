mod config;

use esp_idf_svc::sys;

fn main() -> anyhow::Result<()> {
    sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    log::info!("recorder-app boot");
    config::log_redacted(&config::SETTINGS);
    // The codec bindings are linked in; the board crate uses them.
    log::info!("esp_codec_dev_open at {:p}", sys::codec::esp_codec_dev_open as *const ());
    Ok(())
}
