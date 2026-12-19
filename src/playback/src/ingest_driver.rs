//! Adapters wiring [`crate::ingest`] to the rest of the world.
//!
//! These are the entry points that feed what mpv and the window report into
//! one coordinator's [`IngestState`], and [`MpvIngestion`], the threads that
//! feed it for as long as playback runs.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use jfn_color::Rgb;
use jfn_mpv::{Event, FIRE_AND_FORGET_REPLY, Handle, PropertyValue};
use jfn_platform_abi::{DisplayBackend, ExtentError, LogicalSize, Scale, WindowStateError};
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::watch;

use crate::coordinator::CoordinatorHandle;
use crate::ingest::{
    IngestCtx, IngestOut, extent_at, ingest_event_for_ffi, ingest_property_for_ffi,
};

pub use crate::ingest::IngestError;

#[derive(Debug, thiserror::Error)]
pub enum WindowModeError {
    #[error("window state: {0}")]
    WindowState(#[source] WindowStateError),
    #[error(transparent)]
    Ingest(#[from] IngestError),
}

/// The installed platform: the scale it reports, and the logical content size
/// the OS holds where the OS is the authority for it.
struct PlatformCtx<'a>(&'a dyn jfn_platform_abi::Platform);

impl IngestCtx for PlatformCtx<'_> {
    fn scale(&self) -> Result<Scale, WindowStateError> {
        self.0.scale()
    }

    fn os_logical_size(&self) -> Option<LogicalSize> {
        self.0.mpv_host().logical_content_size()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RescaleError {
    #[error("window scale: {0}")]
    Scale(#[from] WindowStateError),
    #[error(transparent)]
    Extent(#[from] ExtentError),
}

impl CoordinatorHandle {
    /// Feeds one mpv event in; `Break` once mpv has shut down.
    ///
    /// # Errors
    /// Fails when the event's window dimensions or scale do not name a window
    /// extent, or when the event is mpv's refusal of a request.
    pub async fn ingest_mpv_event(
        &self,
        event: &Event,
        platform: &dyn jfn_platform_abi::Platform,
    ) -> Result<ControlFlow<()>, IngestError> {
        let outs = ingest_event_for_ffi(event, self.observed(), &PlatformCtx(platform))?;
        let (flow, replaced) = self.dispatch(outs);
        if let Some(id) = replaced {
            platform.on_window_handle_changed(id).await;
        }
        Ok(flow)
    }

    fn dispatch(&self, outs: Vec<IngestOut>) -> (ControlFlow<()>, Option<i64>) {
        let mut flow = ControlFlow::Continue(());
        let mut replaced = None;
        for o in outs {
            match o {
                IngestOut::Input(i) => self.enqueue(i),
                IngestOut::WindowHandleChanged(id) => replaced = Some(id),
                IngestOut::WindowExtentChanged => self.window_changes().notify(),
                IngestOut::Shutdown => flow = ControlFlow::Break(()),
            }
        }
        (flow, replaced)
    }

    /// # Errors
    /// Fails when the window state cannot be read, other than a window not yet
    /// existing or stating no web offset, or when ingesting it fails.
    pub fn reconcile_window_mode(&self) -> Result<(), WindowModeError> {
        use crate::ingest::observe_id::{FULLSCREEN, WINDOW_MAX};
        let Some(lease) = self.platform().lease() else {
            return Ok(());
        };
        let window = match lease.platform().window_owner().source().window_state() {
            Ok(window) => window,
            Err(WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated) => {
                return Ok(());
            }
            Err(e) => return Err(WindowModeError::WindowState(e)),
        };
        let ctx = PlatformCtx(lease.platform());
        for (property, value) in [
            (FULLSCREEN, window.fullscreen),
            (WINDOW_MAX, window.maximized),
        ] {
            let value = PropertyValue::Flag(value);
            // Neither property reports a replaced window, so nothing is left to await.
            let _ = self.dispatch(ingest_property_for_ffi(
                property,
                &value,
                self.observed(),
                &ctx,
            )?);
        }
        Ok(())
    }

    #[must_use]
    pub fn fullscreen(&self) -> bool {
        self.observed().fullscreen()
    }

    /// Rebuilds the window extent from the scale the platform reports now and
    /// the host's current logical content size, then wakes the window-changed
    /// subscribers.
    ///
    /// `false` when neither a logical content size nor a stored
    /// extent is available.
    ///
    /// # Errors
    /// Fails when the platform reports no scale or the size names no extent at it.
    pub fn rescale_window_extent(&self) -> Result<bool, RescaleError> {
        let Some(lease) = self.platform().lease() else {
            return Ok(false);
        };
        let plat = lease.platform();
        let logical = match plat.mpv_host().logical_content_size() {
            Some(logical) => logical,
            None => match self.observed().window_extent() {
                Some(extent) => extent.logical(),
                None => return Ok(false),
            },
        };
        let extent = extent_at(plat.scale()?, logical)?;
        self.observed().set_window_extent(extent);
        self.window_changes().notify();
        Ok(true)
    }

    #[must_use]
    pub fn display_hz(&self) -> f64 {
        self.observed().display_hz()
    }

    /// Sync mpv read for `display-fps`; seeds [`Self::display_hz`] from a
    /// non-event context. Must not be called from inside an mpv event
    /// callback — sync property reads from the event thread deadlock.
    ///
    /// An unavailable property leaves the rate as it was.
    ///
    /// # Errors
    /// Any other mpv error for the read.
    pub fn seed_display_hz(&self, mpv: &Handle) -> jfn_mpv::Result<()> {
        match mpv.get_property::<f64>("display-fps") {
            Ok(fps) => {
                if fps > 0.0 {
                    self.observed().set_display_hz(fps);
                }
                Ok(())
            }
            Err(e) if e.code == jfn_mpv::sys::mpv_error::MPV_ERROR_PROPERTY_UNAVAILABLE => Ok(()),
            Err(e) => Err(e),
        }
    }
}

// ---------------------------------------------------------------------
// Property observation
// ---------------------------------------------------------------------

/// Register the property observations whose IDs are dispatched by the
/// ingest layer.
///
/// Backend selection skips `osd-dimensions`, `fullscreen`,
/// `window-maximized` and `window-id` on Wayland, X11 and Windows — the
/// app owns the toplevel there, so the host window feeds dims and mode through the native
/// [`jfn_platform_abi::WindowSource`] (via [`jfn_platform_abi::WindowChanges`] →
/// [`CoordinatorHandle::reconcile_window_mode`]) instead, and mpv's own properties
/// either never change (mode) or describe an embedded child, not the
/// window.
///
/// # Errors
/// The mpv error for the first property mpv did not observe.
pub fn observe_mpv_properties(mpv: &Handle, backend: DisplayBackend) -> jfn_mpv::Result<()> {
    use crate::ingest::observe_id::{
        CACHE_STATE, CORE_IDLE, DISPLAY_FPS, DURATION, FULLSCREEN, OSD_DIMS, PAUSE,
        PAUSED_FOR_CACHE, SEEKING, SPEED, TIME_POS, VIDEO_FRAME_INFO, VIDEO_OUT_PARAMS,
        VIDEO_PARAMS, VIDEO_TARGET_PARAMS, WINDOW_ID, WINDOW_MAX,
    };
    use jfn_mpv::sys::mpv_format;

    // window-id precedes osd-dimensions so the platform's window handle
    // resolves before the first digest asks the platform for scale.
    let pairs = [
        (WINDOW_ID, "window-id", mpv_format::MPV_FORMAT_INT64),
        (OSD_DIMS, "osd-dimensions", mpv_format::MPV_FORMAT_NODE),
        (FULLSCREEN, "fullscreen", mpv_format::MPV_FORMAT_FLAG),
        (PAUSE, "pause", mpv_format::MPV_FORMAT_FLAG),
        (TIME_POS, "time-pos", mpv_format::MPV_FORMAT_DOUBLE),
        (DURATION, "duration", mpv_format::MPV_FORMAT_DOUBLE),
        (SPEED, "speed", mpv_format::MPV_FORMAT_DOUBLE),
        (SEEKING, "seeking", mpv_format::MPV_FORMAT_FLAG),
        (DISPLAY_FPS, "display-fps", mpv_format::MPV_FORMAT_DOUBLE),
        (
            CACHE_STATE,
            "demuxer-cache-state",
            mpv_format::MPV_FORMAT_NODE,
        ),
        (WINDOW_MAX, "window-maximized", mpv_format::MPV_FORMAT_FLAG),
        (
            PAUSED_FOR_CACHE,
            "paused-for-cache",
            mpv_format::MPV_FORMAT_FLAG,
        ),
        (CORE_IDLE, "core-idle", mpv_format::MPV_FORMAT_FLAG),
        (
            VIDEO_FRAME_INFO,
            "video-frame-info",
            mpv_format::MPV_FORMAT_NODE,
        ),
        // The three stages RTX status is derived from: what was decoded, what
        // the filter chain produced, and what reaches the display.
        (VIDEO_PARAMS, "video-params", mpv_format::MPV_FORMAT_NODE),
        (
            VIDEO_OUT_PARAMS,
            "video-out-params",
            mpv_format::MPV_FORMAT_NODE,
        ),
        (
            VIDEO_TARGET_PARAMS,
            "video-target-params",
            mpv_format::MPV_FORMAT_NODE,
        ),
    ];

    for (id, name, fmt) in pairs {
        if backend != DisplayBackend::MacOS
            && matches!(id, OSD_DIMS | FULLSCREEN | WINDOW_MAX | WINDOW_ID)
        {
            continue;
        }
        mpv.observe_property(id, name, fmt)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------
// Rust-owned mpv event threads
// ---------------------------------------------------------------------

#[derive(Debug, thiserror::Error)]
pub enum IngestionStartError {
    #[error("mpv ingest runtime: {0}")]
    Runtime(#[source] std::io::Error),
    #[error("mpv event thread: {0}")]
    EventThread(#[source] std::io::Error),
    #[error("mpv ingest thread: {0}")]
    IngestThread(#[source] std::io::Error),
    #[error("mpv ingest thread: {ingest}; {events}")]
    IngestThreadAndEvents {
        ingest: std::io::Error,
        events: jfn_mpv::EventLoopError,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum IngestionError {
    #[error(transparent)]
    EventLoop(#[from] jfn_mpv::EventLoopError),
    #[error("the mpv ingest thread panicked")]
    IngestThreadPanicked,
    #[error("{events}; {ingest}")]
    EventLoopAndIngest {
        events: jfn_mpv::EventLoopError,
        ingest: Box<Self>,
    },
}

pub struct MpvIngestion {
    events: jfn_mpv::EventLoop,
    ingest: JoinHandle<()>,
}

impl MpvIngestion {
    /// Spawn the [`jfn_mpv::EventLoop`] drain thread plus the ingest
    /// consumer thread that reads its receiver.
    ///
    /// # Errors
    /// The I/O error from building the runtime or spawning either thread.
    pub fn start(
        mpv: Arc<Handle>,
        playback: CoordinatorHandle,
        theme_color: watch::Receiver<Rgb>,
    ) -> Result<Self, IngestionStartError> {
        // The ingest thread's private runtime; the timer is for the platform's
        // bounded rebind to a replaced window.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(IngestionStartError::Runtime)?;
        // Tap mpv's log before the drain thread starts consuming it, so the
        // first d3d11vpp RTX line can't be missed.
        if RTX_LOG_PAGE.set(playback.clone()).is_ok() {
            jfn_mpv::set_log_observer(observe_mpv_log);
        }
        let (events, rx) = jfn_mpv::EventLoop::spawn(Arc::clone(&mpv))
            .map_err(IngestionStartError::EventThread)?;
        let ingest = thread::Builder::new()
            .name("jfn-mpv-ingest".into())
            .spawn(move || rt.block_on(ingest_events(rx, &mpv, &playback, theme_color)));
        match ingest {
            Ok(ingest) => Ok(Self { events, ingest }),
            Err(ingest) => Err(match events.stop() {
                Ok(()) => IngestionStartError::IngestThread(ingest),
                Err(events) => IngestionStartError::IngestThreadAndEvents { ingest, events },
            }),
        }
    }

    /// # Errors
    /// Why ingestion ended early, or which of its threads panicked.
    pub fn stop(self) -> Result<(), IngestionError> {
        let events = self.events.stop();
        let ingest = self
            .ingest
            .join()
            .map_err(|_panic| IngestionError::IngestThreadPanicked);
        match (events, ingest) {
            (Ok(()), ingest) => ingest,
            (Err(events), Ok(())) => Err(events.into()),
            (Err(events), Err(ingest)) => Err(IngestionError::EventLoopAndIngest {
                events,
                ingest: Box::new(ingest),
            }),
        }
    }
}

/// Where [`observe_mpv_log`] sends what it reads: mpv's log observer is a plain
/// function, so it carries nothing of its own.
static RTX_LOG_PAGE: OnceLock<CoordinatorHandle> = OnceLock::new();

/// Surface mpv's d3d11vpp RTX outcome to the web UI (Playback Info). mpv logs
/// success at verbose and failure at warn, so forward whichever level arrives.
/// Pushed over the same bridge used for other native->web updates;
/// the JS side stashes it for the player's `getStats()`.
fn report_rtx_status_from_log(playback: &CoordinatorHandle, text: &str) {
    let push = |feature: &str, state: &str| {
        playback.push_script(&format!(
            "window._nativeRtxStatus&&window._nativeRtxStatus('{feature}','{state}')"
        ));
    };
    // VSR: success is verbose-only ("enabled"); failure is a warning.
    if text.contains("Failed to enable NVIDIA RTX Super Resolution") {
        push("vsr", "failed");
    } else if text.contains("NVIDIA RTX Super Resolution enabled") {
        push("vsr", "active");
    }
    // HDR: check failures first — the unsupported-format warning also contains
    // "for NVIDIA RTX Video HDR". The "Tagging image output as HDR ..." warning
    // is emitted only on the success path and arrives without verbose logging.
    if text.contains("Failed to enable NVIDIA RTX Video HDR")
        || text.contains("NVIDIA RTX Video HDR not supported")
        || text.contains("not supported for NVIDIA RTX Video HDR")
    {
        push("hdr", "unsupported");
    } else if text.contains("Tagging image output as HDR")
        || text.contains("NVIDIA RTX Video HDR enabled")
    {
        push("hdr", "active");
    }
}

/// Sample GPU utilisation and push it to the web UI, about once a second.
///
/// Driven off `time-pos`, which ticks per frame — far more often than a stats
/// panel can use, and NVML is a driver call rather than a free read, so it is
/// throttled. This is the only remaining evidence that RTX Super Resolution is
/// doing work: the driver will not say whether it is engaged, but it cannot hide
/// the cost.
fn push_gpu_load(playback: &CoordinatorHandle) {
    const MIN_INTERVAL: Duration = Duration::from_millis(1000);
    static LAST: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);

    {
        let now = Instant::now();
        let mut last = LAST.lock();
        if let Some(prev) = *last
            && now.duration_since(prev) < MIN_INTERVAL
        {
            return;
        }
        *last = Some(now);
    }
    let Some(load) = jfn_mpv::gpu_load() else {
        return;
    };
    playback.push_script(&format!(
        "window._nativeGpuLoad&&window._nativeGpuLoad({},{})",
        load.gpu, load.memory
    ));
}

/// One stage of the video pipeline, as the web UI needs it. Everything is
/// optional: mpv leaves sub-properties out until a frame has been decoded, and
/// a missing value must read as "unknown" rather than as a claim.
#[derive(Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct StageParams {
    w: Option<i64>,
    h: Option<i64>,
    gamma: Option<String>,
    primaries: Option<String>,
    pixelformat: Option<String>,
}

impl StageParams {
    fn from_node(node: &jfn_mpv::Node) -> Self {
        let text = |key: &str| {
            node.get(key)
                .and_then(jfn_mpv::Node::as_str)
                .map(str::to_owned)
        };
        Self {
            w: node.get("w").and_then(jfn_mpv::Node::as_int),
            h: node.get("h").and_then(jfn_mpv::Node::as_int),
            gamma: text("gamma"),
            primaries: text("primaries"),
            pixelformat: text("pixelformat"),
        }
    }
}

/// The three pipeline stages the RTX indicator is derived from. What RTX did is
/// the difference between them: `d3d11vpp` scaling shows up as `filtered` being
/// larger than `source`, and an RTX Video HDR conversion shows up as `filtered`
/// switching to PQ / BT.2020 while `source` is still SDR.
///
/// This is the honest ceiling of what can be reported. The driver offers no way
/// to read back whether Super Resolution is engaged — that was measured, not
/// assumed — so the web UI presents the observed pipeline rather than a verdict
/// it cannot support.
#[derive(Clone, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct VideoPipeline {
    source: StageParams,
    filtered: StageParams,
    target: StageParams,
}

/// Latest parameters seen for each stage. mpv reports the three properties
/// independently, so they are accumulated here and pushed together — the web UI
/// can only compare them if it has all three.
static PIPELINE: parking_lot::Mutex<Option<VideoPipeline>> = parking_lot::Mutex::new(None);

/// Fold one stage's update in and push the whole pipeline to the web UI.
fn push_video_pipeline(playback: &CoordinatorHandle, mpv: &Handle, id: u64, value: &PropertyValue) {
    use crate::ingest::observe_id::{VIDEO_OUT_PARAMS, VIDEO_PARAMS, VIDEO_TARGET_PARAMS};

    let PropertyValue::Node(node) = value else {
        return;
    };
    let stage = StageParams::from_node(node);
    let snapshot = {
        let mut guard = PIPELINE.lock();
        let pipeline = guard.get_or_insert_with(VideoPipeline::default);
        match id {
            VIDEO_PARAMS => pipeline.source = stage,
            VIDEO_OUT_PARAMS => pipeline.filtered = stage,
            VIDEO_TARGET_PARAMS => pipeline.target = stage,
            _ => return,
        }
        let snapshot = pipeline.clone();
        drop(guard);
        snapshot
    };
    apply_rtx_scaling_decision(mpv, &snapshot);

    let Ok(json) = jfn_js_json::to_js_json(&snapshot) else {
        return;
    };
    playback.push_script(&format!(
        "window._nativeVideoPipeline&&window._nativeVideoPipeline({json})"
    ));
}

/// Turn the Super Resolution scaling stage on or off to match what the output
/// actually needs.
///
/// RTX only upscales, so it earns its cost only when the video output is larger
/// than the decoded frame. Playing a 1080p file on a 1080p screen, or a 4K file
/// on a 1440p one, would otherwise still enlarge every frame 2x and have the
/// video output shrink it straight back — full GPU cost for a picture that ends
/// up where it started. Neither size is known before a file plays, hence the
/// decision here rather than at startup.
///
/// The comparison is against the real output size, not the monitor's native
/// resolution: a 720p window on a 4K display gains nothing either.
///
/// No-op unless Super Resolution is enabled and an NVIDIA GPU was found, and the
/// filter is only reconfigured when the decision actually changes, so a resize
/// that does not cross the threshold costs nothing.
fn apply_rtx_scaling_decision(mpv: &Handle, pipeline: &VideoPipeline) {
    static APPLIED: parking_lot::Mutex<Option<bool>> = parking_lot::Mutex::new(None);

    let (Some(scaled), Some(plain)) = (
        jfn_mpv::boot::rtx_vf_scaled(),
        jfn_mpv::boot::rtx_vf_plain(),
    ) else {
        return;
    };
    let (Some(src_w), Some(src_h)) = (pipeline.source.w, pipeline.source.h) else {
        return;
    };
    let (Some(out_w), Some(out_h)) = (pipeline.target.w, pipeline.target.h) else {
        return;
    };
    if src_w <= 0 || src_h <= 0 || out_w <= 0 || out_h <= 0 {
        return;
    }

    // Either dimension being larger means there is something to upscale;
    // anamorphic content can gain on one axis alone.
    let want_scaling = out_w > src_w || out_h > src_h;
    {
        let mut applied = APPLIED.lock();
        if *applied == Some(want_scaling) {
            return;
        }
        *applied = Some(want_scaling);
    }

    let vf = if want_scaling { scaled } else { plain };
    if let Err(error) = mpv.set_property_string_async(FIRE_AND_FORGET_REPLY, "vf", vf) {
        tracing::warn!(target: "mpv", "RTX Super Resolution scaling not switched: {error}");
        return;
    }
    if want_scaling {
        tracing::info!(
            target: "mpv",
            "RTX Super Resolution scaling on: {src_w}x{src_h} -> output {out_w}x{out_h}"
        );
    } else {
        tracing::info!(
            target: "mpv",
            "RTX Super Resolution scaling off: {src_w}x{src_h} is not smaller than output {out_w}x{out_h}; upscaling would be discarded"
        );
    }
}

/// The buffer figures handed to the web UI. Fields mpv documents as "missing if
/// unavailable" stay `Option`, so the JS side can render a dash instead of
/// inventing a zero.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct BufferStats {
    fw_bytes: Option<i64>,
    max_bytes: i64,
    rate_bps: Option<i64>,
    seconds: Option<f64>,
    eof_cached: bool,
    underrun: bool,
    idle: bool,
}

/// Forward the demuxer's buffer figures to the web UI (Playback Info): how many
/// bytes are queued ahead of the decoder, how much media that is, and how fast
/// the buffer is filling.
///
/// mpv fires `demuxer-cache-state` on every demuxer update — far more often than
/// a stats panel can use — so this throttles to about one push per second, which
/// is also the window `raw-input-rate` is measured over. Fields mpv documents as
/// "missing if unavailable" are forwarded as `null`; the JS side renders those as
/// a dash instead of inventing a zero.
fn push_buffer_stats(playback: &CoordinatorHandle, value: &PropertyValue) {
    const MIN_INTERVAL: Duration = Duration::from_millis(900);
    static LAST: parking_lot::Mutex<Option<Instant>> = parking_lot::Mutex::new(None);

    let PropertyValue::Node(node) = value else {
        return;
    };
    {
        let now = Instant::now();
        let mut last = LAST.lock();
        if let Some(prev) = *last
            && now.duration_since(prev) < MIN_INTERVAL
        {
            return;
        }
        *last = Some(now);
    }
    // `fw-bytes` and `raw-input-rate` are documented as INT64, `cache-duration`
    // as DOUBLE; read either shape so a type change upstream degrades to a
    // missing row rather than a wrong one.
    let int_field = |key: &str| {
        node.get(key)
            .and_then(|v| v.as_int().or_else(|| v.as_double().map(|d| d as i64)))
    };
    let flag_field = |key: &str| node.get(key).and_then(jfn_mpv::Node::as_flag);
    let payload = BufferStats {
        fw_bytes: int_field("fw-bytes"),
        max_bytes: jfn_mpv::boot::forward_buffer_bytes(),
        rate_bps: int_field("raw-input-rate"),
        seconds: node
            .get("cache-duration")
            .and_then(jfn_mpv::Node::as_double),
        eof_cached: flag_field("eof-cached").unwrap_or(false),
        underrun: flag_field("underrun").unwrap_or(false),
        idle: flag_field("idle").unwrap_or(false),
    };
    // Emitted into JS source, so it goes through the JS-safe encoder rather
    // than plain JSON.
    let Ok(json) = jfn_js_json::to_js_json(&payload) else {
        return;
    };
    playback.push_script(&format!(
        "window._nativeBufferStats&&window._nativeBufferStats({json})"
    ));
}

/// One-shot: if RTX was enabled in settings but skipped because no NVIDIA GPU is
/// present (see `jfn_mpv::boot::probe_nvidia_adapter`), tell the web UI so
/// Playback Info shows "Unsupported" rather than a misleading "On". Driven off the
/// first `time-pos` tick, by which point a file is playing and the CEF page —
/// which renders the player UI itself — is guaranteed loaded, so the push lands.
fn push_rtx_skip_status_once(playback: &CoordinatorHandle) {
    static PUSHED: AtomicBool = AtomicBool::new(false);
    if PUSHED.swap(true, Ordering::Relaxed) {
        return;
    }
    let push = |feature: &str| {
        playback.push_script(&format!(
            "window._nativeRtxStatus&&window._nativeRtxStatus('{feature}','unsupported')"
        ));
    };
    if jfn_mpv::boot::rtx_skipped_no_gpu_vsr() {
        push("vsr");
    }
    if jfn_mpv::boot::rtx_skipped_no_gpu_hdr() {
        push("hdr");
    }
}

/// Adapter for [`jfn_mpv::set_log_observer`]. The event loop forwards log
/// messages straight to tracing rather than to consumers, but mpv's log is the
/// only place `d3d11vpp` reports whether RTX actually engaged, so tap it here.
fn observe_mpv_log(msg: &jfn_mpv::LogMessage) {
    if let Some(playback) = RTX_LOG_PAGE.get() {
        report_rtx_status_from_log(playback, &msg.text);
    }
}

/// Feeds the Playback Info panel from the property changes it is drawn from.
fn push_stats(playback: &CoordinatorHandle, mpv: &Handle, id: u64, value: &PropertyValue) {
    use crate::ingest::observe_id::{
        CACHE_STATE, TIME_POS, VIDEO_OUT_PARAMS, VIDEO_PARAMS, VIDEO_TARGET_PARAMS,
    };
    match id {
        TIME_POS => {
            push_rtx_skip_status_once(playback);
            push_gpu_load(playback);
        }
        CACHE_STATE => push_buffer_stats(playback, value),
        VIDEO_PARAMS | VIDEO_OUT_PARAMS | VIDEO_TARGET_PARAMS => {
            push_video_pipeline(playback, mpv, id, value);
        }
        _ => {}
    }
}

/// Body of the ingest thread. It makes synchronous platform calls, so it
/// keeps its own thread; the body is one async loop on that thread's private
/// runtime.
///
/// Nothing mpv reports ends the app but its own shutdown: a subtitle file that
/// does not load or a refused seek is logged and playback goes on.
async fn ingest_events(
    mut events: UnboundedReceiver<Event>,
    mpv: &Handle,
    playback: &CoordinatorHandle,
    mut theme_color: watch::Receiver<Rgb>,
) {
    theme_color.mark_changed();
    loop {
        let event = tokio::select! {
            Ok(()) = theme_color.changed() => {
                let color = theme_color.borrow_and_update().to_string();
                if let Err(error) =
                    mpv.set_property_string_async(FIRE_AND_FORGET_REPLY, "background-color", &color)
                {
                    tracing::warn!(target: "mpv", "background color: {error}");
                }
                continue;
            }
            event = events.recv() => event,
        };
        let Some(event) = event else {
            playback.shutdown().request();
            return;
        };
        let Some(lease) = playback.platform().lease() else {
            return;
        };
        if let Event::PropertyChange { id, ref value, .. } = event {
            if id == crate::ingest::observe_id::FULLSCREEN
                && let PropertyValue::Flag(fullscreen) = *value
                && let Err(error) = lease.platform().set_fullscreen(fullscreen)
            {
                playback.shutdown().report(&error);
            }
            push_stats(playback, mpv, id, value);
        }
        match playback.ingest_mpv_event(&event, lease.platform()).await {
            Ok(ControlFlow::Continue(()))
            | Err(IngestError::Scale(
                WindowStateError::NoWindow | WindowStateError::WebOffsetUnstated,
            )) => {}
            Ok(ControlFlow::Break(())) => {
                tracing::info!(target: "mpv", "MPV_EVENT_SHUTDOWN received");
                playback.shutdown().request();
                return;
            }
            // mpv logs the refusal itself; a track that is already gone or a
            // seek before the file is open is routine.
            Err(error @ IngestError::Refused(_)) => {
                tracing::debug!(target: "mpv", "{error}");
            }
            Err(error) => tracing::warn!(target: "mpv", "event not taken: {error}"),
        }
    }
}
