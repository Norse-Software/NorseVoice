//! The GPU backend of this build (phase T4, research 06 §4.4 and §5.2; D17.28, D17.32).
//!
//! * **Vulkan** is the GPU path: one build runs on NVIDIA (the proprietary driver or NVK), AMD
//!   (RADV) and Intel (ANV). It comes with the `vulkan` feature (whisper-rs `vulkan`), which
//!   needs the Vulkan headers and `glslc` to build and the Vulkan loader (`libvulkan.so.1`) to
//!   run. Without the feature the build is CPU only and [`vulkan_devices`] is empty.
//! * **CUDA** is never built in (research 06 §5.2: our packages carry no NVIDIA code). Someone
//!   who has the CUDA toolkit can build their own worker with whisper-rs `cuda`; see
//!   `docs/mcp.md` (Processing, GPU).
//!
//! ggml throws a C++ exception when the Vulkan loader finds no driver, and an exception that
//! leaves ggml stops the process. [`vulkan_devices`] is therefore meant for a **probe in a child
//! process** (`norse-voice-enhance --probe`): a driver that crashes takes only the probe with it.
//! Once that probe has found a device, loading a model on it in the worker is safe.

/// The GPU backend compiled into this build (`vulkan`), or `cpu`.
pub const GPU_BACKEND: &str = if cfg!(feature = "vulkan") {
    "vulkan"
} else {
    "cpu"
};

/// This build has a GPU backend.
pub const HAS_GPU_BACKEND: bool = cfg!(feature = "vulkan");

/// One GPU as ggml's Vulkan backend sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    /// The device index (pass it as [`crate::TranscribeOptions::gpu_device`]).
    pub index: u32,
    /// The driver's name ("NVIDIA GeForce RTX 5080").
    pub name: String,
    /// Device-local memory in bytes.
    pub vram_total: u64,
    /// Free device-local memory in bytes (the driver's memory budget; the total where the
    /// driver has no budget extension).
    pub vram_free: u64,
}

/// The Vulkan devices ggml can use, discrete ones first. Empty in a build without the `vulkan`
/// feature. Call it in a child process first (see the module docs).
pub fn vulkan_devices() -> Vec<DeviceInfo> {
    imp::devices()
}

#[cfg(feature = "vulkan")]
mod imp {
    use super::DeviceInfo;

    pub(super) fn devices() -> Vec<DeviceInfo> {
        // Keep ggml from writing to stderr (our stdout is a pipe or the socket).
        whisper_rs::install_logging_hooks();
        whisper_rs::vulkan::list_devices()
            .into_iter()
            .map(|d| DeviceInfo {
                index: u32::try_from(d.id).unwrap_or(0),
                name: d.name.trim().to_owned(),
                vram_total: d.vram.total as u64,
                vram_free: d.vram.free as u64,
            })
            .collect()
    }
}

#[cfg(not(feature = "vulkan"))]
mod imp {
    use super::DeviceInfo;

    pub(super) fn devices() -> Vec<DeviceInfo> {
        Vec::new()
    }
}
