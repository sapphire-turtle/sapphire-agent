//! Is there a GPU to draw with? Asked before bevy, which panics without one.

/// The name of the adapter bevy will draw with, or why there is none. A
/// software renderer counts as none unless `allow_software`.
pub fn adapter(allow_software: bool) -> Result<String, String> {
    let instance = wgpu::Instance::default();
    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        // What bevy asks for.
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))
    .map_err(|e| format!("no GPU to draw with: {e}"))?;
    let info = adapter.get_info();
    accept(
        &info.name,
        info.device_type == wgpu::DeviceType::Cpu,
        allow_software,
    )
}

fn accept(name: &str, software: bool, allow_software: bool) -> Result<String, String> {
    if software && !allow_software {
        return Err(format!("no GPU to draw with: only {name}, on the CPU"));
    }
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn software_counts_as_none_unless_allowed() {
        assert_eq!(accept("Radeon", false, false), Ok("Radeon".into()));
        assert_eq!(accept("llvmpipe", true, true), Ok("llvmpipe".into()));
        assert!(
            accept("llvmpipe", true, false)
                .unwrap_err()
                .contains("llvmpipe")
        );
    }
}
