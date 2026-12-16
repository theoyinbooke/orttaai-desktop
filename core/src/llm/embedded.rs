//! Built-in standalone runner for **OrttaKey Polish Pro v3** (`llama.cpp`),
//! mirroring macOS's in-app `PolishEngine`: users click Download once and get
//! local Text Polish + Voice Editing with **zero Ollama or LM Studio required**.
//!
//! - Model: `orttakey-polish-pro-v3-q4_k_m.gguf` (`291.12 MB`, Apache 2.0),
//!   downloaded straight from `theoyinbooke/orttakey-polish-pro-GGUF` (pinned
//!   commit + SHA-256 verified) into `<models>/polish/`.
//! - Runtime: official `llama.cpp b13171` `llama-server` binary (pinned + SHA-256
//!   verified; Vulkan GPU on Windows x64/ARM64 with automatic CPU fallback)
//!   extracted into `<models>/polish/llama-b13171/`.
//! - Lifecycle: spawned lazily on an ephemeral `127.0.0.1:<port>` loopback
//!   socket, reused warm across dictations and settings updates, and shut down
//!   cleanly on exit and before an update installs. It never outlives the app
//!   for long: on Windows it sits in a kill-on-close Job Object; everywhere its
//!   pid is recorded so the next launch stops one a crash left running.
//! - A GPU start that fails or is too slow where the CPU then works (or a GPU
//!   server that crashes soon after starting) is remembered in the polish
//!   folder, and later starts use the CPU straight away.
//! - On a GPU, llama-server drafts ahead by copying from the prompt
//!   ([`Attempt::GpuDrafting`]): polish repeats most of what was dictated.

use super::catalog;
use super::{
    ChatDelta, ChatMessage, ChatOptions, ChatReply, GenerateRequest, LlmClient, LlmHealth,
    LlmModel, PullProgress,
};
use crate::error::{CoreError, Result};
use std::io::Read;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// Pinned Hugging Face commit for `orttakey-polish-pro-v3-q4_k_m.gguf`.
pub const POLISH_V3_HF_REV: &str = "0edce449469e73134d128a5a61271a631f768d7e";
pub const POLISH_V3_SHA256: &str =
    "e58b6eb7c2f2cb9a27ad83b7483d2a4cde373229b8db40518e2f24abe33a5fe7";
pub const POLISH_V3_MODEL_NAME: &str = "orttakey-polish-pro-v3-q4_k_m";

/// Pinned official `llama.cpp` release (>= b11552 for Gate G0 32k vocab parity).
pub const LLAMA_RELEASE_TAG: &str = "b13171";

#[derive(Debug, Clone, Copy)]
struct RuntimeAsset {
    filename: &'static str,
    bytes: u64,
    sha256: &'static str,
    is_zip: bool,
}

fn runtime_asset() -> Option<RuntimeAsset> {
    #[cfg(all(target_os = "windows", target_arch = "aarch64"))]
    return Some(RuntimeAsset {
        filename: "llama-b13171-bin-win-vulkan-arm64.zip",
        bytes: 26_506_542,
        sha256: "4c2ad3b5f810514ab27c8ff7de22aa9d43df7abda6717867481056d79605c225",
        is_zip: true,
    });
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    return Some(RuntimeAsset {
        filename: "llama-b13171-bin-win-vulkan-x64.zip",
        bytes: 39_010_051,
        sha256: "71436f810fce3195ce5f90603184cc14da31f5401c60d1624ef8c723ff74a0cd",
        is_zip: true,
    });
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    return Some(RuntimeAsset {
        filename: "llama-b13171-bin-ubuntu-x64.tar.gz",
        bytes: 23_947_989,
        sha256: "9dfd06783e12d2d03db426fa77497f380acea847b8b3ce1c24b9d6b11b401e9b",
        is_zip: false,
    });
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    return Some(RuntimeAsset {
        filename: "llama-b13171-bin-ubuntu-arm64.tar.gz",
        bytes: 19_460_825,
        sha256: "3e4742f96a224d3e28f5eddb9e35dbe69927e63f9abde50fd42231038c4e237d",
        is_zip: false,
    });
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return Some(RuntimeAsset {
        filename: "llama-b13171-bin-macos-arm64.tar.gz",
        bytes: 17_281_988,
        sha256: "2aabc6be47f7287c30c734c6af2118a765b8e1db17bde84af3a34c134561d84b",
        is_zip: false,
    });
    #[allow(unreachable_code)]
    None
}

pub fn polish_dir() -> Result<PathBuf> {
    let dir = crate::models::models_dir()?.join(crate::models::POLISH_SUBDIR);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn model_path() -> Result<PathBuf> {
    if let Some(p) = std::env::var_os("ORTTAAI_POLISH_V3_GGUF") {
        return Ok(PathBuf::from(p));
    }
    Ok(polish_dir()?.join(catalog::POLISH_PRO_V3_FILE))
}

pub fn runtime_dir() -> Result<PathBuf> {
    Ok(polish_dir()?.join(format!("llama-{LLAMA_RELEASE_TAG}")))
}

fn server_exe_name() -> &'static str {
    if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

/// Locate the built-in `llama-server` binary (env override, extracted runtime
/// folder, or an already-installed binary beside the app).
pub fn find_server_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("ORTTAAI_LLAMA_SERVER") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(dir) = runtime_dir() {
        if let Some(found) = find_file_recursive(&dir, server_exe_name()) {
            return Some(found);
        }
    }
    None
}

fn find_file_recursive(dir: &Path, name: &str) -> Option<PathBuf> {
    let entries = std::fs::read_dir(dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() && path.file_name().and_then(|n| n.to_str()) == Some(name) {
            return Some(path);
        }
        if path.is_dir() {
            if let Some(found) = find_file_recursive(&path, name) {
                return Some(found);
            }
        }
    }
    None
}

/// True when the standalone OrttaKey Polish Pro v3 GGUF and `llama-server`
/// runtime are both present on disk and ready to run without Ollama/LM Studio.
pub fn is_installed() -> bool {
    let model_ok = model_path()
        .ok()
        .and_then(|p| std::fs::metadata(p).ok())
        .is_some_and(|m| m.len() == catalog::POLISH_PRO_V3_BYTES);
    model_ok && find_server_binary().is_some()
}

/// Total download size (model + platform runtime when not yet extracted).
pub fn total_download_bytes() -> u64 {
    let runtime_bytes = if find_server_binary().is_some() {
        0
    } else {
        runtime_asset().map_or(0, |a| a.bytes)
    };
    catalog::POLISH_PRO_V3_BYTES + runtime_bytes
}

/// Download `orttakey-polish-pro-v3-q4_k_m.gguf` from Hugging Face and the
/// pinned `llama.cpp` runtime (if not already present), verifying SHA-256.
#[cfg(feature = "models")]
pub fn download(
    cancel: &AtomicBool,
    mut on_progress: impl FnMut(u64, u64, &str),
) -> Result<PathBuf> {
    let dir = polish_dir()?;
    let model_dst = model_path()?;
    let need_runtime = find_server_binary().is_none();
    let asset = if need_runtime {
        Some(runtime_asset().ok_or_else(|| {
            CoreError::Download(
                "Built-in Polish runtime isn't available for this architecture.".into(),
            )
        })?)
    } else {
        None
    };

    let rt_bytes = asset.map_or(0, |a| a.bytes);
    let total = catalog::POLISH_PRO_V3_BYTES + rt_bytes;

    // 1. Download & verify the pinned llama.cpp runtime archive (~17–39 MB).
    if let Some(asset) = asset {
        let rt_dir = runtime_dir()?;
        let archive_part = dir.join(format!("{}.part", asset.filename));
        let url = format!(
            "https://github.com/ggml-org/llama.cpp/releases/download/{LLAMA_RELEASE_TAG}/{}",
            asset.filename
        );
        on_progress(0, total, "Downloading built-in Polish runtime…");
        crate::models::download_resumable(&url, &archive_part, asset.bytes, cancel, &mut |f| {
            let done = (f * asset.bytes as f32) as u64;
            on_progress(done, total, "Downloading built-in Polish runtime…");
        })?;
        if let Err(e) = crate::models::verify_file(&archive_part, asset.bytes, asset.sha256) {
            let _ = std::fs::remove_file(&archive_part);
            return Err(e);
        }
        on_progress(rt_bytes, total, "Extracting built-in Polish runtime…");
        let staging = dir.join(format!("llama-{LLAMA_RELEASE_TAG}.part"));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)?;
        let extract_res = if asset.is_zip {
            extract_zip(&archive_part, &staging)
        } else {
            extract_tar_gz(&archive_part, &staging)
        };
        let _ = std::fs::remove_file(&archive_part);
        if let Err(e) = extract_res {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }
        if find_file_recursive(&staging, server_exe_name()).is_none() {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(CoreError::Download(
                "Downloaded runtime archive did not contain llama-server.".into(),
            ));
        }
        let _ = std::fs::remove_dir_all(&rt_dir);
        std::fs::rename(&staging, &rt_dir)?;
    }

    // 2. Download & verify OrttaKey Polish Pro v3 GGUF (291 MB).
    let model_ready =
        std::fs::metadata(&model_dst).is_ok_and(|m| m.len() == catalog::POLISH_PRO_V3_BYTES);
    if !model_ready {
        let model_part = dir.join(format!("{}.part", catalog::POLISH_PRO_V3_FILE));
        let url = format!(
            "https://huggingface.co/{}/resolve/{POLISH_V3_HF_REV}/{}",
            catalog::POLISH_PRO_V3_REPO,
            catalog::POLISH_PRO_V3_FILE
        );
        on_progress(rt_bytes, total, "Downloading OrttaKey Polish Pro v3…");
        crate::models::download_resumable(
            &url,
            &model_part,
            catalog::POLISH_PRO_V3_BYTES,
            cancel,
            &mut |f| {
                let done = rt_bytes + (f * catalog::POLISH_PRO_V3_BYTES as f32) as u64;
                on_progress(done, total, "Downloading OrttaKey Polish Pro v3…");
            },
        )?;
        on_progress(total, total, "Verifying OrttaKey Polish Pro v3…");
        if let Err(e) =
            crate::models::verify_file(&model_part, catalog::POLISH_PRO_V3_BYTES, POLISH_V3_SHA256)
        {
            let _ = std::fs::remove_file(&model_part);
            return Err(e);
        }
        std::fs::rename(&model_part, &model_dst)?;
    }
    on_progress(total, total, "Ready");
    Ok(model_dst)
}

#[cfg(feature = "models")]
fn extract_zip(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file)
        .map_err(|e| CoreError::Download(format!("Failed to open runtime zip: {e}")))?;
    for i in 0..zip.len() {
        let mut entry = zip
            .by_index(i)
            .map_err(|e| CoreError::Download(format!("Failed to read zip entry: {e}")))?;
        let Some(rel) = entry.enclosed_name() else {
            continue;
        };
        let out = dest.join(rel);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)?;
        } else {
            if let Some(parent) = out.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut f = std::fs::File::create(&out)?;
            std::io::copy(&mut entry, &mut f)?;
        }
    }
    Ok(())
}

#[cfg(feature = "models")]
fn extract_tar_gz(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let gz = flate2::read::GzDecoder::new(file);
    let mut tar = tar::Archive::new(gz);
    for entry in tar
        .entries()
        .map_err(|e| CoreError::Download(format!("Failed to read runtime tarball: {e}")))?
    {
        let mut entry = entry
            .map_err(|e| CoreError::Download(format!("Failed to unpack runtime entry: {e}")))?;
        let path = entry
            .path()
            .map_err(|e| CoreError::Download(format!("Invalid archive path: {e}")))?;
        if path.is_absolute()
            || path
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            continue;
        }
        entry
            .unpack_in(dest)
            .map_err(|e| CoreError::Download(format!("Failed to extract runtime file: {e}")))?;
    }
    Ok(())
}

// ============================================================================
// Managed loopback `llama-server` process
// ============================================================================

/// GPU layers offloaded on the first start (all of them).
const GPU_LAYERS: &str = "99";
/// How long llama-server may take to answer `/health` after it's spawned.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(15);
/// A GPU server that dies this soon after it became ready (or before it ever
/// answered a request) counts as a GPU failure.
const GPU_CRASH_WINDOW: Duration = Duration::from_secs(120);
/// Drafting ahead (llama.cpp's `ngram-simple`): where the last
/// `DRAFT_AFTER` tokens came up before, the `DRAFT_TOKENS` that followed them
/// are proposed and checked in one go. Measured on 149 dictations and 54
/// edits on Metal with b13171: polish took 39 ms instead of 57 (median), edits
/// 45 instead of 53. Longer drafts (16 and up) were slower than none.
const DRAFT_AFTER: &str = "2";
const DRAFT_TOKENS: &str = "6";
/// In the polish folder: the llama-server this app started (its pid, binary
/// and the app's pid), so a later launch can stop one that a crash, a kill or
/// a forced exit left running.
const PID_FILE: &str = "llama-server.pid";
/// In the polish folder: GPU offload failed with this runtime (its release
/// tag on the first line), so llama-server starts on the CPU from then on.
const GPU_FAILED_FILE: &str = "gpu-failed";

/// A ready llama-server.
struct Server {
    child: Child,
    port: u16,
    model_path: PathBuf,
    on_gpu: bool,
    ready_at: Instant,
    /// It has answered a request.
    served: bool,
}

impl Server {
    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

enum Slot {
    Idle,
    /// A caller is starting llama-server without holding the lock while it
    /// loads. Its child is parked here once spawned, so [`shutdown`] can stop
    /// it; everyone else waits for the start instead of spawning another.
    Starting(Option<Child>),
    Ready(Server),
}

struct State {
    slot: Slot,
    /// Bumped by every start and by [`shutdown`]: a start whose number is gone
    /// was stopped, and must not install its server.
    epoch: u64,
}

fn state() -> &'static (Mutex<State>, Condvar) {
    static STATE: OnceLock<(Mutex<State>, Condvar)> = OnceLock::new();
    STATE.get_or_init(|| {
        let idle = State {
            slot: Slot::Idle,
            epoch: 0,
        };
        (Mutex::new(idle), Condvar::new())
    })
}

fn lock_state() -> MutexGuard<'static, State> {
    state().0.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait_state(st: MutexGuard<'static, State>, timeout: Duration) -> MutexGuard<'static, State> {
    state()
        .1
        .wait_timeout(st, timeout)
        .unwrap_or_else(PoisonError::into_inner)
        .0
}

fn stop_child(mut child: Child) {
    let _ = child.kill();
    let _ = child.wait();
}

fn polish_file(name: &str) -> Option<PathBuf> {
    polish_dir().ok().map(|d| d.join(name))
}

/// Stop the built-in `llama-server` cleanly (on app exit and before an update
/// installs). A start in progress is stopped too; the next request starts it
/// again.
pub fn shutdown() {
    let mut st = lock_state();
    // A start spawning its child right now parks it in a moment: wait for
    // that briefly, so the child is stopped here rather than left running.
    let until = Instant::now() + Duration::from_secs(2);
    while matches!(st.slot, Slot::Starting(None)) {
        let now = Instant::now();
        if now >= until {
            break;
        }
        st = wait_state(st, until - now);
    }
    st.epoch += 1;
    let pid_file = polish_file(PID_FILE);
    match std::mem::replace(&mut st.slot, Slot::Idle) {
        Slot::Ready(srv) => {
            if let Some(f) = &pid_file {
                remove_pid_file(f, srv.child.id());
            }
            drop(srv);
        }
        Slot::Starting(Some(child)) => {
            if let Some(f) = &pid_file {
                remove_pid_file(f, child.id());
            }
            stop_child(child);
        }
        Slot::Starting(None) | Slot::Idle => {}
    }
    drop(st);
    state().1.notify_all();
}

/// Stop a llama-server an earlier session of the app left running (call at
/// launch). Every start does this too, before it spawns.
pub fn reap_stale_server() {
    let Ok(dir) = crate::models::models_dir().map(|d| d.join(crate::models::POLISH_SUBDIR)) else {
        return;
    };
    let pid_file = dir.join(PID_FILE);
    if !pid_file.is_file() {
        return;
    }
    let st = lock_state();
    // While this session starts or runs one, its start already did it.
    if matches!(st.slot, Slot::Idle) {
        reap_stale(&pid_file);
    }
}

fn free_loopback_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| CoreError::Llm(format!("Couldn't allocate loopback port: {e}")))?;
    Ok(listener.local_addr()?.port())
}

/// `bin`, ready to run quietly from its own folder (where its libraries are).
fn server_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(dir) = bin.parent() {
        cmd.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// A way to start llama-server, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Attempt {
    /// On the GPU, drafting ahead from the prompt (see [`DRAFT_TOKENS`]).
    /// Checking a few drafted tokens costs a GPU about as much as writing one;
    /// a CPU pays for each, so it was slower there and isn't used.
    GpuDrafting,
    /// On the GPU, for a llama-server that doesn't know how to draft.
    GpuPlain,
    /// On the CPU alone. With a GPU merely given no layers, llama.cpp still
    /// sends it the larger multiplications.
    CpuOnly,
    /// On the CPU, for a llama-server that can't be told to leave the GPU be.
    CpuPlain,
}

/// How a start failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    /// The process never ran.
    NotStarted,
    /// It ended before it was ready: it can't do what was asked of it, or
    /// doesn't know an option.
    ExitedEarly,
    TimedOut,
}

impl Attempt {
    fn first(gpu: Gpu) -> Self {
        match gpu {
            Gpu::Found => Self::GpuDrafting,
            Gpu::Unknown => Self::GpuPlain,
            Gpu::None | Gpu::Stuck => Self::CpuOnly,
        }
    }

    fn on_gpu(self) -> bool {
        matches!(self, Self::GpuDrafting | Self::GpuPlain)
    }

    /// What to try after this failed, if anything can still work.
    fn next(self, failure: Failure) -> Option<Self> {
        match (self, failure) {
            (_, Failure::NotStarted) => None,
            (Self::GpuDrafting, Failure::ExitedEarly) => Some(Self::GpuPlain),
            (Self::GpuDrafting, Failure::TimedOut) | (Self::GpuPlain, _) => Some(Self::CpuOnly),
            (Self::CpuOnly, Failure::ExitedEarly) => Some(Self::CpuPlain),
            (Self::CpuOnly, Failure::TimedOut) | (Self::CpuPlain, _) => None,
        }
    }

    /// Whether this failure may be the GPU's doing, rather than an option an
    /// older llama-server doesn't have.
    fn blames_gpu(self, failure: Failure) -> bool {
        match self {
            Self::GpuDrafting => failure == Failure::TimedOut,
            Self::GpuPlain => failure != Failure::NotStarted,
            Self::CpuOnly | Self::CpuPlain => false,
        }
    }

    /// Threads for the work left on the CPU. Once the model is on the GPU more
    /// of them don't help, and speech recognition may want them.
    fn threads(self) -> i32 {
        let most = if self.on_gpu() { 4 } else { 8 };
        crate::cpu::speech_threads().clamp(2, most)
    }
}

/// llama-server's arguments. One slot: requests come one at a time, and all of
/// them then find the prompt the last one left worked out.
fn server_args(attempt: Attempt, model: &Path, port: u16) -> Vec<String> {
    let mut args: Vec<String> = [
        "-m",
        &model.to_string_lossy(),
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "-c",
        "2048",
        "-np",
        "1",
        "-t",
        &attempt.threads().to_string(),
        "--no-webui",
        "-ngl",
        if attempt.on_gpu() { GPU_LAYERS } else { "0" },
    ]
    .map(String::from)
    .into();
    let more: &[&str] = match attempt {
        Attempt::GpuDrafting => &[
            "--spec-type",
            "ngram-simple",
            "--spec-ngram-simple-size-n",
            DRAFT_AFTER,
            "--spec-ngram-simple-size-m",
            DRAFT_TOKENS,
            "--spec-ngram-simple-min-hits",
            "1",
        ],
        Attempt::CpuOnly => &["--device", "none"],
        Attempt::GpuPlain | Attempt::CpuPlain => &[],
    };
    args.extend(more.iter().map(|arg| arg.to_string()));
    args
}

/// Whether llama-server has a GPU to run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gpu {
    Found,
    None,
    /// It couldn't say (an older llama-server, or a driver in trouble).
    Unknown,
    /// It was still looking after [`STARTUP_TIMEOUT`], so it wouldn't have
    /// started on the GPU in time either.
    Stuck,
}

/// Ask `bin` which devices it can use. The official Linux build has no GPU
/// support, and a computer may have no usable GPU: both then start on the CPU
/// as it should be used, rather than as a GPU that isn't there.
fn find_gpu(
    bin: &Path,
    pid_file: &Path,
    epoch: u64,
    deadline: Instant,
) -> std::result::Result<Gpu, Launch> {
    let spawned = server_command(bin)
        .arg("--list-devices")
        .stdout(Stdio::piped())
        .spawn();
    let Ok(mut child) = spawned else {
        return Ok(Gpu::Unknown);
    };
    let (tx, rx) = std::sync::mpsc::channel();
    if let Some(output) = child.stdout.take() {
        // Drain stdout concurrently with a hard byte cap so a verbose
        // `--list-devices` never fills the OS pipe buffer and deadlocks `wait`.
        let _ = std::thread::Builder::new()
            .name("orttaai-llama-devices".into())
            .spawn(move || {
                const MAX_OUTPUT_BYTES: u64 = 64 * 1024;
                let mut listed = String::new();
                let ok = output
                    .take(MAX_OUTPUT_BYTES)
                    .read_to_string(&mut listed)
                    .is_ok();
                let _ = tx.send(ok.then_some(listed));
            });
    } else {
        let _ = tx.send(None);
    }
    park(child, bin, pid_file, epoch)?;
    let status = loop {
        if let Some(status) = parked_exit(pid_file, epoch)? {
            break status;
        }
        if Instant::now() >= deadline {
            stop_parked(pid_file, epoch)?;
            return Ok(Gpu::Stuck);
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let remaining = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_millis(250));
    let listed = rx.recv_timeout(remaining).ok().flatten();
    Ok(match (status.success(), listed) {
        (true, Some(text)) => gpu_in(&text),
        _ => Gpu::Unknown,
    })
}

/// Read `--list-devices`: a line per device, "Vulkan0: NVIDIA … (12288 MiB,
/// 11000 MiB free)". One without memory of its own ("BLAS: Accelerate (0 MiB,
/// 0 MiB free)") runs on the CPU.
fn gpu_in(listed: &str) -> Gpu {
    let mut lines = listed
        .lines()
        .skip_while(|line| !line.trim_start().starts_with("Available devices"));
    if lines.next().is_none() {
        return Gpu::Unknown;
    }
    let has_memory = |line: &str| {
        line.rsplit_once('(')
            .and_then(|(_, memory)| memory.split_once(" MiB"))
            .and_then(|(total, _)| total.trim().parse::<u64>().ok())
            .is_some_and(|mib| mib > 0)
    };
    if lines.any(has_memory) {
        Gpu::Found
    } else {
        Gpu::None
    }
}

/// Whether GPU offload failed before with this runtime (see [`GPU_FAILED_FILE`]).
fn gpu_failed(polish: &Path) -> bool {
    std::fs::read_to_string(polish.join(GPU_FAILED_FILE))
        .is_ok_and(|s| s.lines().next().map(str::trim) == Some(LLAMA_RELEASE_TAG))
}

/// Remember that GPU offload failed, so later starts go straight to the CPU
/// instead of paying for another slow or broken GPU start.
fn mark_gpu_failed(polish: &Path, reason: &str) {
    tracing::warn!(
        "Built-in Polish engine: GPU offload failed ({reason}); using the CPU from now on"
    );
    let note = format!("{LLAMA_RELEASE_TAG}\n{reason}\n");
    if let Err(e) = std::fs::write(polish.join(GPU_FAILED_FILE), note) {
        tracing::warn!("Couldn't record the built-in Polish engine's GPU failure: {e}");
    }
}

/// Whether a GPU server that died crashed because of the GPU: before it ever
/// answered, or within [`GPU_CRASH_WINDOW`] of becoming ready.
fn crashed_on_gpu(served: bool, since_ready: Duration) -> bool {
    !served || since_ready < GPU_CRASH_WINDOW
}

/// Take a server out of service (dead, or for another model): a GPU server
/// that died soon after it started marks the GPU as failed.
fn retire(mut srv: Server) {
    let polish = polish_dir().ok();
    if srv.on_gpu && !srv.is_alive() && crashed_on_gpu(srv.served, srv.ready_at.elapsed()) {
        if let Some(dir) = &polish {
            mark_gpu_failed(dir, "llama-server exited soon after starting on the GPU");
        }
    }
    if let Some(dir) = &polish {
        remove_pid_file(&dir.join(PID_FILE), srv.child.id());
    }
    drop(srv);
}

/// A request to the server on `port` answered.
fn note_served(port: u16) {
    if let Slot::Ready(srv) = &mut lock_state().slot {
        if srv.port == port {
            srv.served = true;
        }
    }
}

/// A request to the server on `port` failed: if the server died, it's retired
/// now, so the next request starts a fresh one (on the CPU when the GPU took
/// it down).
fn note_failed(port: u16) {
    let mut st = lock_state();
    let dead = match &mut st.slot {
        Slot::Ready(srv) => srv.port == port && !srv.is_alive(),
        _ => false,
    };
    if dead {
        if let Slot::Ready(srv) = std::mem::replace(&mut st.slot, Slot::Idle) {
            retire(srv);
        }
    }
}

/// Why a start didn't produce a server.
enum Launch {
    /// [`shutdown`] stopped it.
    Stopped,
    Failed(Failure, String),
}

/// Resets the slot when a start ends without a server (failure, stop, or a
/// panic), stopping a child still parked there, and wakes the waiters.
struct StartGuard {
    epoch: u64,
}

impl Drop for StartGuard {
    fn drop(&mut self) {
        let mut st = lock_state();
        if st.epoch == self.epoch && matches!(st.slot, Slot::Starting(_)) {
            if let Slot::Starting(Some(child)) = std::mem::replace(&mut st.slot, Slot::Idle) {
                if let Some(f) = polish_file(PID_FILE) {
                    remove_pid_file(&f, child.id());
                }
                stop_child(child);
            }
        }
        drop(st);
        state().1.notify_all();
    }
}

/// Put a child this start spawned in the slot, so [`shutdown`] can stop it, and
/// record its pid.
fn park(child: Child, bin: &Path, pid_file: &Path, epoch: u64) -> std::result::Result<(), Launch> {
    // Windows: dies with the app however the app ends.
    #[cfg(windows)]
    job::adopt(&child);
    let mut st = lock_state();
    if st.epoch != epoch {
        drop(st);
        stop_child(child);
        return Err(Launch::Stopped);
    }
    write_pid_file(pid_file, child.id(), bin);
    st.slot = Slot::Starting(Some(child));
    drop(st);
    // `shutdown` may be waiting for the child to be parked.
    state().1.notify_all();
    Ok(())
}

/// How the parked child ended; `None` while it runs.
fn parked_exit(pid_file: &Path, epoch: u64) -> std::result::Result<Option<ExitStatus>, Launch> {
    let mut st = lock_state();
    if st.epoch != epoch {
        return Err(Launch::Stopped);
    }
    let Slot::Starting(Some(child)) = &mut st.slot else {
        return Ok(None);
    };
    let Ok(Some(status)) = child.try_wait() else {
        return Ok(None);
    };
    remove_pid_file(pid_file, child.id());
    st.slot = Slot::Starting(None);
    Ok(Some(status))
}

/// Stop the parked child.
fn stop_parked(pid_file: &Path, epoch: u64) -> std::result::Result<(), Launch> {
    let mut st = lock_state();
    if st.epoch != epoch {
        return Err(Launch::Stopped);
    }
    if let Slot::Starting(Some(child)) = std::mem::replace(&mut st.slot, Slot::Starting(None)) {
        remove_pid_file(pid_file, child.id());
        stop_child(child);
    }
    Ok(())
}

/// Spawn llama-server as `attempt` says and wait for `/health`. The child is
/// parked in the slot and the lock is only taken for moments, never across the
/// wait. On success the server is installed as ready.
fn launch(
    bin: &Path,
    model: &Path,
    pid_file: &Path,
    attempt: Attempt,
    epoch: u64,
    deadline: Instant,
) -> std::result::Result<u16, Launch> {
    if Instant::now() >= deadline {
        return Err(Launch::Failed(
            Failure::TimedOut,
            "Built-in Polish engine timed out before starting".into(),
        ));
    }
    let port = free_loopback_port()
        .map_err(|e| Launch::Failed(Failure::NotStarted, super::error_text(&e)))?;
    let child = server_command(bin)
        .args(server_args(attempt, model, port))
        .spawn()
        .map_err(|e| {
            let reason = format!("Couldn't start built-in Polish engine: {e}");
            Launch::Failed(Failure::NotStarted, reason)
        })?;
    park(child, bin, pid_file, epoch)?;

    let agent = ureq::Agent::new_with_config(
        ureq::config::Config::builder()
            .timeout_global(Some(Duration::from_millis(500)))
            .http_status_as_error(false)
            .build(),
    );
    let url = format!("http://127.0.0.1:{port}/health");
    loop {
        if let Some(status) = parked_exit(pid_file, epoch)? {
            return Err(Launch::Failed(
                Failure::ExitedEarly,
                format!("Built-in Polish engine exited early ({status})"),
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            stop_parked(pid_file, epoch)?;
            return Err(Launch::Failed(
                Failure::TimedOut,
                "Built-in Polish engine timed out while loading model".into(),
            ));
        }
        let probe_timeout = left.min(Duration::from_millis(500));
        let healthy = agent
            .get(&url)
            .config()
            .timeout_global(Some(probe_timeout))
            .build()
            .call()
            .is_ok_and(|resp| resp.status().as_u16() == 200);
        if healthy {
            let mut st = lock_state();
            if st.epoch != epoch {
                return Err(Launch::Stopped);
            }
            let Slot::Starting(Some(child)) = std::mem::replace(&mut st.slot, Slot::Idle) else {
                return Err(Launch::Stopped);
            };
            st.slot = Slot::Ready(Server {
                child,
                port,
                model_path: model.to_path_buf(),
                on_gpu: attempt.on_gpu(),
                ready_at: Instant::now(),
                served: false,
            });
            return Ok(port);
        }
        if Instant::now() >= deadline {
            stop_parked(pid_file, epoch)?;
            return Err(Launch::Failed(
                Failure::TimedOut,
                "Built-in Polish engine timed out while loading model".into(),
            ));
        }
        std::thread::sleep(
            Duration::from_millis(40).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

/// The port of a ready built-in llama-server, started on first use. A caller
/// that finds another one starting it waits for that (at most `wait`) rather
/// than starting a second. A start that fails is reported as
/// [`CoreError::LlmUnavailable`], so polish falls back at once and its circuit
/// breaker backs off instead of retrying the start on every dictation.
#[cfg(test)]
fn ensure_running(wait: Duration) -> Result<u16> {
    ensure_running_until(Instant::now() + wait)
}

fn ensure_running_until(deadline: Instant) -> Result<u16> {
    let model = model_path()
        .map_err(|e| CoreError::LlmUnavailable(format!("Built-in Polish engine: {e}")))?;
    let mut st = lock_state();
    let epoch = loop {
        enum Next {
            Use(u16),
            Retire,
            Wait,
            Start,
        }
        let next = match &mut st.slot {
            Slot::Ready(srv) => {
                if srv.model_path == model && srv.is_alive() {
                    Next::Use(srv.port)
                } else {
                    Next::Retire
                }
            }
            Slot::Starting(_) => Next::Wait,
            Slot::Idle => Next::Start,
        };
        match next {
            Next::Use(port) => return Ok(port),
            Next::Retire => {
                if let Slot::Ready(srv) = std::mem::replace(&mut st.slot, Slot::Idle) {
                    retire(srv);
                }
            }
            Next::Wait => {
                let now = Instant::now();
                if now >= deadline {
                    return Err(CoreError::Llm(
                        "Built-in Polish engine is still starting (timed out waiting for it)"
                            .into(),
                    ));
                }
                st = wait_state(st, deadline - now);
            }
            Next::Start => {
                if !model.is_file() {
                    return Err(CoreError::LlmUnavailable(
                        "OrttaKey Polish Pro v3 isn't downloaded yet.".into(),
                    ));
                }
                st.epoch += 1;
                st.slot = Slot::Starting(None);
                break st.epoch;
            }
        }
    };
    // Before spawning, stop a server an earlier session left behind (still
    // under the lock: this session runs none of its own now).
    let polish = polish_dir();
    if let Ok(dir) = &polish {
        reap_stale(&dir.join(PID_FILE));
    }
    drop(st);
    // From here on, a start that ends without a server resets the slot.
    let guard = StartGuard { epoch };
    let polish =
        polish.map_err(|e| CoreError::LlmUnavailable(format!("Built-in Polish engine: {e}")))?;
    let pid_file = polish.join(PID_FILE);
    let Some(bin) = find_server_binary() else {
        return Err(CoreError::LlmUnavailable(
            "Built-in Polish runtime isn't downloaded yet.".into(),
        ));
    };

    // Full GPU offload when there is a GPU (Vulkan on Windows / Metal on
    // macOS), otherwise the CPU. If the GPU fails or is too slow to start and
    // the CPU then works, remember that and go straight to the CPU next time.
    let stopped =
        || CoreError::LlmUnavailable("Built-in Polish engine was stopped while starting.".into());
    let gpu = if gpu_failed(&polish) {
        Gpu::None
    } else {
        let probe_deadline = deadline.min(Instant::now() + STARTUP_TIMEOUT);
        find_gpu(&bin, &pid_file, epoch, probe_deadline).map_err(|_| stopped())?
    };
    let mut attempt = Attempt::first(gpu);
    let mut gpu_problem = (gpu == Gpu::Stuck).then(|| String::from("timed out looking for a GPU"));
    let last_err = loop {
        if Instant::now() >= deadline {
            break "Built-in Polish engine timed out while starting".into();
        }
        let attempt_deadline = deadline.min(Instant::now() + STARTUP_TIMEOUT);
        match launch(&bin, &model, &pid_file, attempt, epoch, attempt_deadline) {
            Ok(port) => {
                tracing::info!("Built-in Polish engine ready on 127.0.0.1:{port} ({attempt:?})");
                if let Some(reason) = gpu_problem.filter(|_| !attempt.on_gpu()) {
                    mark_gpu_failed(&polish, &reason);
                }
                drop(guard);
                return Ok(port);
            }
            Err(Launch::Stopped) => return Err(stopped()),
            Err(Launch::Failed(failure, reason)) => {
                tracing::warn!("Built-in Polish engine failed to start ({attempt:?}): {reason}");
                let next = attempt.next(failure);
                if attempt.blames_gpu(failure) {
                    gpu_problem = Some(reason.clone());
                }
                match next {
                    Some(next) => attempt = next,
                    None => break reason,
                }
            }
        }
    };
    drop(guard);
    Err(CoreError::LlmUnavailable(format!(
        "Built-in Polish engine couldn't start: {last_err}"
    )))
}

// ---- Requests --------------------------------------------------------------

/// One connection to llama-server, kept open between requests.
#[cfg(feature = "ollama")]
fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(ureq::Agent::new_with_defaults)
}

/// POST `body` to the server on `port` and read its JSON answer.
///
/// llama-server closes a connection it hasn't heard from for five seconds. A
/// request sent in that very moment fails without an answer, though the server
/// is fine, so it's sent once more on a connection of its own.
#[cfg(feature = "ollama")]
fn post(
    port: u16,
    path: &str,
    body: &serde_json::Value,
    timeout: Duration,
) -> std::result::Result<serde_json::Value, ureq::Error> {
    let url = format!("http://127.0.0.1:{port}{path}");
    let deadline = Instant::now() + timeout;
    let send = |agent: &ureq::Agent, left: Duration| {
        let request = agent.post(&url).config().timeout_global(Some(left)).build();
        request.send_json(body)?.body_mut().read_json()
    };
    match send(agent(), timeout) {
        Err(e) if is_dropped_connection(&e) => {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(e);
            }
            send(&ureq::Agent::new_with_defaults(), left)
        }
        answer => answer,
    }
}

#[cfg(feature = "ollama")]
fn is_dropped_connection(e: &ureq::Error) -> bool {
    use std::io::ErrorKind;
    matches!(e, ureq::Error::Io(io) if matches!(
        io.kind(),
        ErrorKind::ConnectionReset
            | ErrorKind::ConnectionAborted
            | ErrorKind::BrokenPipe
            | ErrorKind::NotConnected
            | ErrorKind::UnexpectedEof
    ))
}

/// [`post`] to the built-in server, started first if it isn't running.
/// One absolute deadline governs startup, waiting and the HTTP request.
#[cfg(feature = "ollama")]
fn ask(path: &str, body: &serde_json::Value, timeout: Duration) -> Result<serde_json::Value> {
    let deadline = Instant::now() + timeout;
    let port = ensure_running_until(deadline)?;
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(CoreError::Llm(
            "Built-in Polish request failed: timed out".into(),
        ));
    }
    match post(port, path, body, left) {
        Ok(json) => {
            note_served(port);
            Ok(json)
        }
        Err(e) => {
            note_failed(port);
            Err(CoreError::Llm(format!(
                "Built-in Polish request failed: {e}"
            )))
        }
    }
}

/// Whether a `/completion` response stopped at `n_predict` (supports both
/// current `stop_type: "limit"` and legacy `stopped_limit: true` servers).
#[cfg(any(test, feature = "ollama"))]
fn completion_truncated(json: &serde_json::Value) -> bool {
    json["stop_type"] == "limit" || json["stopped_limit"].as_bool() == Some(true)
}

/// A `/completion` request: always the likeliest token, in the one slot, where
/// the start it shares with the last prompt is already worked out.
#[cfg(feature = "ollama")]
fn completion_body(req: &GenerateRequest, opts: &ChatOptions) -> serde_json::Value {
    serde_json::json!({
        "prompt": req.prompt,
        "n_predict": opts.max_tokens.unwrap_or(256),
        "temperature": opts.temperature.unwrap_or(0.0),
        "top_k": 1,
        "top_p": 1.0,
        "repeat_penalty": 1.0,
        "stop": req.stop,
        "id_slot": 0,
        "cache_prompt": true,
        "add_special": false,
        "parse_special": true,
    })
}

// ---- Stale servers from an earlier session ---------------------------------

fn write_pid_file(path: &Path, pid: u32, bin: &Path) {
    let text = format!("{pid}\n{}\n{}\n", bin.to_string_lossy(), std::process::id());
    if let Err(e) = std::fs::write(path, text) {
        tracing::warn!("Couldn't record the built-in Polish engine's pid: {e}");
    }
}

/// What a PID file names: the server's pid, its binary, and the pid of the
/// app that started it.
#[derive(Debug, PartialEq)]
struct PidRecord {
    pid: u32,
    bin: PathBuf,
    owner: u32,
}

fn read_pid_file(path: &Path) -> Option<PidRecord> {
    parse_pid_record(&std::fs::read_to_string(path).ok()?)
}

fn parse_pid_record(text: &str) -> Option<PidRecord> {
    let mut lines = text.lines();
    let pid = lines.next()?.trim().parse().ok()?;
    let bin = PathBuf::from(lines.next()?);
    let owner = lines.next()?.trim().parse().ok()?;
    (pid != 0 && !bin.as_os_str().is_empty()).then_some(PidRecord { pid, bin, owner })
}

/// Remove the PID file when it still names `pid`.
fn remove_pid_file(path: &Path, pid: u32) {
    if read_pid_file(path).is_some_and(|r| r.pid == pid) {
        let _ = std::fs::remove_file(path);
    }
}

/// Stop the llama-server a PID file names when an earlier session left it
/// running: the app that started it is gone, and the process still runs the
/// same llama-server binary. Anything else with that pid (a recycled pid, a
/// server another running instance owns) is left alone. Returns whether it
/// stopped one. Called only while this session runs no server of its own.
fn reap_stale(pid_file: &Path) -> bool {
    let Some(record) = read_pid_file(pid_file) else {
        let _ = std::fs::remove_file(pid_file);
        return false;
    };
    let me = std::process::id();
    if record.owner != me && process_alive(record.owner) {
        return false;
    }
    let killed = record.pid != me && kill_if_server(record.pid, &record.bin);
    if killed {
        tracing::info!(
            "Stopped a built-in Polish engine an earlier session left running (pid {})",
            record.pid
        );
    }
    let _ = std::fs::remove_file(pid_file);
    killed
}

/// Whether the running process image `image` is the llama-server binary
/// `bin` recorded when it was started.
fn is_server_image(image: &Path, bin: &Path) -> bool {
    let named_server = |p: &Path| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.eq_ignore_ascii_case(server_exe_name()))
    };
    if !named_server(image) || !named_server(bin) {
        return false;
    }
    let same = if cfg!(windows) {
        image
            .to_string_lossy()
            .eq_ignore_ascii_case(&bin.to_string_lossy())
    } else {
        image == bin
    };
    same || matches!(
        (std::fs::canonicalize(image), std::fs::canonicalize(bin)),
        (Ok(a), Ok(b)) if a == b
    )
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw <= 0 {
        return false;
    }
    // SAFETY: signal 0 only checks that the process exists.
    let res = unsafe { libc::kill(raw, 0) };
    res == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Kill `pid` when it still runs the llama-server binary `bin`.
#[cfg(unix)]
fn kill_if_server(pid: u32, bin: &Path) -> bool {
    let Ok(raw) = libc::pid_t::try_from(pid) else {
        return false;
    };
    if raw <= 1 {
        return false;
    }
    if !process_image(pid).is_some_and(|image| is_server_image(&image, bin)) {
        return false;
    }
    // SAFETY: a positive pid just verified to run our llama-server binary.
    unsafe { libc::kill(raw, libc::SIGKILL) == 0 }
}

/// The executable a process runs.
#[cfg(target_os = "linux")]
fn process_image(pid: u32) -> Option<PathBuf> {
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    let link = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let bytes = link.as_os_str().as_bytes();
    // A binary replaced since it started reads "<path> (deleted)".
    let bytes = bytes.strip_suffix(b" (deleted)").unwrap_or(bytes);
    Some(PathBuf::from(std::ffi::OsString::from_vec(bytes.to_vec())))
}

/// The executable a process runs (as started: llama-server is started by its
/// full path).
#[cfg(all(unix, not(target_os = "linux")))]
fn process_image(pid: u32) -> Option<PathBuf> {
    let out = Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then(|| PathBuf::from(text))
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: the handle is checked before use and closed after.
    unsafe {
        let process = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if process.is_null() {
            return false;
        }
        let running = WaitForSingleObject(process, 0) == WAIT_TIMEOUT;
        CloseHandle(process);
        running
    }
}

/// Kill `pid` when it still runs the llama-server binary `bin`.
#[cfg(windows)]
fn kill_if_server(pid: u32, bin: &Path) -> bool {
    use std::os::windows::ffi::OsStringExt;
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, TerminateProcess, WaitForSingleObject,
        PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        PROCESS_TERMINATE,
    };
    if pid == 0 {
        return false;
    }
    // SAFETY: the handle is checked before use and closed after; the name
    // buffer outlives the call that fills it.
    unsafe {
        let process = OpenProcess(
            PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
            0,
            pid,
        );
        if process.is_null() {
            return false;
        }
        let mut name = vec![0u16; 32_768];
        let mut len = name.len() as u32;
        let named =
            QueryFullProcessImageNameW(process, PROCESS_NAME_WIN32, name.as_mut_ptr(), &mut len)
                != 0;
        let image = PathBuf::from(std::ffi::OsString::from_wide(
            &name[..(len as usize).min(name.len())],
        ));
        let killed = named && is_server_image(&image, bin) && TerminateProcess(process, 1) != 0;
        if killed {
            // Let it go before a new server starts on the same model.
            let _ = WaitForSingleObject(process, 2_000);
        }
        CloseHandle(process);
        killed
    }
}

#[cfg(windows)]
mod job {
    //! One Job Object for the whole app, set to kill what's in it when it
    //! closes. Windows closes it when the app ends in any way (quit, crash,
    //! Task Manager, the updater's `std::process::exit`), taking llama-server
    //! along.
    use std::os::windows::io::AsRawHandle;
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_BASIC_LIMIT_INFORMATION,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };

    fn job() -> Option<HANDLE> {
        // Kept as an address: a raw handle isn't `Sync`.
        static JOB: OnceLock<usize> = OnceLock::new();
        let raw = *JOB.get_or_init(|| {
            let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
                BasicLimitInformation: JOBOBJECT_BASIC_LIMIT_INFORMATION {
                    LimitFlags: JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
                    ..Default::default()
                },
                ..Default::default()
            };
            // SAFETY: the handle is checked and closed on failure; `info`
            // outlives the call that reads it.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return 0;
                }
                let set = SetInformationJobObject(
                    job,
                    JobObjectExtendedLimitInformation,
                    std::ptr::from_ref(&info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                );
                if set == 0 {
                    CloseHandle(job);
                    return 0;
                }
                job as usize
            }
        });
        (raw != 0).then_some(raw as HANDLE)
    }

    /// Put `child` in the app's job, so it dies with the app.
    pub(super) fn adopt(child: &std::process::Child) {
        let Some(job) = job() else {
            tracing::warn!("Couldn't create a job object for the built-in Polish engine");
            return;
        };
        // SAFETY: both handles are valid for the duration of the call.
        if unsafe { AssignProcessToJobObject(job, child.as_raw_handle()) } == 0 {
            tracing::warn!(
                "Couldn't tie the built-in Polish engine to Orttaai's lifetime: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// [`LlmClient`] backed by Orttaai's built-in `llama-server` running
/// `orttakey-polish-pro-v3-q4_k_m.gguf` locally with zero external dependencies.
#[derive(Debug, Clone, Default)]
pub struct EmbeddedLlamaClient;

impl EmbeddedLlamaClient {
    pub fn new() -> Self {
        Self
    }
}

impl LlmClient for EmbeddedLlamaClient {
    fn provider_name(&self) -> &str {
        "embedded"
    }

    fn endpoint(&self) -> &str {
        "built-in"
    }

    fn list_models(&self) -> Result<Vec<LlmModel>> {
        if is_installed() {
            Ok(vec![LlmModel {
                name: POLISH_V3_MODEL_NAME.into(),
                size: Some(catalog::POLISH_PRO_V3_BYTES),
                embedding: false,
            }])
        } else {
            Ok(Vec::new())
        }
    }

    fn health(&self) -> LlmHealth {
        match self.list_models() {
            Ok(models) => LlmHealth::reachable("Built-in", models),
            Err(e) => LlmHealth::unreachable("Built-in", &e),
        }
    }

    #[cfg(feature = "ollama")]
    fn generate(&self, req: &GenerateRequest, opts: &ChatOptions) -> Result<String> {
        let timeout = Duration::from_millis(opts.timeout_ms.unwrap_or(8_000));
        let json = ask("/completion", &completion_body(req, opts), timeout)?;
        if req.whole_answer && completion_truncated(&json) {
            return Err(super::cut_short());
        }
        Ok(json["content"].as_str().unwrap_or_default().to_string())
    }

    #[cfg(not(feature = "ollama"))]
    fn generate(&self, _req: &GenerateRequest, _opts: &ChatOptions) -> Result<String> {
        Err(CoreError::NotImplemented("embedded llama HTTP"))
    }

    #[cfg(feature = "ollama")]
    fn chat(
        &self,
        messages: &[ChatMessage],
        opts: &ChatOptions,
        mut on_delta: Option<&mut dyn FnMut(ChatDelta)>,
    ) -> Result<ChatReply> {
        let timeout = Duration::from_millis(opts.timeout_ms.unwrap_or(15_000));
        let body = serde_json::json!({
            "model": POLISH_V3_MODEL_NAME,
            "messages": messages,
            "temperature": opts.temperature.unwrap_or(0.0),
            "max_tokens": opts.max_tokens.unwrap_or(256),
            "stream": false,
        });
        let json = ask("/v1/chat/completions", &body, timeout)?;
        let content = json["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        if let Some(cb) = on_delta.as_mut() {
            if !content.is_empty() {
                cb(ChatDelta::Content(content.clone()));
            }
        }
        Ok(ChatReply {
            content,
            reasoning: None,
        })
    }

    #[cfg(not(feature = "ollama"))]
    fn chat(
        &self,
        _messages: &[ChatMessage],
        _opts: &ChatOptions,
        _on_delta: Option<&mut dyn FnMut(ChatDelta)>,
    ) -> Result<ChatReply> {
        Err(CoreError::NotImplemented("embedded llama HTTP"))
    }

    fn embed(&self, _model: &str, _inputs: &[String]) -> Result<Vec<Vec<f32>>> {
        Err(CoreError::NotImplemented("embedded llama embeddings"))
    }

    #[cfg(feature = "models")]
    fn pull_model(&self, model: &str, on_progress: &mut dyn FnMut(PullProgress)) -> Result<()> {
        let cancel = AtomicBool::new(false);
        download(&cancel, |completed, total, status| {
            on_progress(PullProgress {
                model: model.into(),
                status: status.into(),
                completed: Some(completed),
                total: Some(total),
            });
        })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_name_matches_catalog_v3_detector() {
        assert!(catalog::is_polish_pro_v3_model(POLISH_V3_MODEL_NAME));
        assert!(completion_truncated(
            &serde_json::json!({ "stop_type": "limit" })
        ));
        assert!(completion_truncated(
            &serde_json::json!({ "stopped_limit": true })
        ));
        assert!(!completion_truncated(
            &serde_json::json!({ "stop_type": "eos", "stopped_limit": false })
        ));
        assert!(!completion_truncated(
            &serde_json::json!({ "stop_type": "word" })
        ));
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orttaai-embedded-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_gpu_failure_is_remembered_for_this_runtime_only() {
        let dir = temp_dir("gpu");
        assert!(!gpu_failed(&dir));
        mark_gpu_failed(&dir, "Built-in Polish engine timed out while loading model");
        assert!(gpu_failed(&dir));
        // Another llama.cpp release tries the GPU again.
        std::fs::write(dir.join(GPU_FAILED_FILE), "b1\nold driver\n").unwrap();
        assert!(!gpu_failed(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_failed_start_falls_back_to_one_that_can_work() {
        use Attempt::*;
        use Failure::*;
        /// The attempts made, and whether the GPU is to blame, when each ends
        /// as `fails` says (`None`: it works).
        fn run(gpu: Gpu, fails: impl Fn(Attempt) -> Option<Failure>) -> (Vec<Attempt>, bool) {
            let mut tried = vec![Attempt::first(gpu)];
            let mut gpu_to_blame = false;
            loop {
                let attempt = *tried.last().unwrap();
                let Some(failure) = fails(attempt) else {
                    return (tried, gpu_to_blame && !attempt.on_gpu());
                };
                gpu_to_blame |= attempt.blames_gpu(failure);
                match attempt.next(failure) {
                    Some(next) => tried.push(next),
                    None => return (tried, false),
                }
            }
        }

        assert_eq!(run(Gpu::Found, |_| None), (vec![GpuDrafting], false));
        assert_eq!(run(Gpu::None, |_| None), (vec![CpuOnly], false));
        assert_eq!(run(Gpu::Stuck, |_| None), (vec![CpuOnly], false));
        // An older llama-server that can't draft keeps the GPU.
        assert_eq!(
            run(Gpu::Found, |a| (a == GpuDrafting).then_some(ExitedEarly)),
            (vec![GpuDrafting, GpuPlain], false)
        );
        // One so old that it can't list devices either.
        assert_eq!(run(Gpu::Unknown, |_| None), (vec![GpuPlain], false));
        assert_eq!(
            run(Gpu::Unknown, |a| (a != CpuPlain).then_some(ExitedEarly)),
            (vec![GpuPlain, CpuOnly, CpuPlain], true)
        );
        // A GPU that doesn't work is remembered once the CPU does...
        assert_eq!(
            run(Gpu::Found, |a| a.on_gpu().then_some(ExitedEarly)),
            (vec![GpuDrafting, GpuPlain, CpuOnly], true)
        );
        assert_eq!(
            run(Gpu::Found, |a| a.on_gpu().then_some(TimedOut)),
            (vec![GpuDrafting, CpuOnly], true)
        );
        // ...but not when nothing works: then it isn't the GPU (a damaged
        // model, say). Nor is a binary that won't run at all.
        assert_eq!(
            run(Gpu::Found, |_| Some(ExitedEarly)),
            (vec![GpuDrafting, GpuPlain, CpuOnly, CpuPlain], false)
        );
        assert_eq!(
            run(Gpu::Found, |_| Some(NotStarted)),
            (vec![GpuDrafting], false)
        );
    }

    #[test]
    fn llama_server_is_started_for_the_device_it_runs_on() {
        let args = |attempt: Attempt| server_args(attempt, Path::new("/m.gguf"), 4242).join(" ");
        for attempt in [
            Attempt::GpuDrafting,
            Attempt::GpuPlain,
            Attempt::CpuOnly,
            Attempt::CpuPlain,
        ] {
            let args = args(attempt);
            assert!(args.starts_with("-m /m.gguf --host 127.0.0.1 --port 4242 "));
            assert!(args.contains(" -np 1 "), "{args}");
            assert_eq!(args.contains("-ngl 99"), attempt.on_gpu(), "{args}");
            assert_eq!(args.contains("-ngl 0"), !attempt.on_gpu(), "{args}");
            assert_eq!(
                args.contains("--spec-type ngram-simple"),
                attempt == Attempt::GpuDrafting,
                "{args}"
            );
            assert_eq!(
                args.contains("--device none"),
                attempt == Attempt::CpuOnly,
                "{args}"
            );
            assert!((2..=8).contains(&attempt.threads()));
        }
    }

    #[test]
    fn gpus_are_told_from_the_device_list() {
        for (listed, gpu) in [
            (
                "Available devices:\n  Vulkan0: Intel(R) Arc(TM) Graphics (16210 MiB, 15000 MiB free)\n",
                Gpu::Found,
            ),
            (
                "Available devices:\r\n  Vulkan0: NVIDIA GeForce RTX 3060 (12288 MiB, 11000 MiB free)\r\n",
                Gpu::Found,
            ),
            (
                "Available devices:\n  BLAS: Accelerate (0 MiB, 0 MiB free)\n  MTL0: Apple M5 Max (110100 MiB, 110100 MiB free)\n",
                Gpu::Found,
            ),
            (
                "Available devices:\n  BLAS: Accelerate (0 MiB, 0 MiB free)\n",
                Gpu::None,
            ),
            ("Available devices:\n", Gpu::None),
            ("load_backend: loaded CPU backend\nAvailable devices:\n", Gpu::None),
            ("", Gpu::Unknown),
            ("error: invalid argument: --list-devices\n", Gpu::Unknown),
        ] {
            assert_eq!(gpu_in(listed), gpu, "{listed}");
        }
    }

    #[cfg(feature = "ollama")]
    #[test]
    fn completions_are_greedy_and_reuse_the_prompt() {
        let req = GenerateRequest::raw("<|im_start|>x", &["<|im_end|>"]);
        let opts = ChatOptions {
            max_tokens: Some(54),
            ..ChatOptions::model("m")
        };
        let body = completion_body(&req, &opts);
        for (key, value) in [
            ("id_slot", serde_json::json!(0)),
            ("cache_prompt", serde_json::json!(true)),
            ("temperature", serde_json::json!(0.0)),
            ("top_k", serde_json::json!(1)),
            ("top_p", serde_json::json!(1.0)),
            ("repeat_penalty", serde_json::json!(1.0)),
            ("n_predict", serde_json::json!(54)),
            ("stop", serde_json::json!(["<|im_end|>"])),
        ] {
            assert_eq!(body[key], value, "{key}");
        }
    }

    /// Answers each connection's requests as `answers` says: `true` answers,
    /// `false` hangs up without a word. Returns the port and how many
    /// connections were made.
    #[cfg(feature = "ollama")]
    fn flaky_server(
        answers: Vec<Vec<bool>>,
    ) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let connections = std::sync::Arc::new(AtomicUsize::new(0));
        let count = connections.clone();
        std::thread::spawn(move || {
            for (stream, answers) in listener.incoming().zip(answers) {
                let Ok(mut stream) = stream else { return };
                count.fetch_add(1, Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                for answer in answers {
                    let mut length = 0;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 {
                            break;
                        }
                        if line == "\r\n" {
                            break;
                        }
                        let line = line.to_ascii_lowercase();
                        if let Some(n) = line.strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    let _ = reader.read_exact(&mut body);
                    if !answer {
                        break;
                    }
                    let json = r#"{"content":"ok"}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{json}",
                        json.len()
                    );
                }
            }
        });
        (port, connections)
    }

    #[cfg(feature = "ollama")]
    #[test]
    fn requests_share_a_connection_and_outlive_a_dropped_one() {
        use std::sync::atomic::Ordering;
        let body = serde_json::json!({"prompt": "x"});
        let ask = |port| post(port, "/completion", &body, Duration::from_secs(5));

        let (port, connections) = flaky_server(vec![vec![true, true, true]]);
        for _ in 0..3 {
            assert_eq!(ask(port).unwrap()["content"], "ok");
        }
        assert_eq!(connections.load(Ordering::SeqCst), 1);

        // The server hangs up on the second request: it's asked again, once,
        // on a new connection.
        let (port, connections) = flaky_server(vec![vec![true, false], vec![true]]);
        assert_eq!(ask(port).unwrap()["content"], "ok");
        assert_eq!(ask(port).unwrap()["content"], "ok");
        assert_eq!(connections.load(Ordering::SeqCst), 2);

        // One that always hangs up is an error, not a loop.
        let (port, connections) = flaky_server(vec![vec![false], vec![false], vec![true]]);
        assert!(ask(port).is_err());
        assert_eq!(connections.load(Ordering::SeqCst), 2);
    }

    #[cfg(feature = "ollama")]
    #[test]
    fn a_request_over_time_reads_as_a_timeout() {
        // Accepts, and never answers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = Instant::now();
        let e = post(
            port,
            "/completion",
            &serde_json::json!({}),
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2));
        let e = CoreError::Llm(format!("Built-in Polish request failed: {e}"));
        assert_eq!(
            crate::llm::classify_error(&e),
            crate::llm::LlmFailure::Timeout,
            "{e}"
        );
    }

    #[test]
    fn a_gpu_server_that_dies_soon_or_unused_counts_as_a_gpu_crash() {
        assert!(crashed_on_gpu(false, Duration::from_secs(3_600)));
        assert!(crashed_on_gpu(true, Duration::from_secs(5)));
        assert!(!crashed_on_gpu(
            true,
            GPU_CRASH_WINDOW + Duration::from_secs(1)
        ));
    }

    #[test]
    fn pid_records_round_trip_and_reject_garbage() {
        let dir = temp_dir("pidfile");
        let file = dir.join(PID_FILE);
        let bin = dir.join(server_exe_name());
        write_pid_file(&file, 4242, &bin);
        assert_eq!(
            read_pid_file(&file),
            Some(PidRecord {
                pid: 4242,
                bin: bin.clone(),
                owner: std::process::id(),
            })
        );
        // Only the server it names removes it.
        remove_pid_file(&file, 4243);
        assert!(file.is_file());
        remove_pid_file(&file, 4242);
        assert!(!file.is_file());
        assert_eq!(parse_pid_record(""), None);
        assert_eq!(parse_pid_record("0\n/x/llama-server\n1\n"), None);
        assert_eq!(parse_pid_record("12\n/x/llama-server\n"), None);
        assert_eq!(parse_pid_record("abc\n/x/llama-server\n1\n"), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_the_recorded_llama_server_binary_matches() {
        let dir = temp_dir("image");
        let bin = dir.join(server_exe_name());
        assert!(is_server_image(&bin, &bin));
        // Another binary, or another llama-server elsewhere, isn't ours.
        assert!(!is_server_image(&dir.join("sleep"), &bin));
        assert!(!is_server_image(
            &dir.join("other").join(server_exe_name()),
            &bin
        ));
        // A recorded binary that isn't a llama-server never matches.
        let sleep = dir.join("sleep");
        assert!(!is_server_image(&sleep, &sleep));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A process named llama-server (a copy of `sleep`), as a crashed session
    /// would have left one.
    #[cfg(unix)]
    fn fake_server(dir: &Path) -> (PathBuf, std::process::Child) {
        let sleep = ["/bin/sleep", "/usr/bin/sleep"]
            .into_iter()
            .map(PathBuf::from)
            .find(|p| p.is_file())
            .expect("a sleep binary");
        let bin = dir.join(server_exe_name());
        // Linux names a process by its binary, so it's a copy. macOS kills a
        // copied system binary (its signature), but names a process as it
        // was started, so a link will do.
        #[cfg(target_os = "linux")]
        std::fs::copy(&sleep, &bin).unwrap();
        #[cfg(not(target_os = "linux"))]
        std::os::unix::fs::symlink(&sleep, &bin).unwrap();
        let child = Command::new(&bin).arg("30").spawn().unwrap();
        (bin, child)
    }

    #[cfg(unix)]
    fn still_running(child: &mut std::process::Child) -> bool {
        // Give a kill a moment to land.
        for _ in 0..50 {
            if child.try_wait().unwrap().is_some() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        true
    }

    #[cfg(unix)]
    #[test]
    fn a_server_an_earlier_session_left_running_is_stopped() {
        let dir = temp_dir("reap");
        let (bin, mut child) = fake_server(&dir);
        let file = dir.join(PID_FILE);
        // The app that started it is gone: a finished process's pid.
        let mut gone = Command::new("true").spawn().unwrap();
        let gone_pid = gone.id();
        gone.wait().unwrap();
        std::fs::write(
            &file,
            format!("{}\n{}\n{gone_pid}\n", child.id(), bin.display()),
        )
        .unwrap();
        assert!(reap_stale(&file));
        assert!(!still_running(&mut child));
        assert!(!file.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn unrelated_or_still_owned_processes_are_left_alone() {
        let dir = temp_dir("spare");
        let (bin, mut server) = fake_server(&dir);
        let file = dir.join(PID_FILE);

        // A server another running instance owns (its app is alive).
        let mut owner = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(
            &file,
            format!("{}\n{}\n{}\n", server.id(), bin.display(), owner.id()),
        )
        .unwrap();
        assert!(!reap_stale(&file));
        assert!(still_running(&mut server));

        // A recycled pid: the process runs something else.
        let mut other = Command::new("sleep").arg("30").spawn().unwrap();
        std::fs::write(
            &file,
            format!(
                "{}\n{}\n{}\n",
                other.id(),
                bin.display(),
                std::process::id()
            ),
        )
        .unwrap();
        assert!(!reap_stale(&file));
        assert!(still_running(&mut other));
        assert!(!file.exists());

        for child in [&mut server, &mut owner, &mut other] {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live lifecycle check with a real `llama-server` (no network): first
    /// requests made together start one server, `shutdown` stops it (and a
    /// start in progress), and no process is left running. Point
    /// `ORTTAAI_DATA_DIR` at a scratch folder (the PID file and any GPU marker
    /// go there):
    /// `ORTTAAI_DATA_DIR=… ORTTAAI_LLAMA_SERVER=$(which llama-server) ORTTAAI_POLISH_V3_GGUF=… cargo test -p orttaai-core --features full embedded_lifecycle_live -- --ignored --nocapture`
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn embedded_lifecycle_live() {
        std::env::var("ORTTAAI_DATA_DIR").expect("ORTTAAI_DATA_DIR");
        std::env::var("ORTTAAI_LLAMA_SERVER").expect("ORTTAAI_LLAMA_SERVER");
        std::env::var("ORTTAAI_POLISH_V3_GGUF").expect("ORTTAAI_POLISH_V3_GGUF");
        let pid_file = polish_dir().unwrap().join(PID_FILE);

        let started = Instant::now();
        let ports: Vec<u16> = std::thread::scope(|s| {
            let calls: Vec<_> = (0..4)
                .map(|_| s.spawn(|| ensure_running(Duration::from_secs(60))))
                .collect();
            calls
                .into_iter()
                .map(|c| c.join().unwrap().expect("started"))
                .collect()
        });
        println!("ready in {:?} on {ports:?}", started.elapsed());
        assert!(ports.windows(2).all(|w| w[0] == w[1]), "{ports:?}");
        let record = read_pid_file(&pid_file).expect("pid file");
        assert_eq!(record.owner, std::process::id());
        assert!(process_alive(record.pid));
        // Warm: a second request reuses it.
        assert_eq!(ensure_running(Duration::from_secs(1)).unwrap(), ports[0]);
        shutdown();
        assert!(!pid_file.exists());
        assert!(!process_alive(record.pid));

        // A start stopped part-way (or just finished) leaves nothing running.
        let start = std::thread::spawn(|| ensure_running(Duration::from_secs(60)));
        let mut parked = None;
        let t0 = Instant::now();
        while parked.is_none() && t0.elapsed() < Duration::from_secs(10) && !start.is_finished() {
            if matches!(lock_state().slot, Slot::Starting(Some(_))) {
                parked = read_pid_file(&pid_file).map(|r| r.pid);
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let pid = parked.or_else(|| read_pid_file(&pid_file).map(|r| r.pid));
        shutdown();
        let result = start.join().unwrap();
        println!("start stopped part-way: {result:?} (pid {pid:?})");
        assert!(
            result.is_ok() || matches!(result, Err(CoreError::LlmUnavailable(_))),
            "{result:?}"
        );
        if let Some(pid) = pid {
            assert!(!process_alive(pid));
        }
        assert!(matches!(lock_state().slot, Slot::Idle));
        assert!(!pid_file.exists());
    }

    /// Live check that a llama-server which doesn't know the newer options still
    /// starts on the GPU, without the GPU being written off. Same setup as
    /// [`embedded_lifecycle_live`]; run it by itself (it points
    /// `ORTTAAI_LLAMA_SERVER` at a stand-in that refuses those options).
    #[cfg(unix)]
    #[test]
    #[ignore]
    fn embedded_older_server_live() {
        use std::os::unix::fs::PermissionsExt;
        std::env::var("ORTTAAI_DATA_DIR").expect("ORTTAAI_DATA_DIR");
        std::env::var("ORTTAAI_POLISH_V3_GGUF").expect("ORTTAAI_POLISH_V3_GGUF");
        let real = std::env::var("ORTTAAI_LLAMA_SERVER").expect("ORTTAAI_LLAMA_SERVER");
        let dir = temp_dir("older");
        let polish = polish_dir().unwrap();
        let host_has_gpu = Command::new(&real)
            .arg("--list-devices")
            .output()
            .ok()
            .filter(|o| o.status.success())
            .is_some_and(|o| gpu_in(&String::from_utf8_lossy(&o.stdout)) == Gpu::Found);
        for (refused, expected) in [
            ("--none", "draft"),
            ("--spec-type", "plain"),
            ("--spec-type|--list-devices|--device", "plain"),
        ] {
            let stand_in = dir.join(server_exe_name());
            let log = dir.join("args");
            let _ = std::fs::remove_file(&log);
            std::fs::write(
                &stand_in,
                format!(
                    "#!/bin/sh\nfor a in \"$@\"; do case \"$a\" in {refused}) exit 1;; esac; done\n\
                     echo \"$@\" >> '{}'\nexec '{real}' \"$@\"\n",
                    log.display()
                ),
            )
            .unwrap();
            let mode = std::fs::Permissions::from_mode(0o755);
            std::fs::set_permissions(&stand_in, mode).unwrap();
            std::env::set_var("ORTTAAI_LLAMA_SERVER", &stand_in);

            let started = Instant::now();
            ensure_running(Duration::from_secs(60)).expect("started");
            let on_gpu = matches!(&lock_state().slot, Slot::Ready(srv) if srv.on_gpu);
            let pid = read_pid_file(&polish.join(PID_FILE)).expect("pid file").pid;
            shutdown();
            let args = std::fs::read_to_string(&log).unwrap();
            let last = args.lines().last().unwrap();
            println!(
                "refusing {refused}: ready in {:?} with {last}",
                started.elapsed()
            );
            let expect_gpu = host_has_gpu || refused.contains("--list-devices");
            assert_eq!(on_gpu, expect_gpu);
            if expect_gpu {
                assert!(last.contains("-ngl 99"));
            }
            assert_eq!(
                last.contains("--spec-type"),
                host_has_gpu && expected == "draft"
            );
            assert!(!gpu_failed(&polish));
            assert!(!process_alive(pid));
        }
        std::env::set_var("ORTTAAI_LLAMA_SERVER", real);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live end-to-end test using real `llama-server` + `orttakey-polish-pro-v3` GGUF.
    /// Run with:
    /// `ORTTAAI_LLAMA_SERVER=$(which llama-server) ORTTAAI_POLISH_V3_GGUF=<path to orttakey-polish-pro-v3-q4_k_m.gguf> cargo test --features "ollama,models" embedded_v3_live_polish -- --ignored --nocapture`
    #[test]
    #[ignore]
    #[cfg(feature = "ollama")]
    fn embedded_v3_live_polish() {
        use crate::polish::{PolishOptions, Polisher};
        use crate::settings::{PolishEngine, Settings, StyleMode};
        use std::sync::Arc;

        let client = Arc::new(EmbeddedLlamaClient::new());
        let s = Settings {
            polish_enabled: true,
            polish_engine: PolishEngine::PolishProV3,
            style_mode: StyleMode::Clean,
            ..Settings::default()
        };
        let opts = PolishOptions::from_settings(&s).with_protected_words(vec!["Arhbit".into()]);
        let polisher = Polisher::new(client.clone(), opts);
        let warm_ms = client.warm(POLISH_V3_MODEL_NAME, 15_000).expect("warm");
        let out = polisher.polish(
            "um we need to move the meeting from tuesday oh wait wednesday at 3 30 pm and send orbit to the board",
            None,
        );
        println!(
            "[Embedded llama-server] warm={warm_ms}ms polish={}ms polished={} err={:?} | {}",
            out.ms, out.polished, out.error, out.text
        );
        let edit_req = crate::polish::polish_pro_v3::edit_prompt(
            "The meeting is on Tuesday at 3:30 PM.",
            "change Tuesday to Wednesday",
            &[],
        );
        let edit_out = client
            .generate(
                &GenerateRequest::raw(edit_req, crate::polish::polish_pro_v3::STOP),
                &ChatOptions {
                    temperature: Some(0.0),
                    max_tokens: Some(64),
                    timeout_ms: Some(5_000),
                    ..ChatOptions::model(POLISH_V3_MODEL_NAME)
                },
            )
            .expect("edit");
        println!("[Embedded llama-server] edit | {}", edit_out.trim());
        shutdown();
        assert!(
            out.polished,
            "expected polished output, err={:?}",
            out.error
        );
        assert!(
            out.text.contains("Wednesday"),
            "self-correction: {}",
            out.text
        );
        assert!(
            out.text.contains("Arhbit"),
            "word hint Arhbit: {}",
            out.text
        );
        assert!(edit_out.contains("Wednesday"), "voice edit: {edit_out}");
    }
}
