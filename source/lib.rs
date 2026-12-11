//! `persist` — Tiny, production-ready persistence for a single typed value.
//!
//! This module provides a minimal abstraction for storing and loading a single value `T`
//! from disk using [`postcard`] (compact binary encoding). It is designed for app state,
//! cached tokens, user preferences, and similar small pieces of data.
//!
//! ## Main API
//! - [`Persist::new`] creates a handle for `<config_dir>/<folder>/<file>`.
//! - [`Persist::load`] loads state (returns `T::default()` if missing).
//! - [`Persist::load_required`] loads state (errors if missing).
//! - [`Persist::save`] saves state using an atomic write strategy.
//!
//! ## Storage location
//! The persisted file path is resolved using the first available of:
//! 1. `XDG_CONFIG_HOME/<folder>/<file>`
//! 2. `HOME/.config/<folder>/<file>`
//! 3. `APPDATA\<folder>\<file>` (Windows)
//! 4. `./<file>` (fallback; current directory)
//!
//! ## Atomicity & integrity
//! `save()` writes to a temporary file in the same directory and then renames it into place.
//! This avoids partial/corrupted files if the process crashes mid-write.
//!
//! - On Unix: uses `rename()` (atomic within the same filesystem + directory).
//! - On Windows: uses `MoveFileExW(REPLACE_EXISTING | WRITE_THROUGH)`.
//!
//! If multiple writers save concurrently, the final rename wins ("last write wins").
//! If you need cross-process locking, add an external lock strategy.
//!
//! ## Security
//! This module does *not* encrypt data. If you need confidentiality, encrypt the bytes
//! before saving or wrap `T` in an encrypted container.
//!
//! ## Example
//! ```rust
//! use serde::{Deserialize, Serialize};
//! use persistx::Persist;
//!
//! #[derive(Debug, Default, Serialize, Deserialize)]
//! struct State {
//!     count: u64,
//! }
//!
//! # #[tokio::main]
//! # async fn main() -> Result<(), persistx::PersistError> {
//! let p = Persist::<State>::new("my_app", "state.pcard");
//! let mut state = p.load().await?;
//! state.count += 1;
//! p.save(&state).await?;
//! # Ok(())
//! # }
//! ```
use serde::{de::DeserializeOwned, Serialize};
use std::{
    marker::PhantomData,
    path::{Path, PathBuf},
};
use tokio::io::AsyncWriteExt;

/// Errors produced by persistence operations.
///
/// This error type wraps:
/// - filesystem errors (`std::io::Error`)
/// - `postcard` encoding/decoding errors
#[derive(Debug)]
pub enum PersistError {
    /// Any filesystem I/O error (read/write/create/rename/permission).
    Io(std::io::Error),

    /// Serialization/deserialization error from `postcard`.
    Postcard(postcard::Error),
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Postcard(error) => write!(f, "Postcard error: {error}"),
        }
    }
}

impl std::error::Error for PersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Postcard(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for PersistError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<postcard::Error> for PersistError {
    fn from(error: postcard::Error) -> Self {
        Self::Postcard(error)
    }
}

/// A typed persistence handle for a single value `T`.
///
/// A `Persist<T>` describes:
/// - a folder name (e.g. your app name)
/// - a file name (e.g. `state.pcard`)
///
/// It does **not** hold the value in memory—only how to locate it on disk.
///
/// ## Type bounds
/// - `load()` / `load_required()` / `save()` require `T: Serialize + DeserializeOwned + Default`.
#[derive(Debug, Clone)]
pub struct Persist<T> {
    file: String,
    folder: String,
    _ty: PhantomData<T>,
}

impl<T> Persist<T> {
    /// Create a new persistence handle targeting `<config_dir>/<folder>/<file>`.
    ///
    /// - `folder`: application or module folder name (e.g. `"ncore"`).
    /// - `file`: filename (e.g. `"state.pcard"`).
    ///
    /// The actual config directory is OS-dependent; see [`Persist::path`] and module docs.
    pub fn new(folder: &str, file: &str) -> Self {
        Self {
            file: file.to_string(),
            folder: folder.to_string(),
            _ty: PhantomData,
        }
    }

    /// Resolve the persistence file path.
    ///
    /// Resolution order (first match wins):
    /// 1. `XDG_CONFIG_HOME/<folder>/<file>`
    /// 2. `HOME/.config/<folder>/<file>`
    /// 3. `APPDATA\<folder>\<file>` (Windows)
    /// 4. `./<file>` fallback (current directory)
    ///
    /// This function does not create directories; directory creation happens in [`Persist::save`].
    pub fn path(&self) -> PathBuf {
        if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
            return PathBuf::from(dir).join(&self.folder).join(&self.file);
        }

        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join(".config")
                .join(&self.folder)
                .join(&self.file);
        }

        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join(&self.folder).join(&self.file);
        }

        PathBuf::from(&self.file)
    }

    /// Check whether the persistence file currently exists.
    ///
    /// This uses filesystem metadata; it does not validate that the contents are decodable.
    pub async fn exists(&self) -> bool {
        let path = self.path();
        tokio::fs::metadata(&path).await.is_ok()
    }
}

impl<T> Persist<T>
where
    T: Serialize + DeserializeOwned + Default,
{
    /// Load persisted state from disk.
    ///
    /// ## Behavior
    /// - If the file does not exist, returns `Ok(T::default())`.
    /// - If the file exists but cannot be read/decoded, returns [`PersistError`].
    ///
    /// Use [`Persist::load_required`] when absence should be treated as an error.
    pub async fn load(&self) -> Result<T, PersistError> {
        let path = self.path();

        let bytes = match tokio::fs::read(&path).await {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(T::default());
            }
            Err(e) => return Err(PersistError::Io(e)),
        };

        let value = postcard::from_bytes::<T>(&bytes)?;
        Ok(value)
    }

    /// Load persisted state from disk, failing if the file does not exist.
    ///
    /// This is useful when the value is required for correct operation (e.g. a mandatory config
    /// file or a provisioning artifact).
    pub async fn load_required(&self) -> Result<T, PersistError> {
        let path = self.path();
        let bytes = tokio::fs::read(&path).await?;
        Ok(postcard::from_bytes::<T>(&bytes)?)
    }

    /// Save state to disk using an atomic write strategy.
    ///
    /// ## What "atomic" means here
    /// This function writes to a temporary file in the same directory, flushes it, and then
    /// renames it into place. This prevents partially-written/corrupted state files if the
    /// process crashes mid-write.
    ///
    /// ## Concurrency
    /// If multiple writers call `save()` concurrently, the last writer to complete the final
    /// rename wins. This module does not implement cross-process locking.
    ///
    /// ## Filesystem notes
    /// - The temp file is created in the destination directory so the rename is atomic.
    /// - The destination directory is created if missing.
    /// - On Unix, this also best-effort syncs the parent directory after rename for durability.
    pub async fn save(&self, value: &T) -> Result<(), PersistError> {
        let path = self.path();

        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                tokio::fs::create_dir_all(parent).await?;
            }
        }

        let bytes = postcard::to_allocvec(value)?;

        // Temp file in same dir for atomic rename guarantees.
        let tmp_path = tmp_path_for(&path);

        // Create + write + flush (create_new avoids clobbering if path somehow exists).
        let mut f = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
            .await?;

        // Best-effort: restrictive default perms on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                tokio::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)).await;
        }

        // ✅ actually write the contents
        f.write_all(&bytes).await?;
        f.flush().await?;

        // Best-effort: ensure data hits disk (Unix). If it fails, we still continue.
        #[cfg(unix)]
        {
            let _ = f.sync_all().await;
        }
        // Best-effort: ensure data hits disk (Windows). If it fails, we still continue.
        #[cfg(windows)]
        {
            let _ = f.sync_all().await;
        }

        drop(f);

        // Atomic replace. On Windows, rename fails if destination exists; remove first.
        #[cfg(windows)]
        {
            windows_atomic_replace(&tmp_path, &path)?;
            return Ok(());
        }

        tokio::fs::rename(&tmp_path, &path).await?;

        // Best-effort durability: sync the parent directory so the rename is more likely to survive power loss.
        #[cfg(unix)]
        {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    if let Ok(dir) = tokio::fs::File::open(parent).await {
                        let _ = dir.sync_all().await;
                    }
                }
            }
        }

        Ok(())
    }
}

/// Build a unique temp path next to the destination file.
///
/// The temp file must be in the same directory as the final destination so that the rename
/// is atomic on most filesystems.
///
/// Format: `<file>.tmp.<pid>.<nanos>`
fn tmp_path_for(dest: &Path) -> PathBuf {
    use std::time::{SystemTime, UNIX_EPOCH};

    let base = dest
        .file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| "persist".to_string());

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();

    // Example: "state.bin" => "state.bin.tmp.<pid>.<nanos>"
    let tmp_name = format!("{base}.tmp.{pid}.{nanos}");

    match dest.parent() {
        Some(parent) => parent.join(tmp_name),
        None => PathBuf::from(tmp_name),
    }
}

/// Atomically replace `dst` with `src` on Windows using `MoveFileExW`.
///
/// Windows `rename` may fail if the destination exists, so we use the Win32 API with:
/// - `MOVEFILE_REPLACE_EXISTING` to overwrite
/// - `MOVEFILE_WRITE_THROUGH` to reduce the chance of data loss on power failure
///
/// Returns a `PersistError::Io` containing the OS last-error code on failure.
#[cfg(windows)]
fn windows_atomic_replace(src: &Path, dst: &Path) -> Result<(), PersistError> {
    use std::ffi::OsStr;
    use std::iter::once;
    use std::os::windows::ffi::OsStrExt;

    use windows_sys::Win32::Storage::FileSystem::{
        MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
    };

    fn wide(p: &Path) -> Vec<u16> {
        OsStr::new(p).encode_wide().chain(once(0)).collect()
    }

    let src_w = wide(src);
    let dst_w = wide(dst);

    let ok = unsafe {
        MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
        )
    };

    if ok == 0 {
        // Convert to std::io::Error with last OS error for good diagnostics
        return Err(PersistError::Io(std::io::Error::last_os_error()));
    }

    Ok(())
}
