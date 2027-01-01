//! How the client picks a graphics backend.

use eframe::egui_wgpu::{WgpuConfiguration, WgpuSetup, WgpuSetupCreateNew};
use eframe::wgpu;

/// The renderer configuration for the main window.
///
/// The `WGPU_*` environment variables still override these choices, e.g.
/// `WGPU_BACKEND=dx12`.
pub fn wgpu_configuration() -> WgpuConfiguration {
    let mut setup = WgpuSetupCreateNew::without_display_handle();

    // wgpu compiles compute pipelines at startup to check indirect draws.
    // The client makes none, and some old drivers lose the device there.
    let flags = &mut setup.instance_descriptor.flags;
    flags.remove(wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL);
    *flags = flags.with_env();

    #[cfg(windows)]
    {
        setup.native_adapter_selector = Some(std::sync::Arc::new(select_adapter));
    }

    WgpuConfiguration {
        wgpu_setup: WgpuSetup::CreateNew(setup),
        ..Default::default()
    }
}

/// Picks the best adapter that can draw to the window.
#[cfg(windows)]
fn select_adapter(
    adapters: &[wgpu::Adapter],
    surface: Option<&wgpu::Surface<'_>>,
) -> Result<wgpu::Adapter, String> {
    adapters
        .iter()
        .filter(|a| surface.is_none_or(|s| a.is_surface_supported(s)))
        .min_by_key(|a| {
            let info = a.get_info();
            rank(info.backend, info.device_type)
        })
        .cloned()
        .ok_or_else(|| "no graphics adapter can draw to the window".to_string())
}

/// Sort key for an adapter, lowest first. Real GPUs come before software
/// renderers, then Vulkan, OpenGL and DirectX 12 in that order: GPUs too old
/// for Vulkan often have DirectX 12 drivers that fail at startup, while their
/// OpenGL drivers work.
#[cfg(any(windows, test))]
fn rank(backend: wgpu::Backend, device_type: wgpu::DeviceType) -> (bool, u8, u8) {
    let backend = match backend {
        wgpu::Backend::Vulkan => 0,
        wgpu::Backend::Gl => 1,
        _ => 2,
    };
    let device = match device_type {
        wgpu::DeviceType::DiscreteGpu => 0,
        wgpu::DeviceType::IntegratedGpu => 1,
        _ => 2,
    };
    (device_type == wgpu::DeviceType::Cpu, backend, device)
}

#[cfg(test)]
mod tests {
    use super::rank;
    use eframe::wgpu::{Backend, DeviceType};

    #[test]
    fn prefers_vulkan_then_opengl_then_dx12() {
        let gpu = DeviceType::DiscreteGpu;
        assert!(rank(Backend::Vulkan, gpu) < rank(Backend::Gl, gpu));
        // OpenGL drivers do not always report what kind of GPU they run on.
        assert!(rank(Backend::Gl, DeviceType::Other) < rank(Backend::Dx12, gpu));
    }

    #[test]
    fn software_renderers_come_last() {
        assert!(
            rank(Backend::Dx12, DeviceType::IntegratedGpu) < rank(Backend::Vulkan, DeviceType::Cpu)
        );
    }

    #[test]
    fn prefers_the_discrete_gpu() {
        assert!(
            rank(Backend::Vulkan, DeviceType::DiscreteGpu)
                < rank(Backend::Vulkan, DeviceType::IntegratedGpu)
        );
    }
}
