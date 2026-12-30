//! `{data_root}/.lifecycle`: files beside the stores that guard the removal of
//! whole stores. They outlive the stores, so a lock here has a stable inode.

use std::{
    fs::{self, File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use gitcortex_core::error::Result;

use crate::{branch, meta, swap, usage};

pub(crate) const LIFECYCLE_DIR: &str = ".lifecycle";

/// Held shared by openers of a store and exclusively by whoever removes it.
/// Empty if the lock file cannot be opened, for example on a full disk. Only
/// `serve.lock` protects the store then, as with gcx before 0.8.3.
pub(crate) struct LifecycleLock {
    file: Option<File>,
}

impl LifecycleLock {
    pub fn try_shared(root: &Path, store: &str) -> Result<Option<Self>> {
        Self::try_lock(root, store, fs2::FileExt::try_lock_shared)
    }

    /// Whether the lock is real. Without its file it keeps nobody out.
    pub fn is_held(&self) -> bool {
        self.file.is_some()
    }

    pub fn try_exclusive(root: &Path, store: &str) -> Result<Option<Self>> {
        Self::try_lock(root, store, fs2::FileExt::try_lock_exclusive)
    }

    fn try_lock(
        root: &Path,
        store: &str,
        lock: impl Fn(&File) -> io::Result<()>,
    ) -> Result<Option<Self>> {
        let file = match open_lock_file(root, store) {
            Ok(file) => file,
            Err(err) => {
                tracing::debug!(%err, store, "no lifecycle lock; using serve.lock alone");
                return Ok(Some(Self { file: None }));
            }
        };
        match lock(&file) {
            Ok(()) => Ok(Some(Self { file: Some(file) })),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err.into()),
        }
    }
}

fn open_lock_file(root: &Path, store: &str) -> io::Result<File> {
    let dir = root.join(LIFECYCLE_DIR).join("locks");
    fs::create_dir_all(&dir)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join(format!("{store}.lock")))
}

/// One file for each store whose checkout the automatic cleanup found missing.
pub(crate) fn missing_dir(root: &Path) -> PathBuf {
    root.join(LIFECYCLE_DIR).join("missing")
}

pub(crate) fn missing_path(root: &Path, store: &str) -> PathBuf {
    missing_dir(root).join(store)
}

/// Start the wait for removing `store` again. Best effort: the time of its last
/// use also protects a store.
pub(crate) fn forget_missing(root: &Path, store: &str) {
    if let Err(error) = fs::remove_file(missing_path(root, store)) {
        if error.kind() != io::ErrorKind::NotFound {
            tracing::debug!(%error, store, "cannot reset the cleanup wait");
        }
    }
}

fn trash_dir(root: &Path) -> PathBuf {
    root.join(LIFECYCLE_DIR).join("trash")
}

/// Move a store to where no opener looks. `None` if it could not be moved and is
/// unchanged; the caller holds both of its locks and can delete it in place.
pub(crate) fn move_to_trash(store_dir: &Path) -> Result<Option<PathBuf>> {
    let (Some(root), Some(name)) = (store_dir.parent(), store_dir.file_name()) else {
        return Ok(None);
    };
    let trash = trash_dir(root);
    if let Err(err) = fs::create_dir_all(&trash) {
        tracing::debug!(%err, "no trash folder; deleting the store in place");
        return Ok(None);
    }
    let name = name.to_string_lossy();
    let mut suffix = meta::now_unix_secs();
    let mut target = trash.join(format!("{name}-{suffix}"));
    while swap::exists(&target) {
        suffix += 1;
        target = trash.join(format!("{name}-{suffix}"));
    }
    match swap::rename(store_dir, &target) {
        Ok(()) => Ok(Some(target)),
        Err(err) if !swap::exists(&target) => {
            tracing::debug!(%err, "cannot move the store aside; deleting it in place");
            Ok(None)
        }
        // Moved, but not known to be on disk: deleting it now could bring back
        // half a store after a power cut.
        Err(err) => Err(err),
    }
}

/// Size of the stores that an interrupted prune moved aside but did not delete.
pub fn trash_bytes(data_root: &Path) -> u64 {
    usage::dir_size_bytes(&trash_dir(data_root))
}

/// Delete what an interrupted prune left in the trash, except stores that
/// another prune is deleting. Returns the bytes freed.
pub fn empty_trash(data_root: &Path) -> Result<u64> {
    let entries = match fs::read_dir(trash_dir(data_root)) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>()?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    // The moves must be on disk first, see `move_to_trash`.
    swap::sync_dir(data_root)?;
    let mut freed = 0u64;
    for entry in entries {
        let dir = entry.path();
        if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let bytes = usage::dir_size_bytes(&dir);
        let Some(_lock) = usage::try_lock_store_dir(&dir)? else {
            continue;
        };
        branch::remove_store_dir(&dir)?;
        freed = freed.saturating_add(bytes);
    }
    Ok(freed)
}
