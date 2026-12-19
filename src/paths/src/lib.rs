//! Per-user filesystem locations.
//!
//! - Linux: XDG Base Directory (config/cache/state).
//! - macOS: `~/.config` for config (matches existing installs), `~/Library`
//!   for cache/logs.
//! - Windows: `%APPDATA%` for config, `%LOCALAPPDATA%` for cache/logs.
//!
//! Every directory is looked up through [`Directories`], which creates it (and
//! its parents) if missing before returning it.

use std::fs;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};

// Separate data dir from upstream jellium-desktop so the two installs don't
// share config: the upstream app rewrites settings.json without the RTX keys,
// which would silently disable RTX in this build. Keeping a distinct dir lets
// both run side by side with independent settings, cache, logs and device id.
// Old pre-rename dir was "jellyfin-desktop-rtx"; migrated on first run.
const APP_DIR_NAME: &str = "jellium-desktop-rtx";
const LOG_FILE_NAME: &str = "jellium-desktop.log";
const DEFAULT_LOG_TO_FILE: bool = cfg!(not(target_os = "linux"));

/// The directories this process keeps its files in: the ones the command line
/// names, and the user's own for the rest.
#[derive(Clone, Debug)]
pub struct Directories {
    config: Option<PathBuf>,
    cache: Option<PathBuf>,
}

struct NoDirectory;

impl From<NoDirectory> for io::Error {
    fn from(_: NoDirectory) -> Self {
        Self::new(
            io::ErrorKind::NotFound,
            "the user has no home directory to keep files in",
        )
    }
}

fn ensure(path: PathBuf) -> io::Result<PathBuf> {
    fs::create_dir_all(&path)
        .map_err(|e| io::Error::new(e.kind(), format!("create {}: {e}", path.display())))?;
    Ok(path)
}

/// # Errors
/// Fails when the temporary file cannot be created, written, synced or
/// renamed over `path`.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// `Ok(false)` means another process won the race and created `path` first.
///
/// # Errors
/// Fails when the temporary file cannot be created, written or synced, or
/// the rename fails for any reason other than `path` already existing.
pub fn write_atomic_noclobber(path: &Path, bytes: &[u8]) -> io::Result<bool> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    match tmp.persist_noclobber(path) {
        Ok(_) => Ok(true),
        Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(err) => Err(err.error),
    }
}

impl Directories {
    /// `config` and `cache` are the directories the command line names; `None`
    /// leaves the user's own.
    #[must_use]
    pub const fn new(config: Option<PathBuf>, cache: Option<PathBuf>) -> Self {
        Self { config, cache }
    }

    /// # Errors
    /// Fails when the user has no home directory or the directory cannot be
    /// created.
    pub fn config_dir(&self) -> io::Result<PathBuf> {
        match &self.config {
            Some(config) => ensure(config.clone()),
            None => ensure(imp::config_base()?.join(APP_DIR_NAME)),
        }
    }

    /// One-time settings migration from a prior install into this build's data
    /// dir ([`APP_DIR_NAME`]).
    ///
    /// On first run there are no settings yet; copy `settings.json` and device
    /// `instance.json` from the first prior install that has them, in priority
    /// order:
    ///   1. `jellyfin-desktop-rtx` — this fork's own pre-rename dir (keeps the
    ///      RTX keys and the existing server login),
    ///   2. `jellium-desktop` — upstream's current dir,
    ///   3. `jellyfin-desktop` — upstream's pre-rename dir.
    ///
    /// So the user keeps their login and preferences instead of reconfiguring.
    /// No-op when our settings already exist, when a config override is set, or
    /// when there's nothing to copy.
    ///
    /// # Errors
    /// Fails when the user has no home directory, the config directory cannot be
    /// created, or a file that should be taken over cannot be copied.
    pub fn migrate_legacy_config(&self) -> io::Result<()> {
        // A custom config override opts out — only the default location migrates.
        if self.config.is_some() {
            return Ok(());
        }
        let dst = self.config_dir()?;
        migrate_from(&imp::config_base()?, &dst)
    }

    /// # Errors
    /// Fails when the user has no home directory or the directory cannot be
    /// created.
    pub fn cache_dir(&self) -> io::Result<PathBuf> {
        match &self.cache {
            Some(cache) => ensure(cache.clone()),
            None => ensure(imp::cache_base()?.join(APP_DIR_NAME)),
        }
    }

    /// # Errors
    /// Fails when the user has no home directory or the directory cannot be
    /// created.
    pub fn log_dir(&self) -> io::Result<PathBuf> {
        ensure(imp::log_dir_path()?)
    }

    /// # Errors
    /// Fails when [`Self::config_dir`] fails or the directory cannot be created.
    pub fn mpv_home(&self) -> io::Result<PathBuf> {
        ensure(self.config_dir()?.join("mpv"))
    }

    /// # Errors
    /// Fails when the directory `XDG_RUNTIME_DIR` names cannot be created, or it
    /// is unset and the `/tmp` directory that stands in for it cannot be created
    /// or is not a private directory owned by this user.
    #[cfg(unix)]
    pub fn runtime_dir(&self) -> io::Result<PathBuf> {
        if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
            && !dir.is_empty()
        {
            return ensure(PathBuf::from(dir));
        }
        private_dir(PathBuf::from(format!(
            "/tmp/{APP_DIR_NAME}-{}",
            nix::unistd::getuid()
        )))
    }

    /// # Errors
    /// On Unix, fails when [`Self::runtime_dir`] fails.
    pub fn instance_listener_path(&self, id: impl std::fmt::Display) -> io::Result<PathBuf> {
        #[cfg(unix)]
        {
            Ok(self.runtime_dir()?.join(format!("{APP_DIR_NAME}-{id}")))
        }
        #[cfg(windows)]
        {
            Ok(PathBuf::from(format!(r"\\.\pipe\{APP_DIR_NAME}-{id}")))
        }
    }

    /// # Errors
    /// Fails when [`Self::log_dir`] fails.
    pub fn log_path(&self) -> io::Result<PathBuf> {
        Ok(self.log_dir()?.join(LOG_FILE_NAME))
    }

    /// Where logs go when no log file was requested explicitly. Linux: `None` —
    /// stderr/journalctl is the norm. macOS/Windows: GUI processes have no
    /// user-visible stderr, so default to the platform log file.
    ///
    /// # Errors
    /// Fails when [`Self::log_path`] fails.
    pub fn default_log_file(&self) -> io::Result<Option<PathBuf>> {
        DEFAULT_LOG_TO_FILE.then(|| self.log_path()).transpose()
    }
}

const LEGACY_DIR_NAMES: [&str; 3] = [
    "jellyfin-desktop-rtx",
    "jellium-desktop",
    "jellyfin-desktop",
];

fn migrate_from(base: &Path, dst: &Path) -> io::Result<()> {
    for name in ["settings.json", "instance.json"] {
        let to = dst.join(name);
        if to.exists() {
            continue;
        }
        let legacy = LEGACY_DIR_NAMES
            .iter()
            .map(|dir| base.join(dir))
            .filter(|dir| dir != dst)
            .map(|dir| dir.join(name))
            .find(|file| file.exists());
        if let Some(from) = legacy {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}

/// `/tmp` is world-writable and the name is predictable, so a squatter can
/// pre-create the directory and then own every socket placed inside it.
/// Accept the path only if we just created it 0700, or it is still a real
/// directory owned by us that nobody else can reach into.
#[cfg(unix)]
fn private_dir(path: PathBuf) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => return Ok(path),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() || meta.uid() != nix::unistd::getuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not a private directory we own", path.display()),
        ));
    }
    Ok(path)
}

#[cfg_attr(target_os = "linux", path = "imp_linux.rs")]
#[cfg_attr(target_os = "macos", path = "imp_macos.rs")]
#[cfg_attr(windows, path = "imp_windows.rs")]
mod imp;

#[cfg(test)]
mod tests {
    use super::{APP_DIR_NAME, migrate_from};
    use std::fs;

    #[test]
    fn migration_prefers_the_old_fork_and_never_overwrites() -> std::io::Result<()> {
        let base = tempfile::tempdir()?;
        let put = |dir: &str, name: &str, text: &str| {
            fs::create_dir_all(base.path().join(dir))?;
            fs::write(base.path().join(dir).join(name), text)
        };
        put("jellyfin-desktop-rtx", "settings.json", "fork")?;
        put("jellium-desktop", "settings.json", "upstream")?;
        put("jellium-desktop", "instance.json", "id")?;
        let dst = base.path().join(APP_DIR_NAME);
        fs::create_dir_all(&dst)?;

        migrate_from(base.path(), &dst)?;
        assert_eq!(fs::read_to_string(dst.join("settings.json"))?, "fork");
        assert_eq!(fs::read_to_string(dst.join("instance.json"))?, "id");

        put("jellyfin-desktop-rtx", "settings.json", "changed")?;
        migrate_from(base.path(), &dst)?;
        assert_eq!(fs::read_to_string(dst.join("settings.json"))?, "fork");
        Ok(())
    }
}
