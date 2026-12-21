//! The GPU in the worker (phase T4, research 06 §4.4, §6.3 and §6.4; D17.28, D17.32).
//!
//! * **The worker probes, never the service.** When the worker starts with `--backend auto` (or
//!   `vulkan`) it runs itself once more as `norse-voice-enhance --probe` in a child process,
//!   before its sandbox is in force. The child lists the Vulkan devices through ggml (the same
//!   code that runs the models; no Vulkan bindings of our own) and prints one line of JSON
//!   ([`GpuProbe`]). ggml stops the process when the Vulkan loader finds no working driver, and a
//!   broken driver can crash; in the child that costs only the probe, and the worker goes on with
//!   the CPU. With `--backend cpu` nothing is probed and no GPU driver is touched.
//! * **What jobs may use the GPU:** transcriptions (whisper.cpp). Enhance stays on the CPU:
//!   DeepFilterNet3 runs on tract, which has no GPU backend, and it already runs 55–250 times
//!   faster than real time on the CPU (research 06 §3.3).
//! * **The budget** ([`nv_models::speech::gpu_budget_mb`]): a job may use at most
//!   `min(free − 1 GB, 60 % of free)` of the GPU memory that is free *when the job starts* (read
//!   again then, so a game started since the probe is seen). A model that does not fit is not
//!   loaded at all: the job runs on the CPU, or, when the CPU is not allowed (a recording runs),
//!   it is refused with [`FailKind::GpuMemory`](nv_ipc::worker::FailKind::GpuMemory) and a
//!   sentence that says why. It never runs out of memory part-way by our choice.
//! * **Fallback:** a GPU that fails to load the model or fails during the run is replaced by the
//!   CPU for that job (the job says so in `done.gpu_fallback`, which the service counts against
//!   RustGuard `gpu.compute`).
//! * **Nothing leaves the machine:** the probe and the jobs open only the local GPU device nodes
//!   ([`device_paths`]); the sandbox still forbids every TCP connection.

use nv_ipc::worker::{BackendChoice, GpuDevice, GpuProbe, device_label};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// How long the probe child may take (creating a Vulkan instance can take a second or two on a
/// cold driver).
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(20);

/// The longest probe line read from the child.
const PROBE_MAX: u64 = 64 * 1024;

/// What the worker knows about the GPU, and how it loads models on it.
#[derive(Clone, Debug)]
pub struct Gpu {
    /// What the probe found.
    pub probe: GpuProbe,
    /// The GPU device nodes the sandbox opens for GPU jobs (`/dev/dri`, `/dev/nvidia*`); empty
    /// when there is no GPU.
    pub device_paths: Vec<PathBuf>,
    /// A made-up GPU (tests): no driver is touched, the free memory at job time is the probe's.
    pub fake: Option<FakeGpu>,
}

/// How a made-up GPU behaves (tests).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FakeGpu {
    /// Loading a model on it fails (a driver error): the job falls back to the CPU.
    pub fail_init: bool,
}

impl Gpu {
    /// No GPU, and why.
    pub fn cpu(note: impl Into<String>) -> Gpu {
        Gpu {
            probe: GpuProbe::cpu(note),
            device_paths: Vec::new(),
            fake: None,
        }
    }

    /// A made-up GPU for tests: `probe` as given.
    pub fn fake(probe: GpuProbe, fake: FakeGpu) -> Gpu {
        Gpu {
            probe,
            device_paths: Vec::new(),
            fake: Some(fake),
        }
    }

    /// The real probe for `choice`: runs `exe --probe` in a child process (see the module docs).
    pub fn probe(choice: BackendChoice, exe: &Path) -> Gpu {
        if choice == BackendChoice::Cpu {
            return Gpu::cpu(
                "the service asked for the CPU only (Use GPU is Off, or the GPU was switched off)",
            );
        }
        if !nv_speech::gpu::HAS_GPU_BACKEND {
            return Gpu::cpu(NO_BACKEND);
        }
        let probe = run_probe_child(exe, PROBE_TIMEOUT);
        let device_paths = if probe.has_gpu() {
            device_paths()
        } else {
            Vec::new()
        };
        Gpu {
            probe,
            device_paths,
            fake: None,
        }
    }

    /// A GPU job can run here.
    pub fn has_gpu(&self) -> bool {
        self.probe.has_gpu()
    }

    /// The device a GPU job uses, for people ("GPU (Vulkan, NVIDIA GeForce RTX 5080)").
    pub fn label(&self) -> Option<String> {
        self.probe
            .best_device()
            .map(|d| device_label(&d.backend, Some(&d.name), 0))
    }

    /// Free memory on device `index` now, in MB: read again for a real GPU (the probe has shown
    /// that the driver works), the probe's number for a made-up one.
    pub(crate) fn free_now_mb(&self, index: u32) -> Option<u64> {
        if self.fake.is_none() {
            let now = nv_speech::gpu::vulkan_devices()
                .into_iter()
                .find(|d| d.index == index)
                .map(|d| d.vram_free / MB);
            if now.is_some() {
                return now;
            }
        }
        self.probe
            .devices
            .iter()
            .find(|d| d.index == index)
            .map(|d| d.vram_free_mb.unwrap_or(d.vram_total_mb))
    }
}

const MB: u64 = 1024 * 1024;

const NO_BACKEND: &str = "this build of norse-voice-enhance has no GPU backend (it was built \
                          without Vulkan)";

/// The probe itself, for `norse-voice-enhance --probe` (in the child process).
pub fn probe_here() -> GpuProbe {
    if !nv_speech::gpu::HAS_GPU_BACKEND {
        return GpuProbe::cpu(NO_BACKEND);
    }
    let devices: Vec<GpuDevice> = nv_speech::gpu::vulkan_devices()
        .into_iter()
        .map(|d| GpuDevice {
            index: d.index,
            backend: nv_speech::gpu::GPU_BACKEND.into(),
            name: d.name,
            vram_total_mb: d.vram_total / MB,
            vram_free_mb: Some(d.vram_free / MB),
        })
        .collect();
    if devices.is_empty() {
        return GpuProbe::cpu("no Vulkan device was found");
    }
    GpuProbe {
        backend: nv_speech::gpu::GPU_BACKEND.into(),
        devices,
        note: None,
    }
}

/// Runs `exe --probe` and reads its one line. A child that crashes, hangs past `timeout` or
/// prints something else gives the CPU, with the reason.
pub fn run_probe_child(exe: &Path, timeout: Duration) -> GpuProbe {
    let mut child = match Command::new(exe)
        .arg("--probe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => return GpuProbe::cpu(format!("the GPU probe could not start: {e}")),
    };
    let Some(mut out) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return GpuProbe::cpu("the GPU probe has no output");
    };
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::Builder::new()
        .name("nv-worker-probe".into())
        .spawn(move || {
            let mut text = String::new();
            let _ = (&mut out).take(PROBE_MAX).read_to_string(&mut text);
            let _ = tx.send(text);
        });
    let text = rx.recv_timeout(timeout);
    if text.is_err() {
        let _ = child.kill();
    }
    let status = child.wait();
    if let Ok(r) = reader {
        let _ = r.join();
    }
    let Ok(text) = text else {
        return GpuProbe::cpu(format!(
            "the GPU probe did not answer within {} s",
            timeout.as_secs()
        ));
    };
    match status {
        Ok(s) if s.success() => {}
        Ok(s) => {
            return GpuProbe::cpu(format!(
                "no usable Vulkan driver (none is installed, or it failed; the GPU probe stopped: \
                 {s})"
            ));
        }
        Err(e) => return GpuProbe::cpu(format!("the GPU probe was lost: {e}")),
    }
    match serde_json::from_str::<GpuProbe>(text.trim()) {
        Ok(p) => p,
        Err(e) => GpuProbe::cpu(format!("the GPU probe answered something else: {e}")),
    }
}

/// The GPU device nodes a GPU job needs: `/dev/dri` (render nodes: Mesa's Vulkan drivers, NVK)
/// and NVIDIA's own nodes (`/dev/nvidiactl`, `/dev/nvidia0`, …, `/dev/nvidia-caps`). Read from
/// `/dev` when the worker starts; nothing else in `/dev` is opened for writing.
pub fn device_paths() -> Vec<PathBuf> {
    device_paths_in(Path::new("/dev"))
}

/// [`device_paths`] under another folder (tests).
pub fn device_paths_in(dev: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    let dri = dev.join("dri");
    if dri.is_dir() {
        paths.push(dri);
    }
    if let Ok(entries) = std::fs::read_dir(dev) {
        let mut nvidia: Vec<PathBuf> = entries
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("nvidia"))
            .map(|e| e.path())
            .collect();
        nvidia.sort();
        paths.extend(nvidia);
    }
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_nodes_are_the_render_folder_and_nvidia_nodes_only() {
        let dir = tempfile::tempdir().unwrap();
        let dev = dir.path();
        std::fs::create_dir_all(dev.join("dri")).unwrap();
        for f in ["nvidia0", "nvidiactl", "nvidia-uvm", "sda", "snd", "null"] {
            std::fs::write(dev.join(f), b"").unwrap();
        }
        let got: Vec<String> = device_paths_in(dev)
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(got, ["dri", "nvidia-uvm", "nvidia0", "nvidiactl"]);
    }

    #[test]
    fn a_probe_that_fails_gives_the_cpu_with_a_reason() {
        let p = run_probe_child(Path::new("/nonexistent/norse-voice-enhance"), PROBE_TIMEOUT);
        assert_eq!(p.backend, "cpu");
        assert!(p.note.unwrap().contains("could not start"));
        // A program that prints nothing useful.
        let p = run_probe_child(Path::new("/bin/true"), PROBE_TIMEOUT);
        assert_eq!(p.backend, "cpu");
        assert!(p.note.is_some());
        // A program that fails.
        let p = run_probe_child(Path::new("/bin/false"), PROBE_TIMEOUT);
        assert!(p.note.unwrap().contains("stopped"), "a failing probe");
    }

    #[test]
    fn the_cpu_choice_touches_no_driver() {
        let g = Gpu::probe(BackendChoice::Cpu, Path::new("/nonexistent"));
        assert!(!g.has_gpu());
        assert!(g.device_paths.is_empty());
        assert!(g.label().is_none());
    }
}
