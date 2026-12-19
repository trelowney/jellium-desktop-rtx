//! mpv bring-up: [`MpvBoot::start`] creates the handle, applies the defaults and
//! the per-run options, initializes mpv and sets its log level. The caller owns
//! the started [`Handle`].

use std::ffi::CString;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock};

use crate::error::{Error, check};
use crate::handle::Handle;
use crate::sys;

/// Display backend in use for this process.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DisplayBackend {
    Wayland { client_side_decorations: bool },
    X11,
    Other,
}

#[derive(Debug, thiserror::Error)]
pub enum BootError {
    #[error("mpv handle creation: {0}")]
    Create(#[source] Error),
    #[error("mpv option {name}={value}: {source}")]
    Option {
        name: &'static str,
        value: String,
        source: Error,
    },
    #[error("mpv initialization: {0}")]
    Initialize(#[source] Error),
    #[error("mpv log level {level}: {source}")]
    LogLevel { level: String, source: Error },
    #[error("bundled mpv scripts: {0}")]
    Scripts(#[from] std::io::Error),
    #[error("the bundled mpv script {} has no UTF-8 path", .0.display())]
    ScriptPath(PathBuf),
    #[error("the mpv handle is still referenced at its termination")]
    StillReferenced,
}

/// NVIDIA RTX video enhancement; Windows only.
#[derive(Clone, Copy, Debug, Default)]
pub struct RtxVideo {
    /// RTX Video Super Resolution: AI upscaling.
    pub vsr: bool,
    /// RTX Video HDR: SDR to HDR conversion.
    pub hdr: bool,
}

impl RtxVideo {
    #[must_use]
    pub const fn any(self) -> bool {
        self.vsr || self.hdr
    }
}

/// What mpv is started with.
///
/// Every
/// option applied between `mpv_create` and `mpv_initialize` lives here.
pub struct MpvBoot<'a> {
    pub display_backend: DisplayBackend,
    /// Hardware-decoding mode, e.g. `"auto"`, `"no"`, `"vaapi"`.
    pub hwdec: &'a str,
    pub user_agent: &'a str,
    /// Optional `--audio-spdif` codecs (e.g. `"ac3,dts-hd,eac3,truehd"`).
    pub audio_passthrough: Option<&'a str>,
    pub audio_exclusive: bool,
    pub audio_channels: Option<&'a str>,
    /// Optional `<W>x<H>[+x+y]` geometry string from saved settings.
    pub geometry: Option<&'a str>,
    /// Native window mpv embeds into (`wid` option); `None` = mpv owns its
    /// own window.
    pub wid: Option<i64>,
    pub force_window_position: bool,
    pub screen: BootScreen,
    pub window_maximized_at_boot: bool,
    /// libmpv log-message subscription level (`"no"`, `"error"`,
    /// `"warn"`, `"info"`, `"v"`, `"debug"`, `"trace"`).
    pub mpv_log_level: &'a str,
    pub rtx: RtxVideo,
    /// Forward playback buffer in MiB (`--demuxer-max-bytes`). Values <= 0 leave
    /// mpv's own default in place.
    pub cache_size_mb: i32,
}

pub enum BootScreen {
    Default,
    Index(usize),
    Name(String),
}

fn set_option(handle: &Handle, name: &'static str, value: &str) -> Result<(), BootError> {
    handle
        .set_option_string(name, value)
        .map_err(|source| BootError::Option {
            name,
            value: value.to_owned(),
            source,
        })
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
fn bundled_scripts_dir() -> std::io::Result<Option<PathBuf>> {
    let exe = std::env::current_exe()?;
    let Some(exe_dir) = exe.parent() else {
        return Ok(None);
    };
    let scripts = exe_dir.join("mpv").join("scripts");
    Ok(scripts.try_exists()?.then_some(scripts))
}

#[cfg(target_os = "macos")]
fn bundled_scripts_dir() -> std::io::Result<Option<PathBuf>> {
    let exe = std::env::current_exe()?;
    let Some(exe_dir) = exe.parent() else {
        return Ok(None);
    };
    // Bundle: .app/Contents/MacOS/ → .app/Contents/Resources/mpv/scripts/
    if exe_dir.file_name().is_some_and(|dir| dir == "MacOS")
        && let Some(contents) = exe_dir.parent()
    {
        let scripts = contents.join("Resources").join("mpv").join("scripts");
        if scripts.try_exists()? {
            return Ok(Some(scripts));
        }
    }
    // Dev: build/ → build/mpv/scripts/
    let scripts = exe_dir.join("mpv").join("scripts");
    Ok(scripts.try_exists()?.then_some(scripts))
}

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
fn load_bundled_scripts(handle: &Handle) -> Result<(), BootError> {
    // Windows path lists use ';' (avoiding conflict with drive-letter colons).
    const SEPARATOR: &str = if cfg!(target_os = "windows") {
        ";"
    } else {
        ":"
    };
    let Some(dir) = bundled_scripts_dir()? else {
        return Ok(());
    };
    let mut paths: Vec<String> = Vec::new();
    for entry in std::fs::read_dir(&dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|extension| extension == "lua") {
            paths.push(
                path.into_os_string()
                    .into_string()
                    .map_err(|path| BootError::ScriptPath(path.into()))?,
            );
        }
    }
    paths.sort();
    if paths.is_empty() {
        return Ok(());
    }
    let joined = paths.join(SEPARATOR);
    tracing::info!(target: "mpv", "loading bundled scripts: {joined}");
    set_option(handle, "scripts", &joined)
}

fn apply_defaults(handle: &Handle, display: DisplayBackend) -> Result<(), BootError> {
    let set = |name: &'static str, value: &str| set_option(handle, name, value);

    // OSD/OSC off — CEF overlay handles all UI.
    set("osd-level", "0")?;
    set("osc", "no")?;
    set("display-tags", "")?;

    // Track selection is owned by Jellyfin. Disable mpv's heuristic
    // so unspecified tracks stay disabled instead of being auto-picked
    // by language / default-flag / codec scoring.
    set("track-auto-selection", "no")?;

    // Input: we own all devices and route through CEF.
    set("input-default-bindings", "no")?;
    set("input-vo-keyboard", "no")?;
    set("input-cursor", "no")?;
    set("cursor-autohide", "no")?;

    if display == DisplayBackend::Other {
        set("input-vo-cursor", "no")?;
        set("input-keyboard", "no")?;
    }

    // Disable mpv's clipboard so it keeps a single wl_display connection.
    if matches!(display, DisplayBackend::Wayland { .. }) {
        set("clipboard-backends", "")?;
    }

    // Window behavior.
    set("stop-screensaver", "no")?;
    set("keepaspect-window", "no")?;
    set("auto-window-resize", "no")?;
    // Suppress the server-side decoration request on Wayland when the app
    // draws its own client-side decorations; otherwise a compositor titlebar
    // (e.g. KDE) would stack on top of ours.
    let suppress_ssd = matches!(
        display,
        DisplayBackend::Wayland {
            client_side_decorations: true
        }
    );
    set("border", if suppress_ssd { "no" } else { "yes" })?;
    set("title", "Jellium Desktop RTX")?;
    if matches!(display, DisplayBackend::Wayland { .. }) {
        set("wayland-app-id", "net.nullsum.JelliumDesktop")?;
    }

    // Keep window open when idle. `force-window=yes` (not "immediate")
    // avoids a macOS deadlock: "immediate" calls handle_force_window
    // inside `mpv_initialize`, which triggers `DispatchQueue.main.sync`
    // while the main thread is blocked in init.
    set("force-window", "yes")?;
    set("idle", "yes")?;

    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    load_bundled_scripts(handle)?;

    Ok(())
}

fn apply_boot_options(handle: &Handle, boot: &MpvBoot<'_>) -> Result<(), BootError> {
    let set = |name: &'static str, value: &str| set_option(handle, name, value);

    // libmpv defaults config=no (opposite of the mpv CLI); enable it so
    // users' $MPV_HOME/mpv.conf is loaded.
    set("config", "yes")?;
    // We only feed mpv direct media URLs from the Jellyfin server; the
    // youtube-dl/yt-dlp hook would just add startup latency.
    set("ytdl", "no")?;

    set("user-agent", boot.user_agent)?;
    set("hwdec", boot.hwdec)?;
    if let Some(geometry) = boot.geometry {
        set("geometry", geometry)?;
    }
    if let Some(wid) = boot.wid {
        set("wid", &wid.to_string())?;
    }
    // The app's window owns input on Windows; mpv's embedded child takes no
    // drops.
    #[cfg(target_os = "windows")]
    set("drag-and-drop", "no")?;
    if boot.force_window_position {
        set("force-window-position", "yes")?;
    }
    match &boot.screen {
        BootScreen::Default => {}
        BootScreen::Index(index) => set("screen", &index.to_string())?,
        BootScreen::Name(name) => set("screen-name", name.as_str())?,
    }
    if boot.window_maximized_at_boot {
        set("window-maximized", "yes")?;
    }
    if let Some(spdif) = boot.audio_passthrough {
        set("audio-spdif", spdif)?;
    }
    if boot.audio_exclusive {
        set("audio-exclusive", "yes")?;
    }
    if let Some(channels) = boot.audio_channels {
        set("audio-channels", channels)?;
    }
    apply_cache_size(handle, boot.cache_size_mb)?;
    // Applied last so it can override hwdec when RTX enhancement is enabled.
    #[cfg(target_os = "windows")]
    apply_rtx_video(handle, boot)?;
    #[cfg(not(target_os = "windows"))]
    ignore_rtx_video(boot.rtx);
    Ok(())
}

/// Size the forward playback buffer, the way Jellyfin Media Player's "cache"
/// setting did: read ahead until the chosen number of megabytes is buffered,
/// regardless of how many seconds of playback that turns out to be.
///
/// mpv bounds readahead by time *and* by bytes, and stops at whichever it hits
/// first — so the byte figure only means what it says once the time bounds are
/// pushed out of the way. `cache=yes` turns the cache on for every stream (mpv's
/// `auto` covers network only), `demuxer-max-bytes` is the cap we actually want,
/// and both time limits are raised to [`READAHEAD_UNBOUNDED_SECS`]: `cache-secs`
/// (default 10s) governs seekable streams once the cache is on, while
/// `demuxer-readahead-secs` (default 1s) still governs non-seekable ones such as
/// live streams. Leaving either at its default would silently cap a large buffer
/// at a few seconds' worth of media.
///
/// Only the forward buffer is touched; `demuxer-max-back-bytes` keeps mpv's
/// default so a large setting doesn't quietly double the process's memory use.
fn apply_cache_size(handle: &Handle, mb: i32) -> Result<(), BootError> {
    /// Time limit high enough (~27 hours of media) that the byte cap is always
    /// what stops readahead first. mpv has no "unlimited" keyword for these.
    const READAHEAD_UNBOUNDED_SECS: &str = "100000";

    if mb <= 0 {
        return Ok(());
    }
    let set = |name: &'static str, value: &str| set_option(handle, name, value);
    set("cache", "yes")?;
    set("demuxer-max-bytes", &format!("{mb}MiB"))?;
    set("cache-secs", READAHEAD_UNBOUNDED_SECS)?;
    set("demuxer-readahead-secs", READAHEAD_UNBOUNDED_SECS)?;
    FORWARD_BUFFER_BYTES.store(i64::from(mb) * 1024 * 1024, Ordering::Relaxed);
    tracing::info!(target: "mpv", "forward buffer: {mb} MiB (byte-bound readahead)");
    Ok(())
}

/// The `demuxer-max-bytes` cap handed to mpv by [`apply_cache_size`], or 0 when
/// the buffer setting left mpv's own default in place. Written once during init,
/// read from the playback event thread so Playback Info can show how full the
/// buffer is relative to its actual limit rather than re-deriving it from the
/// stored setting.
static FORWARD_BUFFER_BYTES: AtomicI64 = AtomicI64::new(0);

/// Forward-buffer byte cap in effect, or 0 if mpv's default is in use.
pub fn forward_buffer_bytes() -> i64 {
    FORWARD_BUFFER_BYTES.load(Ordering::Relaxed)
}

/// RTX video enhancement was requested in settings but skipped because no NVIDIA
/// GPU is present (e.g. a laptop whose dGPU is switched off, leaving only an
/// AMD/Intel iGPU). Recorded per feature so the web UI's Playback Info can show
/// "Unsupported" instead of a misleading "On". Set during mpv init; read from the
/// playback event thread. Default `false` on every platform.
static RTX_SKIPPED_NO_GPU_VSR: AtomicBool = AtomicBool::new(false);
static RTX_SKIPPED_NO_GPU_HDR: AtomicBool = AtomicBool::new(false);

/// The two `d3d11vpp` chains RTX Super Resolution switches between: one that
/// upscales and one that does not. Both keep the 10-bit output format and the
/// HDR conversion, so switching only ever adds or removes the scaling stage.
///
/// Only populated when Super Resolution is enabled in settings and an NVIDIA GPU
/// was found. Empty on every other platform and configuration.
static RTX_VF_SCALED: OnceLock<String> = OnceLock::new();
static RTX_VF_PLAIN: OnceLock<String> = OnceLock::new();

/// Filter chain including the Super Resolution scaling stage, if RTX is active.
pub fn rtx_vf_scaled() -> Option<&'static str> {
    RTX_VF_SCALED.get().map(String::as_str)
}

/// Same chain without the scaling stage, for when upscaling would gain nothing.
pub fn rtx_vf_plain() -> Option<&'static str> {
    RTX_VF_PLAIN.get().map(String::as_str)
}

/// True if RTX VSR was enabled in settings but skipped for lack of an NVIDIA GPU.
pub fn rtx_skipped_no_gpu_vsr() -> bool {
    RTX_SKIPPED_NO_GPU_VSR.load(Ordering::Relaxed)
}

/// True if RTX HDR was enabled in settings but skipped for lack of an NVIDIA GPU.
pub fn rtx_skipped_no_gpu_hdr() -> bool {
    RTX_SKIPPED_NO_GPU_HDR.load(Ordering::Relaxed)
}

/// Outcome of probing DXGI for an NVIDIA GPU before enabling RTX video.
#[cfg(target_os = "windows")]
enum NvidiaProbe {
    /// An NVIDIA adapter is present; the string is its DXGI description, used to
    /// pin mpv's D3D11 device to it (`--d3d11-adapter`) so the RTX path renders on
    /// the NVIDIA GPU even on a hybrid Optimus laptop whose desktop is composited
    /// by the integrated GPU.
    Found(String),
    /// Enumeration succeeded with at least one hardware adapter, none NVIDIA —
    /// e.g. a laptop whose NVIDIA dGPU is switched off, leaving only an AMD/Intel
    /// iGPU. RTX is skipped so playback isn't degraded by a path the GPU can't do.
    Absent,
    /// DXGI couldn't be queried. **Fail-open**: proceed with RTX (don't pin), so a
    /// working NVIDIA machine never loses RTX over a detection glitch.
    Unknown,
}

/// Convert a `DXGI_ADAPTER_DESC1.Description` (NUL-terminated UTF-16) to a String.
/// Mirrors mpv's own `mp_to_utf8(desc.Description)`, so the result is a valid
/// prefix for mpv's case-insensitive `--d3d11-adapter` match against that adapter.
#[cfg(target_os = "windows")]
fn adapter_desc_to_string(desc: &[u16]) -> String {
    let len = desc.iter().position(|&c| c == 0).unwrap_or(desc.len());
    String::from_utf16_lossy(&desc[..len])
}

/// Enumerate DXGI adapters to decide whether RTX video should engage and, if so,
/// which adapter to pin mpv to. Returns the NVIDIA adapter's description when one
/// is present (so RTX is always routed to the NVIDIA GPU — including on an Optimus
/// laptop with both an iGPU and a dGPU), `Absent` when only non-NVIDIA hardware is
/// found, or `Unknown` (fail-open) when DXGI can't be queried.
#[cfg(target_os = "windows")]
fn probe_nvidia_adapter() -> NvidiaProbe {
    use windows::Win32::Graphics::Dxgi::{
        CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
    };
    const VENDOR_NVIDIA: u32 = 0x10DE;

    let factory: IDXGIFactory1 = match unsafe { CreateDXGIFactory1() } {
        Ok(f) => f,
        Err(e) => {
            tracing::warn!(target: "mpv", "DXGI factory creation failed ({e:?}); proceeding without GPU pin");
            return NvidiaProbe::Unknown;
        }
    };

    let mut saw_hardware_adapter = false;
    let mut index = 0u32;
    loop {
        // EnumAdapters1 returns DXGI_ERROR_NOT_FOUND past the last adapter.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(a) => a,
            Err(_) => break,
        };
        index += 1;
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(d) => d,
            Err(_) => continue,
        };
        // Skip the software/WARP renderer; it has no vendor GPU.
        if desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0 {
            continue;
        }
        saw_hardware_adapter = true;
        if desc.VendorId == VENDOR_NVIDIA {
            let name = adapter_desc_to_string(&desc.Description);
            tracing::info!(target: "mpv", "NVIDIA adapter found: {name:?}; RTX will be pinned to it");
            return NvidiaProbe::Found(name);
        }
    }

    if saw_hardware_adapter {
        tracing::info!(target: "mpv", "no NVIDIA adapter among DXGI hardware adapters; RTX enhancement will be skipped");
        NvidiaProbe::Absent
    } else {
        // Couldn't enumerate any hardware adapter — don't second-guess; fail open.
        tracing::warn!(target: "mpv", "no DXGI hardware adapters enumerated; proceeding without GPU pin");
        NvidiaProbe::Unknown
    }
}

/// Windows + NVIDIA RTX video enhancement via mpv's `d3d11vpp` filter:
/// RTX Video Super Resolution (AI upscaling) and/or RTX Video HDR (SDR->HDR).
/// Both consume D3D11 textures, so this overrides `hwdec` to `d3d11va`.
/// Requires an RTX 20-series or newer GPU and a Windows mpv build.
#[cfg(target_os = "windows")]
fn apply_rtx_video(handle: &Handle, boot: &MpvBoot<'_>) -> Result<(), BootError> {
    if !boot.rtx.any() {
        return Ok(());
    }

    let set = |name: &'static str, value: &str| set_option(handle, name, value);

    // RTX VSR/HDR need an NVIDIA RTX GPU, so route the whole D3D11 pipeline to it.
    match probe_nvidia_adapter() {
        // No NVIDIA GPU present (e.g. a laptop whose dGPU is switched off, leaving
        // only an AMD/Intel iGPU): forcing the d3d11vpp NVIDIA path and the HDR
        // output hint would only degrade playback, so skip enhancement entirely
        // and leave the pipeline at its defaults.
        NvidiaProbe::Absent => {
            RTX_SKIPPED_NO_GPU_VSR.store(boot.rtx.vsr, Ordering::Relaxed);
            RTX_SKIPPED_NO_GPU_HDR.store(boot.rtx.hdr, Ordering::Relaxed);
            tracing::info!(target: "mpv", "RTX VSR/HDR enabled in settings but no NVIDIA GPU detected; skipping (playback continues unmodified)");
            return Ok(());
        }
        // NVIDIA GPU present: pin mpv's D3D11 device to it so RTX always renders on
        // the NVIDIA GPU, including on a hybrid Optimus laptop whose desktop is
        // composited by the iGPU. mpv case-insensitively prefix-matches this
        // against the adapter description; the exact description we read selects it.
        NvidiaProbe::Found(name) => {
            set("d3d11-adapter", &name)?;
        }
        // GPU couldn't be determined: fail open — proceed with RTX unpinned, so a
        // real NVIDIA system never loses RTX over a detection glitch.
        NvidiaProbe::Unknown => {}
    }

    // The d3d11vpp filter only operates on D3D11 frames; software/other hwdec
    // backends can't feed it, so force D3D11 hardware decoding.
    set("hwdec", "d3d11va")?;

    // Keep the whole chain (decode -> d3d11vpp -> output) on the D3D11 GPU API.
    // On any other gpu-api the frames get copied off the NVIDIA D3D11 path and
    // the RTX VSR/HDR extension never engages, so pin it explicitly.
    set("gpu-api", "d3d11")?;

    // Everything except the scaling stage. Always give the VPP a defined 10-bit
    // output format: without it, a 10-bit HDR source (BT.2020 PQ / P010) pushed
    // through a VSR-only chain — RTX HDR conversion off — is emitted in a format
    // the renderer misreads, producing a green frame. A fixed x2bgr10 output lets
    // mpv tone-map HDR->SDR itself (matching the stock client's behaviour on an
    // SDR display) and is harmless for 8-bit SDR input. The true-HDR conversion
    // stays gated on rtx_hdr.
    let mut common: Vec<String> = vec!["format=x2bgr10".into()];
    if boot.rtx.hdr {
        common.push("nvidia-true-hdr".into());
    }
    let plain = format!("d3d11vpp={}", common.join(":"));

    let vf = if boot.rtx.vsr {
        // Fixed 2x upscale; mpv's video output resizes to the window afterwards.
        let mut scaled_parts = vec!["scaling-mode=nvidia".to_string(), "scale=2".to_string()];
        scaled_parts.extend(common.iter().cloned());
        let scaled = format!("d3d11vpp={}", scaled_parts.join(":"));
        // Whether upscaling is worth doing depends on the source and output
        // sizes, neither of which is known before a file plays, so both chains
        // are published here and jfn_playback switches once it can see them.
        let _ = RTX_VF_SCALED.set(scaled.clone());
        let _ = RTX_VF_PLAIN.set(plain);
        scaled
    } else {
        plain
    };
    set("vf", &vf)?;

    if boot.rtx.hdr {
        // Tell the display/compositor to switch to HDR for the HDR10 output.
        set("target-colorspace-hint", "yes")?;
    }

    tracing::info!(target: "mpv", "RTX video enhancement enabled (vf={})", vf);
    Ok(())
}

/// Off Windows the `d3d11vpp` filter does not exist; RTX VSR/HDR is a no-op.
#[cfg(not(target_os = "windows"))]
fn ignore_rtx_video(rtx: RtxVideo) {
    if rtx.any() {
        tracing::warn!(target: "mpv", "RTX VSR/HDR requested but only supported on Windows; ignoring");
    }
}

impl MpvBoot<'_> {
    /// A failed start destroys the partially started mpv.
    ///
    /// # Errors
    /// [`BootError`] naming the step or option mpv refused.
    pub fn start(&self) -> Result<Handle, BootError> {
        let handle = Handle::create().map_err(BootError::Create)?;
        apply_defaults(&handle, self.display_backend)?;
        apply_boot_options(&handle, self)?;

        // Wakeup callback exists only to unstick mpv_wait_event during
        // shutdown.
        handle.set_wakeup_callback(|| {});

        handle.initialize().map_err(BootError::Initialize)?;

        // mpv log subscription. Token is the same one
        // `mpv_request_log_messages` accepts directly.
        CString::new(self.mpv_log_level)
            .map_err(|_| Error::new(sys::mpv_error::MPV_ERROR_INVALID_PARAMETER))
            .and_then(|level| {
                check(unsafe { sys::mpv_request_log_messages(handle.raw(), level.as_ptr()) })
            })
            .map_err(|source| BootError::LogLevel {
                level: self.mpv_log_level.to_owned(),
                source,
            })?;

        Ok(handle)
    }
}

/// Destroys mpv.
///
/// On macOS the caller must invoke this off the main thread (mpv's VO
/// uninit does `DispatchQueue.main.sync`).
///
/// # Errors
/// [`BootError::StillReferenced`] when another owner still holds the handle;
/// mpv then goes away with that owner.
pub fn terminate(mpv: Arc<Handle>) -> Result<(), BootError> {
    Arc::into_inner(mpv)
        .map(drop)
        .ok_or(BootError::StillReferenced)
}
