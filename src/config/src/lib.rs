use jfn_paths::Directories;
use jfn_platform_abi::{
    LogicalSize, PhysicalSize, ScreenName, WindowDecorations, WindowPlacement, WindowPos,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use std::fs;
use std::path::PathBuf;
use std::thread::JoinHandle;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::watch;

mod hardware_decode;
pub use hardware_decode::{Hwdec, UnknownHwdec, hwdec_options};

const DEVICE_NAME_MAX: usize = 64;

/// Forward playback buffer (`--demuxer-max-bytes`) in MiB.
///
/// Jellyfin Media Player exposed this as a "cache size" setting;
/// jellium-desktop dropped it, so the RTX fork brings it back. Bounds match the
/// values offered in the settings UI.
pub const CACHE_SIZE_MB_DEFAULT: i32 = 256;
pub const CACHE_SIZE_MB_MIN: i32 = 32;
pub const CACHE_SIZE_MB_MAX: i32 = 4096;

/// Clamp a requested buffer size into the supported range. Out-of-range values
/// (hand-edited config, stale UI) fall back to the nearest bound rather than
/// handing mpv something absurd.
fn clamp_cache_size(mb: i32) -> i32 {
    mb.clamp(CACHE_SIZE_MB_MIN, CACHE_SIZE_MB_MAX)
}

#[derive(Clone, Debug, Default)]
pub struct JfnWindowGeometry {
    pub logical: Option<LogicalSize>,
    pub physical: Option<PhysicalSize>,
    pub placement: Option<WindowPlacement>,
    pub maximized: bool,
}

#[derive(Clone, Debug, Default)]
struct SettingsData {
    fork: ForkSettings,
    server_url: String,
    hwdec: Hwdec,
    audio_passthrough: String,
    audio_channels: String,
    log_level: String,
    device_name: String,
    window: JfnWindowGeometry,
    chrome: Chrome,
    audio_exclusive: bool,
    disable_gpu_compositing: bool,
    force_transcoding: bool,
}

/// The settings this fork adds.
#[derive(Clone, Debug)]
struct ForkSettings {
    window_fullscreen: bool,
    hw_direct_play_only: bool,
    rtx: RtxVideo,
    cache_size_mb: i32,
}

/// Which NVIDIA RTX video enhancements are on.
#[derive(Clone, Copy, Debug, Default)]
struct RtxVideo {
    vsr: bool,
    hdr: bool,
}

impl Default for ForkSettings {
    fn default() -> Self {
        Self {
            window_fullscreen: false,
            hw_direct_play_only: true,
            rtx: RtxVideo::default(),
            cache_size_mb: CACHE_SIZE_MB_DEFAULT,
        }
    }
}

/// How the window's frame and the page's scrollbar are drawn.
#[derive(Clone, Debug)]
struct Chrome {
    transparent_titlebar: bool,
    decorations: Option<WindowDecorations>,
    hide_scrollbar: bool,
}

impl Default for Chrome {
    fn default() -> Self {
        Self {
            transparent_titlebar: true,
            decorations: None,
            hide_scrollbar: true,
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
struct SettingsFile {
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    server_url: Option<String>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_width: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_height: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_logical_width: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_logical_height: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_x: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_y: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_screen: Option<String>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_maximized: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    window_fullscreen: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    hwdec: Option<Hwdec>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    audio_passthrough: Option<String>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    audio_exclusive: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    audio_channels: Option<String>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    disable_gpu_compositing: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    transparent_titlebar: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    log_level: Option<String>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    force_transcoding: Option<bool>,

    #[serde(
        deserialize_with = "lenient_decorations",
        skip_serializing_if = "Option::is_none"
    )]
    window_decorations: Option<WindowDecorations>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    hide_scrollbar: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    hw_direct_play_only: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    rtx_vsr: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    rtx_hdr: Option<bool>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    cache_size: Option<i32>,

    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    device_name: Option<String>,
}

/// Reads any JSON value and yields `None` unless it deserializes as `T`.
///
/// A key of the wrong type is ignored instead of failing the whole load: a
/// settings file written by an older release must never keep the app from
/// starting.
fn lenient<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).ok())
}

/// Decoration names outside the wire contract are ignored like any other
/// malformed key.
fn lenient_decorations<'de, D>(deserializer: D) -> Result<Option<WindowDecorations>, D::Error>
where
    D: Deserializer<'de>,
{
    let name: Option<String> = lenient(deserializer)?;
    Ok(name.as_deref().and_then(WindowDecorations::parse))
}

/// The web UI's view of the settings this fork adds.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ForkWebSettings {
    hw_direct_play_only: bool,
    rtx_vsr: bool,
    rtx_hdr: bool,
    cache_size: i32,
}

/// The settings blob the web UI parses. `windowDecorations` is absent:
/// resolving its effective value needs the Platform default, unavailable in
/// the CEF renderer where this is built.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CliSettings<'a> {
    hwdec: Hwdec,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_passthrough: Option<&'a str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_exclusive: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    audio_channels: Option<&'a str>,

    #[serde(skip_serializing_if = "Option::is_none")]
    disable_gpu_compositing: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    transparent_titlebar: Option<bool>,

    #[serde(skip_serializing_if = "Option::is_none")]
    log_level: Option<&'a str>,

    force_transcoding: bool,

    hide_scrollbar: bool,

    #[serde(flatten)]
    fork: ForkWebSettings,

    #[serde(skip_serializing_if = "Option::is_none")]
    device_name: Option<&'a str>,

    device_name_default: String,

    hwdec_options: &'static [&'static str],
}

impl SettingsData {
    fn overlay(&mut self, file: SettingsFile) {
        if let Some(v) = file.server_url {
            self.server_url = v;
        }
        if let Some(v) = file.hwdec {
            self.hwdec = v;
        }
        if let Some(v) = file.audio_passthrough {
            self.audio_passthrough = v;
        }
        if let Some(v) = file.audio_channels {
            self.audio_channels = v;
        }
        if let Some(v) = file.log_level {
            self.log_level = v;
        }
        if let Some(mut v) = file.device_name {
            truncate_device_name(&mut v);
            self.device_name = v;
        }
        match (file.window_width, file.window_height) {
            (None, None) => {}
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                self.window.physical = Some(PhysicalSize { w, h });
            }
            _ => {
                eprintln!("[config] windowWidth/windowHeight ignored");
                self.window.physical = None;
            }
        }
        match (file.window_logical_width, file.window_logical_height) {
            (None, None) => {}
            (Some(w), Some(h)) if w > 0 && h > 0 => {
                self.window.logical = Some(LogicalSize { w, h });
            }
            _ => {
                eprintln!("[config] windowLogicalWidth/windowLogicalHeight ignored");
                self.window.logical = None;
            }
        }
        let screen = file.window_screen.and_then(ScreenName::new);
        match (file.window_x, file.window_y) {
            (None, None) => {
                if screen.is_some() {
                    eprintln!("[config] windowScreen ignored: no windowX/windowY is saved");
                }
            }
            (Some(x), Some(y)) => {
                self.window.placement = Some(WindowPlacement::new(screen, WindowPos { x, y }));
            }
            (Some(_), None) | (None, Some(_)) => {
                eprintln!("[config] windowX/windowY ignored: only one is saved");
                self.window.placement = None;
            }
        }
        if let Some(v) = file.window_maximized {
            self.window.maximized = v;
        }
        if let Some(v) = file.audio_exclusive {
            self.audio_exclusive = v;
        }
        if let Some(v) = file.disable_gpu_compositing {
            self.disable_gpu_compositing = v;
        }
        if let Some(v) = file.transparent_titlebar {
            self.chrome.transparent_titlebar = v;
        }
        if let Some(v) = file.force_transcoding {
            self.force_transcoding = v;
        }
        if let Some(v) = file.window_decorations {
            self.chrome.decorations = Some(v);
        }
        if let Some(v) = file.hide_scrollbar {
            self.chrome.hide_scrollbar = v;
        }
        if let Some(v) = file.window_fullscreen {
            self.fork.window_fullscreen = v;
        }
        if let Some(v) = file.hw_direct_play_only {
            self.fork.hw_direct_play_only = v;
        }
        if let Some(v) = file.rtx_vsr {
            self.fork.rtx.vsr = v;
        }
        if let Some(v) = file.rtx_hdr {
            self.fork.rtx.hdr = v;
        }
        if let Some(v) = file.cache_size {
            self.fork.cache_size_mb = clamp_cache_size(v);
        }
    }

    fn to_file(&self) -> SettingsFile {
        SettingsFile {
            server_url: Some(self.server_url.clone()),
            window_width: self.window.physical.map(|s| s.w),
            window_height: self.window.physical.map(|s| s.h),
            window_logical_width: self.window.logical.map(|s| s.w),
            window_logical_height: self.window.logical.map(|s| s.h),
            window_x: self.window.placement.as_ref().map(|p| p.position().x),
            window_y: self.window.placement.as_ref().map(|p| p.position().y),
            window_screen: self
                .window
                .placement
                .as_ref()
                .and_then(WindowPlacement::screen)
                .map(|s| s.as_str().to_owned()),
            window_maximized: Some(self.window.maximized),
            window_fullscreen: self.fork.window_fullscreen.then_some(true),
            hwdec: (self.hwdec != Hwdec::default()).then_some(self.hwdec),
            audio_passthrough: (!self.audio_passthrough.is_empty())
                .then(|| self.audio_passthrough.clone()),
            audio_exclusive: self.audio_exclusive.then_some(true),
            audio_channels: (!self.audio_channels.is_empty()).then(|| self.audio_channels.clone()),
            disable_gpu_compositing: self.disable_gpu_compositing.then_some(true),
            transparent_titlebar: (!self.chrome.transparent_titlebar).then_some(false),
            log_level: (!self.log_level.is_empty()).then(|| self.log_level.clone()),
            force_transcoding: self.force_transcoding.then_some(true),
            window_decorations: self.chrome.decorations,
            hide_scrollbar: (!self.chrome.hide_scrollbar).then_some(false),
            hw_direct_play_only: (!self.fork.hw_direct_play_only).then_some(false),
            rtx_vsr: self.fork.rtx.vsr.then_some(true),
            rtx_hdr: self.fork.rtx.hdr.then_some(true),
            cache_size: (self.fork.cache_size_mb != CACHE_SIZE_MB_DEFAULT)
                .then_some(self.fork.cache_size_mb),
            device_name: (!self.device_name.is_empty()).then(|| self.device_name.clone()),
        }
    }

    fn cli_json(&self) -> Result<String, SettingsError> {
        let view = CliSettings {
            hwdec: self.hwdec,
            audio_passthrough: (!self.audio_passthrough.is_empty())
                .then_some(self.audio_passthrough.as_str()),
            audio_exclusive: self.audio_exclusive.then_some(true),
            audio_channels: (!self.audio_channels.is_empty())
                .then_some(self.audio_channels.as_str()),
            disable_gpu_compositing: self.disable_gpu_compositing.then_some(true),
            transparent_titlebar: (!self.chrome.transparent_titlebar).then_some(false),
            log_level: (!self.log_level.is_empty()).then_some(self.log_level.as_str()),
            force_transcoding: self.force_transcoding,
            hide_scrollbar: self.chrome.hide_scrollbar,
            fork: ForkWebSettings {
                hw_direct_play_only: self.fork.hw_direct_play_only,
                rtx_vsr: self.fork.rtx.vsr,
                rtx_hdr: self.fork.rtx.hdr,
                cache_size: self.fork.cache_size_mb,
            },
            device_name: (!self.device_name.is_empty()).then_some(self.device_name.as_str()),
            device_name_default: default_device_name()?,
            hwdec_options: hwdec_options(),
        };
        serde_json::to_string(&view).map_err(SettingsError::Encode)
    }
}

/// The settings read from their file, with every change made since.
pub struct Settings {
    data: SettingsData,
    /// The file they were read from and are saved to.
    path: PathBuf,
}

/// The settings as they are now, shared by everything that reads or changes
/// them. Every clone names the same settings.
#[derive(Clone)]
pub struct CurrentSettings {
    values: watch::Sender<Settings>,
    saves: UnboundedSender<SaveRequest>,
}

impl CurrentSettings {
    /// Reads the settings as they are now. They cannot change until `read`
    /// returns, and nothing it returns can hold them.
    pub fn read<T>(&self, read: impl FnOnce(&Settings) -> T) -> T {
        read(&self.values.borrow())
    }

    /// Follows every change made to the settings from now on.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<Settings> {
        self.values.subscribe()
    }

    /// Changes the settings and saves them.
    ///
    /// # Errors
    /// Fails once the writer has ended.
    pub fn change(&self, change: impl FnOnce(&mut Settings)) -> Result<(), SettingsError> {
        self.values.send_modify(change);
        self.save()
    }

    /// Saves the settings as they are now.
    ///
    /// # Errors
    /// Fails once the writer has ended.
    pub fn save(&self) -> Result<(), SettingsError> {
        self.saves
            .send(SaveRequest::Save)
            .map_err(|_ended| SettingsError::WorkerStopped)
    }
}

enum SaveRequest {
    Save,
    Stop,
}

/// Owns the settings file: the only writer of it, on a thread of its own. Saves
/// requested while a write runs are written as one, the newest.
pub struct SettingsWriter {
    current: CurrentSettings,
    worker: JoinHandle<()>,
}

impl SettingsWriter {
    /// `on_failure` takes each failed save, on the writer's thread. The writer
    /// goes on to the saves requested after it.
    ///
    /// # Errors
    /// Fails when the writer's runtime or thread cannot be created.
    pub fn start(
        settings: Settings,
        on_failure: impl Fn(SettingsError) + Send + 'static,
    ) -> Result<Self, SettingsError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(SettingsError::WorkerRuntime)?;
        let (values, newest) = watch::channel(settings);
        let (saves, requested) = unbounded_channel();
        let worker = std::thread::Builder::new()
            .name("settings-writer".into())
            .spawn(move || runtime.block_on(write_requested(requested, newest, on_failure)))
            .map_err(SettingsError::WorkerThread)?;
        Ok(Self {
            current: CurrentSettings { values, saves },
            worker,
        })
    }

    #[must_use]
    pub fn current(&self) -> CurrentSettings {
        self.current.clone()
    }

    /// Writes the saves requested so far, then ends the writer. Later requests
    /// fail.
    ///
    /// # Errors
    /// Fails when the writer's thread panicked.
    pub fn stop(self) -> Result<(), SettingsError> {
        let stopping = self.current.saves.send(SaveRequest::Stop);
        self.worker
            .join()
            .map_err(|_panic| SettingsError::WorkerPanicked)?;
        stopping.map_err(|_ended| SettingsError::WorkerStopped)
    }
}

async fn write_requested(
    mut requested: UnboundedReceiver<SaveRequest>,
    newest: watch::Receiver<Settings>,
    on_failure: impl Fn(SettingsError),
) {
    let mut unsaved = false;
    loop {
        // Waits only with nothing left to write.
        let request = if unsaved {
            requested.try_recv().ok()
        } else {
            match requested.recv().await {
                Some(request) => Some(request),
                None => return,
            }
        };
        match request {
            Some(SaveRequest::Save) => unsaved = true,
            // What was requested before the close is still received.
            Some(SaveRequest::Stop) => requested.close(),
            None => {
                unsaved = false;
                if let Err(error) = write_newest(&newest) {
                    on_failure(error);
                }
            }
        }
    }
}

fn write_newest(newest: &watch::Receiver<Settings>) -> Result<(), SettingsError> {
    // Released before the write, so no change waits for the disk.
    let (path, file) = {
        let settings = newest.borrow();
        (settings.path.clone(), settings.data.to_file())
    };
    let mut text = serde_json::to_string_pretty(&file).map_err(SettingsError::Encode)?;
    text.push('\n');
    jfn_paths::write_atomic(&path, text.as_bytes())
        .map_err(|source| SettingsError::Write { path, source })
}

#[derive(Debug, thiserror::Error)]
#[error("this machine's name: {0}")]
pub struct DeviceNameError(#[from] std::env::VarError);

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("config directory: {0}")]
    Directory(#[source] std::io::Error),
    #[error(transparent)]
    DeviceName(#[from] DeviceNameError),
    #[error("settings encoding: {0}")]
    Encode(#[source] serde_json::Error),
    #[error("settings write to {}: {source}", path.display())]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("settings writer runtime: {0}")]
    WorkerRuntime(#[source] std::io::Error),
    #[error("settings writer thread: {0}")]
    WorkerThread(#[source] std::io::Error),
    #[error("the settings writer has stopped")]
    WorkerStopped,
    #[error("the settings writer panicked")]
    WorkerPanicked,
}

macro_rules! string_accessors {
    ($getter:ident, $setter:ident) => {
        #[must_use]
        pub fn $getter(&self) -> &str {
            &self.data.$getter
        }
        pub fn $setter(&mut self, v: &str) {
            self.data.$getter = v.to_string();
        }
    };
}

macro_rules! bool_accessors {
    ($getter:ident, $setter:ident, $($field:ident).+) => {
        #[must_use]
        pub const fn $getter(&self) -> bool {
            self.data.$($field).+
        }
        pub const fn $setter(&mut self, v: bool) {
            self.data.$($field).+ = v;
        }
    };
}

impl Settings {
    /// Reads the settings file in the config directory. Missing keys keep their
    /// defaults, so does every key when the file does not exist yet or cannot be
    /// read, and so does a single key whose value is not one the setting takes.
    ///
    /// # Errors
    /// Fails when there is no config directory.
    pub fn load(directories: &Directories) -> Result<Self, SettingsError> {
        let path = directories
            .config_dir()
            .map_err(SettingsError::Directory)?
            .join("settings.json");
        let mut data = SettingsData::default();
        match fs::read_to_string(&path) {
            Ok(contents) => match serde_json::from_str::<SettingsFile>(&contents) {
                Ok(file) => data.overlay(file),
                Err(error) => eprintln!("[config] {} ignored: {error}", path.display()),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => eprintln!("[config] {} ignored: {error}", path.display()),
        }
        Ok(Self { data, path })
    }

    string_accessors!(server_url, set_server_url);

    #[must_use]
    pub const fn hwdec(&self) -> Hwdec {
        self.data.hwdec
    }

    pub const fn set_hwdec(&mut self, v: Hwdec) {
        self.data.hwdec = v;
    }

    string_accessors!(audio_passthrough, set_audio_passthrough);
    string_accessors!(audio_channels, set_audio_channels);
    string_accessors!(log_level, set_log_level);

    #[must_use]
    pub fn device_name(&self) -> &str {
        &self.data.device_name
    }

    /// Setter for `device_name`.
    ///
    /// Trims and collapses whitespace, truncates to the
    /// server's 64-char `DeviceName` column limit, and clears the override when the
    /// result matches `platform_default` (so hostname changes propagate
    /// automatically on the next launch).
    pub fn set_device_name(&mut self, raw: &str, platform_default: &str) {
        self.data.device_name = normalize_device_name(raw, platform_default);
    }

    bool_accessors!(audio_exclusive, set_audio_exclusive, audio_exclusive);
    bool_accessors!(
        transparent_titlebar,
        set_transparent_titlebar,
        chrome.transparent_titlebar
    );
    bool_accessors!(force_transcoding, set_force_transcoding, force_transcoding);

    /// The user's explicit decoration choice, unresolved; `None` when unset.
    #[must_use]
    pub const fn configured_window_decorations(&self) -> Option<WindowDecorations> {
        self.data.chrome.decorations
    }

    pub const fn set_window_decorations(&mut self, v: Option<WindowDecorations>) {
        self.data.chrome.decorations = v;
    }

    bool_accessors!(hide_scrollbar, set_hide_scrollbar, chrome.hide_scrollbar);
    bool_accessors!(
        window_fullscreen,
        set_window_fullscreen,
        fork.window_fullscreen
    );
    bool_accessors!(
        hw_direct_play_only,
        set_hw_direct_play_only,
        fork.hw_direct_play_only
    );
    bool_accessors!(rtx_vsr, set_rtx_vsr, fork.rtx.vsr);
    bool_accessors!(rtx_hdr, set_rtx_hdr, fork.rtx.hdr);

    /// Forward playback buffer in MiB; always within
    /// [`CACHE_SIZE_MB_MIN`]..=[`CACHE_SIZE_MB_MAX`].
    #[must_use]
    pub const fn cache_size_mb(&self) -> i32 {
        self.data.fork.cache_size_mb
    }

    pub fn set_cache_size_mb(&mut self, mb: i32) {
        self.data.fork.cache_size_mb = clamp_cache_size(mb);
    }

    #[must_use]
    pub const fn window_geometry(&self) -> &JfnWindowGeometry {
        &self.data.window
    }

    pub fn set_window_geometry(&mut self, g: JfnWindowGeometry) {
        self.data.window = g;
    }

    /// # Errors
    /// Fails when this machine's name cannot be read or the settings cannot be
    /// encoded.
    pub fn cli_json(&self) -> Result<String, SettingsError> {
        self.data.cli_json()
    }
}

/// Clamp to the server's 64-byte `DeviceName` column, never splitting a
/// character.
fn truncate_device_name(s: &mut String) {
    if s.len() <= DEVICE_NAME_MAX {
        return;
    }
    let mut end = DEVICE_NAME_MAX;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s.truncate(end);
}

/// # Errors
/// Fails when the hostname is not Unicode.
#[cfg(unix)]
pub fn default_device_name() -> Result<String, DeviceNameError> {
    let mut s = gethostname::gethostname()
        .into_string()
        .map_err(std::env::VarError::NotUnicode)?;
    truncate_device_name(&mut s);
    Ok(s)
}

#[cfg(windows)]
pub fn default_device_name() -> Result<String, DeviceNameError> {
    let mut s = std::env::var("COMPUTERNAME")?;
    truncate_device_name(&mut s);
    Ok(s)
}

fn normalize_device_name(raw: &str, platform_default: &str) -> String {
    // Server's auth header parser preserves whitespace verbatim, so " foo "
    // would round-trip into the Devices table.
    let mut trimmed = String::with_capacity(raw.len());
    let mut in_space = true;
    for c in raw.chars() {
        let ws = matches!(c, ' ' | '\t' | '\r' | '\n' | '\u{0b}' | '\u{0c}');
        if ws {
            if !in_space {
                trimmed.push(' ');
            }
            in_space = true;
        } else {
            trimmed.push(c);
            in_space = false;
        }
    }
    if trimmed.ends_with(' ') {
        trimmed.pop();
    }
    truncate_device_name(&mut trimmed);
    if trimmed == platform_default {
        trimmed.clear();
    }
    trimmed
}

#[cfg(test)]
mod tests {
    use super::{
        LogicalSize, PhysicalSize, ScreenName, SettingsData, SettingsFile, WindowDecorations,
        WindowPlacement, WindowPos, default_device_name, normalize_device_name,
    };

    const PLATFORM: &str = "platform-host";

    /// Top-level keys in the order they appear in the text; `serde_json::Value`
    /// would reorder them.
    fn keys(json: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut depth = 0usize;
        let mut chars = json.chars();
        let mut current = String::new();
        let mut in_string = false;
        while let Some(c) = chars.next() {
            if in_string {
                match c {
                    '\\' => {
                        chars.next();
                    }
                    '"' => in_string = false,
                    _ => current.push(c),
                }
                continue;
            }
            match c {
                '"' => {
                    in_string = true;
                    current.clear();
                }
                ':' if depth == 1 => out.push(std::mem::take(&mut current)),
                '{' | '[' => depth += 1,
                '}' | ']' => depth -= 1,
                _ => {}
            }
        }
        out
    }

    fn loaded(json: &str) -> SettingsData {
        let file: SettingsFile = serde_json::from_str(json).expect("valid json");
        let mut data = SettingsData::default();
        data.overlay(file);
        data
    }

    #[test]
    fn default_settings_write_only_server_url_and_maximized() {
        let text = serde_json::to_string(&SettingsData::default().to_file()).expect("serializes");
        assert_eq!(text, r#"{"serverUrl":"","windowMaximized":false}"#);
    }

    #[test]
    fn every_key_writes_in_schema_order() {
        let data = SettingsData {
            server_url: "http://host".into(),
            hwdec: "no".parse().expect("no is offered everywhere"),
            audio_passthrough: "eac3".into(),
            audio_channels: "stereo".into(),
            log_level: "debug".into(),
            device_name: "box".into(),
            window: super::JfnWindowGeometry {
                logical: Some(LogicalSize { w: 5, h: 6 }),
                physical: Some(PhysicalSize { w: 3, h: 4 }),
                placement: Some(WindowPlacement::new(
                    ScreenName::new("DISPLAY2".into()),
                    WindowPos { x: 1, y: 2 },
                )),
                maximized: true,
            },
            chrome: super::Chrome {
                transparent_titlebar: false,
                decorations: Some(WindowDecorations::ServerThemed),
                hide_scrollbar: false,
            },
            fork: super::ForkSettings {
                window_fullscreen: true,
                hw_direct_play_only: false,
                rtx: super::RtxVideo {
                    vsr: true,
                    hdr: true,
                },
                cache_size_mb: 512,
            },
            audio_exclusive: true,
            disable_gpu_compositing: true,
            force_transcoding: true,
        };
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert_eq!(
            keys(&text),
            [
                "serverUrl",
                "windowWidth",
                "windowHeight",
                "windowLogicalWidth",
                "windowLogicalHeight",
                "windowX",
                "windowY",
                "windowScreen",
                "windowMaximized",
                "windowFullscreen",
                "hwdec",
                "audioPassthrough",
                "audioExclusive",
                "audioChannels",
                "disableGpuCompositing",
                "transparentTitlebar",
                "logLevel",
                "forceTranscoding",
                "windowDecorations",
                "hideScrollbar",
                "hwDirectPlayOnly",
                "rtxVsr",
                "rtxHdr",
                "cacheSize",
                "deviceName",
            ]
        );
        assert!(text.contains(r#""windowDecorations":"serverThemed""#));
    }

    #[test]
    fn absent_keys_leave_defaults() {
        let data = loaded(r#"{"serverUrl":"http://host"}"#);
        assert_eq!(data.server_url, "http://host");
        assert!(data.chrome.transparent_titlebar);
        assert!(data.chrome.hide_scrollbar);
        assert!(data.fork.hw_direct_play_only);
        assert_eq!(data.window.placement, None);
    }

    #[test]
    fn transparent_titlebar_false_round_trips_and_true_is_omitted() {
        let false_data = loaded(r#"{"transparentTitlebar":false}"#);
        assert!(!false_data.chrome.transparent_titlebar);
        let false_json = serde_json::to_string(&false_data.to_file()).expect("serializes");
        assert!(false_json.contains(r#""transparentTitlebar":false"#));
        assert!(!loaded(&false_json).chrome.transparent_titlebar);

        let true_json =
            serde_json::to_string(&SettingsData::default().to_file()).expect("serializes");
        assert!(!true_json.contains("transparentTitlebar"));
        assert!(loaded(&true_json).chrome.transparent_titlebar);
    }

    #[test]
    fn wrong_typed_key_is_ignored_and_rest_of_file_loads() {
        let data = loaded(concat!(
            r#"{"windowWidth":"wide","windowHeight":900,"#,
            r#""serverUrl":"http://host","hideScrollbar":7}"#,
        ));
        assert_eq!(data.window.physical, None);
        assert!(data.chrome.hide_scrollbar);
        assert_eq!(data.server_url, "http://host");
    }

    #[test]
    fn window_sizes_load_only_with_both_axes_positive() {
        let data = loaded(concat!(
            r#"{"windowWidth":1600,"windowHeight":900,"#,
            r#""windowLogicalWidth":1280,"windowLogicalHeight":720}"#,
        ));
        assert_eq!(data.window.physical, Some(PhysicalSize { w: 1600, h: 900 }));
        assert_eq!(data.window.logical, Some(LogicalSize { w: 1280, h: 720 }));

        for json in [
            r#"{"windowWidth":1600,"windowLogicalWidth":1280}"#,
            concat!(
                r#"{"windowWidth":0,"windowHeight":900,"#,
                r#""windowLogicalWidth":1280,"windowLogicalHeight":0}"#,
            ),
            concat!(
                r#"{"windowWidth":-1600,"windowHeight":900,"#,
                r#""windowLogicalWidth":1280,"windowLogicalHeight":-720}"#,
            ),
        ] {
            let data = loaded(json);
            assert_eq!(data.window.physical, None, "{json}");
            assert_eq!(data.window.logical, None, "{json}");
            let text = serde_json::to_string(&data.to_file()).expect("serializes");
            assert!(!text.contains("windowWidth"), "{json}");
            assert!(!text.contains("windowLogicalWidth"), "{json}");
        }
    }

    #[test]
    fn a_negative_window_position_round_trips() {
        let data = loaded(r#"{"windowX":-1920,"windowY":-40}"#);
        assert_eq!(
            data.window.placement,
            Some(WindowPlacement::new(None, WindowPos { x: -1920, y: -40 }))
        );
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert!(text.contains(r#""windowX":-1920,"windowY":-40"#));
        assert!(!text.contains("windowScreen"));
    }

    #[test]
    fn a_window_screen_round_trips_with_its_position() {
        let data = loaded(r#"{"windowX":100,"windowY":50,"windowScreen":"\\\\.\\DISPLAY2"}"#);
        let expected = Some(WindowPlacement::new(
            ScreenName::new(r"\\.\DISPLAY2".into()),
            WindowPos { x: 100, y: 50 },
        ));
        assert_eq!(data.window.placement, expected);
        let text = serde_json::to_string(&data.to_file()).expect("serializes");
        assert!(text.contains(r#""windowX":100,"windowY":50,"windowScreen":"\\\\.\\DISPLAY2""#));
        assert_eq!(loaded(&text).window.placement, expected);
    }

    #[test]
    fn an_absent_or_empty_window_screen_names_the_primary() {
        for json in [
            r#"{"windowX":100,"windowY":50}"#,
            r#"{"windowX":100,"windowY":50,"windowScreen":""}"#,
            r#"{"windowX":100,"windowY":50,"windowScreen":7}"#,
        ] {
            let data = loaded(json);
            assert_eq!(
                data.window.placement,
                Some(WindowPlacement::new(None, WindowPos { x: 100, y: 50 })),
                "{json}"
            );
            let text = serde_json::to_string(&data.to_file()).expect("serializes");
            assert!(!text.contains("windowScreen"), "{json}");
        }
    }

    #[test]
    fn a_window_screen_without_a_position_is_ignored() {
        for json in [
            r#"{"windowScreen":"DISPLAY2"}"#,
            r#"{"windowX":100,"windowScreen":"DISPLAY2"}"#,
        ] {
            let data = loaded(json);
            assert_eq!(data.window.placement, None, "{json}");
            let text = serde_json::to_string(&data.to_file()).expect("serializes");
            assert!(!text.contains("windowScreen"), "{json}");
        }
    }

    #[test]
    fn unknown_keys_and_unknown_decorations_are_ignored() {
        let data = loaded(r#"{"nope":1,"windowDecorations":"fancy","serverUrl":"u"}"#);
        assert_eq!(data.chrome.decorations, None);
        assert_eq!(data.server_url, "u");
    }

    #[test]
    fn overlong_device_name_loads_truncated_on_char_boundary() {
        let ascii = "x".repeat(100);
        let data = loaded(&format!(r#"{{"deviceName":"{ascii}"}}"#));
        assert_eq!(data.device_name, "x".repeat(64));

        let multibyte = "é".repeat(40);
        let data = loaded(&format!(r#"{{"deviceName":"{multibyte}"}}"#));
        assert!(data.device_name.len() <= 64);
        assert_eq!(data.device_name, "é".repeat(32));
    }

    #[test]
    fn cli_json_emits_the_web_ui_contract() {
        let data = SettingsData {
            chrome: super::Chrome {
                transparent_titlebar: false,
                ..super::Chrome::default()
            },
            device_name: "box".into(),
            ..SettingsData::default()
        };
        let text = data.cli_json().expect("serializes");
        assert_eq!(
            keys(&text),
            [
                "hwdec",
                "transparentTitlebar",
                "forceTranscoding",
                "hideScrollbar",
                "hwDirectPlayOnly",
                "rtxVsr",
                "rtxHdr",
                "cacheSize",
                "deviceName",
                "deviceNameDefault",
                "hwdecOptions",
            ]
        );
        let options = serde_json::to_string(super::hwdec_options()).expect("serializes");
        assert!(text.contains(&format!(r#""hwdecOptions":{options}"#)));
        assert!(text.contains(&format!(
            r#""deviceNameDefault":"{}""#,
            default_device_name().expect("the hostname is Unicode")
        )));
    }

    #[test]
    fn trims_leading_and_trailing_whitespace() {
        assert_eq!(normalize_device_name("  foo  ", PLATFORM), "foo");
        assert_eq!(normalize_device_name("\t\nfoo\r\n", PLATFORM), "foo");
    }

    #[test]
    fn collapses_internal_whitespace_runs() {
        assert_eq!(normalize_device_name("foo  bar", PLATFORM), "foo bar");
        assert_eq!(normalize_device_name("foo\t\tbar", PLATFORM), "foo bar");
        assert_eq!(
            normalize_device_name("foo \t\nbar   baz", PLATFORM),
            "foo bar baz"
        );
    }

    #[test]
    fn whitespace_only_is_empty() {
        assert_eq!(normalize_device_name("   \t\n  ", PLATFORM), "");
    }

    #[test]
    fn preserves_single_internal_spaces() {
        assert_eq!(
            normalize_device_name("Andrew's MacBook Pro", PLATFORM),
            "Andrew's MacBook Pro"
        );
    }

    #[test]
    fn clamps_to_64_chars() {
        let long_name = "x".repeat(100);
        assert_eq!(normalize_device_name(&long_name, PLATFORM), "x".repeat(64));
    }

    #[test]
    fn clamps_after_whitespace_normalization() {
        let padded = format!("  {}  ", "x".repeat(70));
        assert_eq!(normalize_device_name(&padded, PLATFORM).len(), 64);
    }

    #[test]
    fn clears_override_when_value_equals_platform_default() {
        assert_eq!(normalize_device_name(PLATFORM, PLATFORM), "");
    }

    #[test]
    fn clears_override_when_whitespace_padded_default() {
        let padded = format!("  {PLATFORM}  ");
        assert_eq!(normalize_device_name(&padded, PLATFORM), "");
    }
}
