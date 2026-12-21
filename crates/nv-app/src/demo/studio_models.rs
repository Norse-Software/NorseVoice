//! Demo processing status, GPU devices, and the model manager (T1 UI, D17.28, D17.32).

use super::studio::{Handled, StudioDemo};
use nv_ipc::{
    Event, GpuDevice, ModelDeletedResponse, ModelDownloadResponse, ModelDownloadState,
    ModelDownloadStatus, ModelIdRequest, ModelImportRequest, ModelImportedResponse,
    ModelInstallState, ModelProgressEvent, ModelSummary, ModelVerifiedResponse, ModelsResponse,
    ProcessingGpuRequest, ProcessingGpuStatus, ProcessingStatus, ProcessingStatusResponse,
    ProcessingWorkerStatus, Request, Response, StudioCaller, UseGpu,
};
use std::path::PathBuf;

/// Default demo models folder (never touches disk).
fn demo_models_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("norse-voice/models");
    }
    if let Some(home) = std::env::var_os("HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(home).join(".local/share/norse-voice/models");
    }
    PathBuf::from("/tmp/norse-voice-models")
}

struct SeedEntry {
    id: &'static str,
    title: &'static str,
    kind: &'static str,
    file_name: &'static str,
    bytes: u64,
    licence: &'static str,
    host: &'static str,
    state: ModelInstallState,
}

fn entry(s: SeedEntry) -> ModelSummary {
    let mb = s.bytes.div_ceil(1_000_000);
    let disk_bytes = match &s.state {
        ModelInstallState::Missing => 0,
        ModelInstallState::Partial { part_bytes } => *part_bytes,
        ModelInstallState::Installed { .. } => s.bytes,
        ModelInstallState::Corrupt { .. } => s.bytes,
    };
    ModelSummary {
        id: s.id.into(),
        title: s.title.into(),
        kind: s.kind.into(),
        file_name: s.file_name.into(),
        bytes: s.bytes,
        sha256: format!("{:0<64}", s.id),
        licence: s.licence.into(),
        host: s.host.into(),
        page: format!("https://{}", s.host),
        consent: format!(
            "Download {} ({mb} MB, {}) from {}?",
            s.title, s.licence, s.host
        ),
        state: s.state,
        disk_bytes,
        download: None,
    }
}

/// Demo state for models and GPU processing.
pub struct ModelsDemo {
    dir: PathBuf,
    free_bytes: u64,
    models: Vec<ModelSummary>,
    gpu: ProcessingGpuStatus,
    worker: ProcessingWorkerStatus,
}

impl ModelsDemo {
    pub(super) fn new() -> Self {
        let gpu_dev = GpuDevice {
            index: 0,
            backend: "vulkan".into(),
            name: "NVIDIA GeForce RTX 5080".into(),
            vram_total_mb: 16_304,
            vram_free_mb: Some(14_200),
        };
        ModelsDemo {
            dir: demo_models_dir(),
            free_bytes: 42_000_000_000,
            models: vec![
                entry(SeedEntry {
                    id: "deepfilternet3",
                    title: "DeepFilterNet3",
                    kind: "enhance",
                    file_name: "DeepFilterNet3_onnx.tar.gz",
                    bytes: 8_012_345,
                    licence: "MIT / Apache-2.0",
                    host: "github.com",
                    state: ModelInstallState::Installed { verified: true },
                }),
                entry(SeedEntry {
                    id: "nb-whisper-small",
                    title: "NB-Whisper small",
                    kind: "speech",
                    file_name: "ggml-nb-whisper-small.bin",
                    bytes: 488_000_000,
                    licence: "Apache-2.0",
                    host: "huggingface.co",
                    state: ModelInstallState::Installed { verified: false },
                }),
                entry(SeedEntry {
                    id: "whisper-large-v3-turbo-q5_0",
                    title: "Whisper large-v3-turbo (q5_0)",
                    kind: "speech",
                    file_name: "ggml-large-v3-turbo-q5_0.bin",
                    bytes: 574_000_000,
                    licence: "MIT",
                    host: "huggingface.co",
                    state: ModelInstallState::Partial {
                        part_bytes: 210_000_000,
                    },
                }),
                entry(SeedEntry {
                    id: "whisper-tiny",
                    title: "Whisper tiny",
                    kind: "speech",
                    file_name: "ggml-tiny.bin",
                    bytes: 78_000_000,
                    licence: "MIT",
                    host: "huggingface.co",
                    state: ModelInstallState::Missing,
                }),
                entry(SeedEntry {
                    id: "nb-whisper-large",
                    title: "NB-Whisper large",
                    kind: "speech",
                    file_name: "ggml-nb-whisper-large.bin",
                    bytes: 3_095_000_000,
                    licence: "Apache-2.0",
                    host: "huggingface.co",
                    state: ModelInstallState::Missing,
                }),
            ],
            gpu: ProcessingGpuStatus {
                use_gpu: UseGpu::Auto,
                available: true,
                probed: true,
                device: Some("GPU (Vulkan, NVIDIA GeForce RTX 5080)".into()),
                devices: vec![gpu_dev],
                reason: None,
                tripped: false,
            },
            worker: ProcessingWorkerStatus {
                running: false,
                pid: None,
                backend: Some("vulkan".into()),
                device: Some("GPU (Vulkan, NVIDIA GeForce RTX 5080)".into()),
                sandbox: Some("landlock".into()),
                available: true,
                reason: None,
            },
        }
    }

    pub(super) fn status(&self) -> ProcessingStatus {
        let downloads = self
            .models
            .iter()
            .filter_map(|m| {
                m.download
                    .as_ref()
                    .filter(|d| d.state == ModelDownloadState::Running)
                    .cloned()
            })
            .collect();
        ProcessingStatus {
            jobs: Vec::new(),
            worker: self.worker.clone(),
            downloads,
            gpu: self.gpu.clone(),
            versions: Vec::new(),
            ..ProcessingStatus::default()
        }
    }

    fn recompute_gpu(&mut self) {
        if self.gpu.use_gpu == UseGpu::Off {
            self.gpu.available = false;
            self.gpu.device = None;
            self.gpu.reason = Some("Use GPU is Off in Settings › Processing.".into());
            self.worker.backend = Some("cpu".into());
            self.worker.device = None;
        } else if self.gpu.tripped {
            self.gpu.available = false;
            self.gpu.device = None;
            self.gpu.reason = Some(
                "The GPU was switched off after repeated GPU failures. Jobs run on the CPU; use \
                 Try GPU again in Settings › Processing."
                    .into(),
            );
            self.worker.backend = Some("cpu".into());
            self.worker.device = None;
        } else if let Some(first) = self.gpu.devices.first() {
            let label = format!("GPU (Vulkan, {})", first.name);
            self.gpu.available = true;
            self.gpu.device = Some(label.clone());
            self.gpu.reason = None;
            self.worker.backend = Some("vulkan".into());
            self.worker.device = Some(label);
        } else {
            self.gpu.available = false;
            self.gpu.device = None;
            self.gpu.reason = Some("No GPU is used: no Vulkan device was found.".into());
            self.worker.backend = Some("cpu".into());
            self.worker.device = None;
        }
    }

    /// Simulates a tripped GPU breaker in tests.
    #[cfg(test)]
    pub fn trip_gpu(&mut self) {
        self.gpu.tripped = true;
        self.recompute_gpu();
    }

    /// Simulates clearing all GPU devices in tests.
    #[cfg(test)]
    pub fn clear_gpus(&mut self) {
        self.gpu.devices.clear();
        self.gpu.probed = true;
        self.recompute_gpu();
    }
}

pub(super) fn handle(s: &mut StudioDemo, req: Request) -> Handled {
    match req {
        Request::ModelsList => Handled::Done(Ok(Response::Models(ModelsResponse {
            dir: s.models.dir.clone(),
            free_bytes: Some(s.models.free_bytes),
            models: s.models.models.clone(),
        }))),
        Request::ModelDownloadStart(r) => Handled::Done(download_start(s, &r)),
        Request::ModelDownloadCancel(r) => Handled::Done(download_cancel(s, &r)),
        Request::ModelDelete(r) => Handled::Done(delete_model(s, &r)),
        Request::ModelImport(r) => Handled::Done(import_model(s, &r)),
        Request::ModelVerify(r) => Handled::Done(verify_model(s, &r)),
        Request::ProcessingStatus(_) => {
            Handled::Done(Ok(Response::Processing(ProcessingStatusResponse {
                status: s.models.status(),
            })))
        }
        Request::ProcessingSetGpu(r) => Handled::Done(set_gpu(s, &r)),
        other => Handled::Pass(other),
    }
}

fn download_start(s: &mut StudioDemo, r: &ModelIdRequest) -> Result<Response, String> {
    let Some(m) = s.models.models.iter_mut().find(|m| m.id == r.id) else {
        return Err(format!("\"{}\" is not on the list of models.", r.id));
    };
    if matches!(m.state, ModelInstallState::Installed { verified: true }) {
        let dl = ModelDownloadStatus {
            id: m.id.clone(),
            title: m.title.clone(),
            by: r.by,
            state: ModelDownloadState::Completed,
            bytes: m.bytes,
            total: m.bytes,
            bytes_per_s: 0.0,
            eta_s: None,
            error: None,
        };
        return Ok(Response::ModelDownload(ModelDownloadResponse {
            download: dl,
        }));
    }
    if let Some(existing) = m
        .download
        .as_ref()
        .filter(|d| d.state == ModelDownloadState::Running)
    {
        return Ok(Response::ModelDownload(ModelDownloadResponse {
            download: existing.clone(),
        }));
    }
    let dl = ModelDownloadStatus {
        id: m.id.clone(),
        title: m.title.clone(),
        by: r.by,
        state: ModelDownloadState::Running,
        bytes: m.disk_bytes.max(m.bytes / 3).min(m.bytes),
        total: m.bytes,
        bytes_per_s: 12_500_000.0,
        eta_s: Some(m.bytes.saturating_sub(m.disk_bytes.max(m.bytes / 3)) as f64 / 12_500_000.0),
        error: None,
    };
    m.download = Some(dl.clone());
    s.emit(Event::ModelProgress(ModelProgressEvent {
        download: Box::new(dl.clone()),
    }));
    Ok(Response::ModelDownload(ModelDownloadResponse {
        download: dl,
    }))
}

fn download_cancel(s: &mut StudioDemo, r: &ModelIdRequest) -> Result<Response, String> {
    let Some(m) = s.models.models.iter_mut().find(|m| m.id == r.id) else {
        return Err(format!("No download of \"{}\" is running.", r.id));
    };
    let Some(mut dl) = m
        .download
        .take()
        .filter(|d| d.state == ModelDownloadState::Running)
    else {
        return Err(format!("No download of \"{}\" is running.", r.id));
    };
    if r.by == StudioCaller::Agent && dl.by != StudioCaller::Agent {
        m.download = Some(dl);
        return Err(
            "Refused: the assistant can only cancel downloads it started; this one was started \
             in the app."
                .into(),
        );
    }
    dl.state = ModelDownloadState::Cancelled;
    dl.bytes_per_s = 0.0;
    dl.eta_s = None;
    m.disk_bytes = dl.bytes;
    if dl.bytes > 0 {
        m.state = ModelInstallState::Partial {
            part_bytes: dl.bytes,
        };
    } else {
        m.state = ModelInstallState::Missing;
    }
    s.emit(Event::ModelProgress(ModelProgressEvent {
        download: Box::new(dl.clone()),
    }));
    Ok(Response::ModelDownload(ModelDownloadResponse {
        download: dl,
    }))
}

fn delete_model(s: &mut StudioDemo, r: &ModelIdRequest) -> Result<Response, String> {
    if r.by == StudioCaller::Agent {
        return Err(
            "Refused: MCP clients cannot delete models; delete them in Settings › Models.".into(),
        );
    }
    let Some(m) = s.models.models.iter_mut().find(|m| m.id == r.id) else {
        return Err(format!("\"{}\" is not on the list of models.", r.id));
    };
    if m.download
        .as_ref()
        .is_some_and(|d| d.state == ModelDownloadState::Running)
    {
        return Err(format!(
            "The model {} is in use by a download; cancel it first.",
            r.id
        ));
    }
    let freed_bytes = m.disk_bytes;
    m.state = ModelInstallState::Missing;
    m.disk_bytes = 0;
    m.download = None;
    s.models.free_bytes = s.models.free_bytes.saturating_add(freed_bytes);
    Ok(Response::ModelDeleted(ModelDeletedResponse {
        id: r.id.clone(),
        freed_bytes,
    }))
}

fn import_model(s: &mut StudioDemo, r: &ModelImportRequest) -> Result<Response, String> {
    if r.by == StudioCaller::Agent {
        return Err(
            "Refused: MCP clients cannot import local model files; do that in Settings › Models."
                .into(),
        );
    }
    if !r.path.is_file() {
        return Err(format!(
            "Could not import the model file: {} does not exist.",
            r.path.display()
        ));
    }
    let fname = r
        .path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_lowercase();
    if fname.contains("corrupt") || fname.contains("bad") {
        return Err(
            "Could not import the model file: its SHA-256 matches no model on the list.".into(),
        );
    }
    let idx = if let Some(id) = r.id.as_deref() {
        s.models
            .models
            .iter()
            .position(|m| m.id == id)
            .ok_or_else(|| format!("\"{id}\" is not on the list of models."))?
    } else {
        s.models
            .models
            .iter()
            .position(|m| m.file_name.eq_ignore_ascii_case(&fname) || fname.contains(&m.id))
            .or_else(|| {
                s.models
                    .models
                    .iter()
                    .position(|m| matches!(m.state, ModelInstallState::Missing))
            })
            .unwrap_or(0)
    };
    let m = &mut s.models.models[idx];
    if m.download
        .as_ref()
        .is_some_and(|d| d.state == ModelDownloadState::Running)
    {
        return Err(format!(
            "The model {} is in use by a download; cancel it first.",
            m.id
        ));
    }
    let replaced = m.disk_bytes > 0
        && matches!(
            m.state,
            ModelInstallState::Installed { .. } | ModelInstallState::Corrupt { .. }
        );
    m.state = ModelInstallState::Installed { verified: true };
    m.disk_bytes = m.bytes;
    m.download = None;
    Ok(Response::ModelImported(ModelImportedResponse {
        model: m.clone(),
        replaced,
    }))
}

fn verify_model(s: &mut StudioDemo, r: &ModelIdRequest) -> Result<Response, String> {
    if r.by == StudioCaller::Agent {
        return Err(
            "Refused: MCP clients cannot verify local model files; do that in Settings › Models."
                .into(),
        );
    }
    let Some(m) = s.models.models.iter_mut().find(|m| m.id == r.id) else {
        return Err(format!("\"{}\" is not on the list of models.", r.id));
    };
    let verified = match &m.state {
        ModelInstallState::Installed { .. } => {
            m.state = ModelInstallState::Installed { verified: true };
            true
        }
        _ => false,
    };
    Ok(Response::ModelVerified(ModelVerifiedResponse {
        model: m.clone(),
        verified,
    }))
}

fn set_gpu(s: &mut StudioDemo, r: &ProcessingGpuRequest) -> Result<Response, String> {
    if r.by == StudioCaller::Agent {
        return Err(
            "Refused: the assistant cannot change Use GPU or reset the GPU safety breaker; the \
             person does that in Settings › Processing."
                .into(),
        );
    }
    if let Some(use_gpu) = r.use_gpu {
        s.models.gpu.use_gpu = use_gpu;
    }
    if r.retry {
        s.models.gpu.tripped = false;
    }
    s.models.recompute_gpu();
    Ok(Response::Processing(ProcessingStatusResponse {
        status: s.models.status(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(s: &mut StudioDemo, req: Request) -> Result<Response, String> {
        match handle(s, req) {
            Handled::Done(r) => r,
            Handled::Pass(other) => panic!("unhandled request: {other:?}"),
        }
    }

    #[test]
    fn demo_models_handle_gpu_trip_and_refusals() {
        let mut studio = StudioDemo::new();
        studio.models.trip_gpu();
        let Response::Processing(st) = call(
            &mut studio,
            Request::ProcessingStatus(nv_ipc::ProcessingStatusRequest::default()),
        )
        .unwrap() else {
            panic!("expected Processing");
        };
        assert!(st.status.gpu.tripped);
        assert!(!st.status.gpu.available);

        // Agent cannot reset GPU, delete, import, or verify.
        let err = call(
            &mut studio,
            Request::ProcessingSetGpu(ProcessingGpuRequest {
                use_gpu: None,
                retry: true,
                by: StudioCaller::Agent,
            }),
        )
        .unwrap_err();
        assert!(err.contains("Refused"));

        // Person resets GPU.
        let Response::Processing(st) = call(
            &mut studio,
            Request::ProcessingSetGpu(ProcessingGpuRequest {
                use_gpu: None,
                retry: true,
                by: StudioCaller::User,
            }),
        )
        .unwrap() else {
            panic!("expected Processing");
        };
        assert!(!st.status.gpu.tripped);
        assert!(st.status.gpu.available);

        // Clearing GPUs shows fallback reason.
        studio.models.clear_gpus();
        let Response::Processing(st) = call(
            &mut studio,
            Request::ProcessingStatus(nv_ipc::ProcessingStatusRequest::default()),
        )
        .unwrap() else {
            panic!("expected Processing");
        };
        assert!(!st.status.gpu.available);
        assert!(st.status.gpu.reason.is_some());
    }
}
