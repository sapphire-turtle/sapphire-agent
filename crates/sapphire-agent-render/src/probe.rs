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
        adapter.get_downlevel_capabilities().flags,
        allow_software,
    )
}

fn accept(
    name: &str,
    software: bool,
    able: wgpu::DownlevelFlags,
    allow_software: bool,
) -> Result<String, String> {
    if software && !allow_software {
        return Err(format!("no GPU to draw with: only {name}, on the CPU"));
    }
    // Every view's image is seen in two formats, and the puppet's shader reads
    // buffers. OpenGL lacks the first, and wgpu would stop the process.
    if !able.contains(wgpu::DownlevelFlags::VIEW_FORMATS | wgpu::DownlevelFlags::FRAGMENT_STORAGE) {
        return Err(format!(
            "no GPU to draw with: {name} has no Vulkan, Direct3D 12 or Metal driver"
        ));
    }
    Ok(name.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use wgpu::DownlevelFlags;

    const ALL: DownlevelFlags = DownlevelFlags::all();

    #[test]
    fn software_counts_as_none_unless_allowed() {
        assert_eq!(accept("Radeon", false, ALL, false), Ok("Radeon".into()));
        assert_eq!(accept("llvmpipe", true, ALL, true), Ok("llvmpipe".into()));
        assert!(
            accept("llvmpipe", true, ALL, false)
                .unwrap_err()
                .contains("llvmpipe")
        );
    }

    /// wgpu offers OpenGL where there is nothing better.
    #[test]
    fn an_opengl_adapter_is_not_enough() {
        for lacking in [
            DownlevelFlags::VIEW_FORMATS,
            DownlevelFlags::FRAGMENT_STORAGE,
        ] {
            let reason = accept("virgl", false, ALL - lacking, false).unwrap_err();
            assert!(reason.contains("virgl"), "{reason}");
        }
    }
}
