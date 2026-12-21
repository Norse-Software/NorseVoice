//! The worker's sandbox: Landlock (Linux 5.13+, TCP rules from 6.7).
//!
//! Two layers, both only ever tightening (Landlock cannot be loosened):
//!
//! 1. **The process**, in `main` before any thread starts (`nv-worker-read` or job threads):
//!    * **Compute mode** (default, without `--download-only`): read the system folders, the
//!      recordings folder and the models folder; write only the scratch folder under the
//!      recordings (`<recordings>/.nv-processing/`). The raw takes and models are never writable,
//!      nothing else in the home folder is readable, and **zero TCP access** (`Net::Nothing`) is
//!      enforced from process startup across all threads.
//!    * **Download mode** (`--download-only`): read only the system folders (no takes), write only
//!      the models folder, open zero GPU devices, and allow TCP connections to port 443 only
//!      (`Net::Https`); the host is checked by `nv-models` against the fixed list
//!      (`huggingface.co`, `github.com` and their file servers), because Landlock cannot filter by
//!      host.
//! 2. **Each job thread** (Landlock restricts the calling thread and the threads it starts): an
//!    Enhance, transcription, or Follow job further tightens access to only its take (read-only),
//!    models (read-only), its own scratch folder (writable; or none for Follow), and `Net::Nothing`.
//!
//!
//! **The GPU** (phase T4). A worker whose probe found a GPU also opens the GPU's device nodes,
//! in both layers and only for transcription jobs: `/dev/dri` (Mesa's Vulkan drivers and NVK use
//! the render nodes) and NVIDIA's `/dev/nvidia*` nodes may be read, written and given device
//! `ioctl`s ([`Policy::gpu`], from [`crate::gpu::device_paths`]). That is the minimum a Vulkan
//! driver needs: its libraries and its ICD files (`/usr/share/vulkan`, `/etc/vulkan`) are already
//! readable as system folders, and `/proc` and `/sys` (which the drivers read) too. Nothing else
//! becomes writable: the take stays read-only, the home folder stays closed (so a driver's shader
//! cache in `~/.cache` is simply not written), and TCP stays forbidden. Without Landlock ABI 5
//! (Linux 6.10) device `ioctl`s are not restricted at all, so the GPU works there as well.
//!
//! On a kernel without Landlock (or with an older ABI) the rules are applied as far as the kernel
//! can, and the worker reports what is in force (`Ready.sandbox`), which the service logs.

use landlock::{
    ABI, Access, AccessFs, AccessNet, NetPort, Ruleset, RulesetAttr, RulesetCreatedAttr,
    RulesetStatus, path_beneath_rules,
};
use std::path::PathBuf;

/// Folders every job may read: programs, libraries, configuration (CA certificates, DNS), and
/// the kernel's views of the machine (CPU count).
const SYSTEM_READ: &[&str] = &[
    "/usr", "/lib", "/lib64", "/lib32", "/bin", "/sbin", "/etc", "/run", "/proc", "/sys", "/dev",
    "/opt", "/nix", "/gnu",
];

/// The newest Landlock ABI these rules are written for. Older kernels get what they support.
const ABI_WANTED: ABI = ABI::V5;

/// What network a layer allows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Net {
    /// No TCP connections and no listening (the default).
    #[default]
    Nothing,
    /// TCP connections to port 443 only (downloads; the host is checked by `nv-models`).
    Https,
}

/// One layer of rules.
#[derive(Clone, Debug, Default)]
pub struct Policy {
    /// Folders to read (besides the system folders).
    pub read: Vec<PathBuf>,
    /// Folders to read and write.
    pub write: Vec<PathBuf>,
    /// GPU device nodes (or their folder, `/dev/dri`) to read, write and give device `ioctl`s;
    /// nothing else on them (no creating, removing or executing).
    pub gpu: Vec<PathBuf>,
    /// The network.
    pub net: Net,
}

/// What a GPU device node may be used for: open for reading and writing, and device `ioctl`s
/// (Landlock ABI 5). Masked to what the kernel's ABI knows.
fn gpu_access(abi: ABI) -> landlock::BitFlags<AccessFs> {
    (AccessFs::ReadFile | AccessFs::WriteFile | AccessFs::IoctlDev) & AccessFs::from_all(abi)
}

/// Applies `policy` to the calling thread and the threads it starts afterwards. Returns what is
/// in force, for the log: `landlock`, `landlock (partial)` or `none: <why>`.
pub fn apply(policy: &Policy) -> String {
    match try_apply(policy) {
        Ok(RulesetStatus::FullyEnforced) => "landlock".into(),
        Ok(RulesetStatus::PartiallyEnforced) => "landlock (partial)".into(),
        Ok(RulesetStatus::NotEnforced) => "none: the kernel has no Landlock".into(),
        Err(e) => format!("none: {e}"),
    }
}

fn try_apply(policy: &Policy) -> Result<RulesetStatus, landlock::RulesetError> {
    let abi = ABI_WANTED;
    let ruleset = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        .handle_access(AccessNet::from_all(abi))?;
    let mut created = ruleset
        .create()?
        .add_rules(path_beneath_rules(SYSTEM_READ, AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(&policy.read, AccessFs::from_read(abi)))?
        .add_rules(path_beneath_rules(&policy.write, AccessFs::from_all(abi)))?
        .add_rules(path_beneath_rules(&policy.gpu, gpu_access(abi)))?;
    if policy.net == Net::Https {
        created = created.add_rule(NetPort::new(443, AccessNet::ConnectTcp))?;
    }
    Ok(created.restrict_self()?.ruleset)
}

/// Whether the running kernel enforces Landlock TCP network rules (ABI V4+).
pub fn tcp_supported() -> bool {
    std::thread::spawn(|| {
        let Ok(ruleset) = Ruleset::default().handle_access(AccessNet::from_all(ABI::V4)) else {
            return false;
        };
        let Ok(created) = ruleset.create() else {
            return false;
        };
        matches!(
            created.restrict_self(),
            Ok(status) if status.ruleset == RulesetStatus::FullyEnforced
        )
    })
    .join()
    .unwrap_or(false)
}

/// The folders a worker process works in, from the service's command line.
#[derive(Clone, Debug)]
pub struct Roots {
    /// The recordings folder (takes are read from it).
    pub recordings: PathBuf,
    /// The models folder.
    pub models: PathBuf,
}

impl Roots {
    /// The scratch folder for job results: `<recordings>/.nv-processing`.
    pub fn scratch(&self) -> PathBuf {
        self.recordings.join(SCRATCH_DIR)
    }

    /// The compute process layer: reads recordings and models, writes only scratch, opens GPU
    /// device nodes when provided, and denies all TCP connections (`Net::Nothing`).
    pub fn process_policy(&self, gpu: &[PathBuf]) -> Policy {
        Policy {
            read: vec![self.recordings.clone(), self.models.clone()],
            write: vec![self.scratch()],
            gpu: gpu.to_vec(),
            net: Net::Nothing,
        }
    }

    /// The `--download-only` process layer: reads no takes (system folders only), writes only the
    /// models folder, opens no GPU device nodes, and allows TCP connections to port 443 only.
    pub fn download_process_policy(&self) -> Policy {
        Policy {
            read: Vec::new(),
            write: vec![self.models.clone()],
            gpu: Vec::new(),
            net: Net::Https,
        }
    }
}

/// The Follow job's thread policy: read-only access to `models_dir` (empty for fake models),
/// zero write access (not even to scratch or takes), and zero network access.
pub fn follow_policy(models_dir: Option<&std::path::Path>, gpu: &[PathBuf]) -> Policy {
    Policy {
        read: models_dir
            .map(|d| vec![d.to_path_buf()])
            .unwrap_or_default(),
        write: Vec::new(),
        gpu: gpu.to_vec(),
        net: Net::Nothing,
    }
}

/// The ListenEnhance job's thread policy: read-only access to `take_dir` and `models_dir`
/// (omitted for fake models), write access ONLY to `scratch` (inside `.nv-processing`), zero GPU
/// access, and zero network access (`Net::Nothing`).
pub fn listen_enhance_policy(
    take_dir: &std::path::Path,
    scratch: &std::path::Path,
    models_dir: Option<&std::path::Path>,
) -> Policy {
    let mut read = vec![take_dir.to_path_buf()];
    if let Some(d) = models_dir {
        read.push(d.to_path_buf());
    }
    Policy {
        read,
        write: vec![scratch.to_path_buf()],
        gpu: Vec::new(),
        net: Net::Nothing,
    }
}

/// Name of the scratch folder in the recordings folder (the service makes it).
pub use nv_ipc::worker::SCRATCH_DIR;
