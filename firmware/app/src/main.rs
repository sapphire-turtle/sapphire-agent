mod config;
mod http;
mod net;
mod nvs_store;

use std::time::{Duration, Instant};

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys;
use recorder_core::upload::{IngestRequest, IngestTransport};

use config::SETTINGS;

fn main() -> anyhow::Result<()> {
    sys::link_patches();
    esp_idf_svc::log::EspLogger::initialize_default();

    log::info!("recorder-app boot");
    config::log_redacted(&SETTINGS);

    if let Err(e) = smoke() {
        log::error!("smoke failed: {e:?}");
    }
    Ok(())
}

/// Temporary bring-up path for Task 11: NVS, Wi-Fi, SNTP, /audio/hello and
/// one /audio/ingest upload. Replaced by the full wiring in Task 13.
fn smoke() -> anyhow::Result<()> {
    let peripherals = Peripherals::take()?;
    let sysloop = EspSystemEventLoop::take()?;
    let nvs_part = EspDefaultNvsPartition::take()?;

    let mut store = nvs_store::NvsStore::new(nvs_part.clone())?;
    let boot = recorder_core::store::next_boot(&mut store)?;
    log::info!("smoke: boot counter {boot}");

    let mut net = net::Net::new(
        peripherals.modem,
        sysloop,
        nvs_part,
        SETTINGS.wifi_ssid,
        SETTINGS.wifi_psk,
    )?;
    let started = Instant::now();
    anyhow::ensure!(net.up(20_000), "wifi did not come up");
    log::info!("smoke: wifi up in {} ms", started.elapsed().as_millis());

    let deadline = Instant::now() + Duration::from_secs(15);
    while net.sntp_unix_ms().is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(200));
    }
    let now_ms = net.sntp_unix_ms();
    log::info!("smoke: sntp unix ms {now_ms:?}");

    let ep = http::Endpoint::new(SETTINGS.server_url, SETTINGS.token);
    let device_id = http::hello(&ep)?;
    log::info!("smoke: device_id {device_id}");

    let (wav, tone) = write_test_wav()?;
    let segment = format!("smoke-{boot}");
    let req = IngestRequest {
        segment: &segment,
        started_at_ms: now_ms.unwrap_or(0),
        live: false,
    };
    let status = http::HttpIngest::new(ep.clone()).post_ingest(&req, &wav);
    log::info!("smoke: ingest {segment} -> {status:?}");

    let body = recorder_core::talk::TalkBody::new(
        &device_id,
        SETTINGS.device_label,
        SETTINGS.language(),
        &tone,
    );
    let mut audio_samples = 0usize;
    http::talk(&ep, body, &mut |ev| match ev {
        recorder_core::talk::TalkEvent::Audio(pcm) => audio_samples += pcm.len(),
        other => log::info!("smoke: talk {other:?}"),
    });
    log::info!("smoke: talk reply audio {audio_samples} samples");

    net.down();
    log::info!("smoke: done");
    Ok(())
}

/// Mounts the `spool` flash partition at /flash and writes one second of a
/// 440 Hz tone there. Returns the path and the samples.
fn write_test_wav() -> anyhow::Result<(std::path::PathBuf, Vec<i16>)> {
    let mount = sys::esp_vfs_fat_mount_config_t {
        format_if_mount_failed: true,
        max_files: 4,
        allocation_unit_size: 4096,
        ..Default::default()
    };
    let mut wl: sys::wl_handle_t = 0;
    // SAFETY: NUL-terminated literals; esp-idf copies the config.
    sys::esp!(unsafe {
        sys::esp_vfs_fat_spiflash_mount_rw_wl(c"/flash".as_ptr(), c"spool".as_ptr(), &mount, &mut wl)
    })?;
    let samples: Vec<i16> = (0..16_000)
        .map(|i| {
            let t = i as f32 / 16_000.0;
            (f32::sin(2.0 * std::f32::consts::PI * 440.0 * t) * 8_000.0) as i16
        })
        .collect();
    let mut bytes = recorder_core::wav::header(samples.len() as u32).to_vec();
    for s in &samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    let path = std::path::PathBuf::from("/flash/smoke.wav");
    std::fs::write(&path, bytes)?;
    Ok((path, samples))
}
