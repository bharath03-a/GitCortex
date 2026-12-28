//! File steps shared by compaction, crash recovery and prune. Each step is
//! synced before the next one starts, so a crash leaves a prefix of them.

use std::{
    fs::{self, File, OpenOptions},
    io::ErrorKind,
    path::{Path, PathBuf},
};

use gitcortex_core::error::{GitCortexError, Result};

use crate::branch;

pub(crate) const BACKUP_PREFIX: &str = "graph.kuzu.pre-compact-";
pub(crate) const DISCARD_PREFIX: &str = "graph.kuzu.discard-";
pub(crate) const STAGING_PREFIX: &str = "compact-";

/// Files that belong to one swap, identified by the suffix they share.
#[derive(Debug, Clone)]
pub(crate) struct SwapFiles {
    pub live_db: PathBuf,
    pub live_wal: PathBuf,
    pub backup_db: PathBuf,
    pub backup_wal: PathBuf,
    /// The backup database once the live graph has been verified against it.
    /// Never a restore source.
    pub discard_db: PathBuf,
    pub staging: PathBuf,
    /// gcx numbers its swaps. A staging directory with any other suffix is not
    /// known to hold only copies.
    numbered: bool,
}

impl SwapFiles {
    pub fn new(dir: &Path, suffix: &str) -> Self {
        let [live_db, live_wal] = branch::payload_files_in_dir(dir);
        Self {
            live_db,
            live_wal,
            backup_db: dir.join(format!("{BACKUP_PREFIX}{suffix}")),
            backup_wal: dir.join(format!("{BACKUP_PREFIX}{suffix}.wal")),
            discard_db: dir.join(format!("{DISCARD_PREFIX}{suffix}")),
            staging: dir.join(format!("{STAGING_PREFIX}{suffix}")),
            numbered: suffix.parse::<u64>().is_ok(),
        }
    }

    /// Move the live payload aside.
    pub fn move_live_aside(&self) -> Result<()> {
        rename(&self.live_db, &self.backup_db)?;
        if exists(&self.live_wal) {
            rename(&self.live_wal, &self.backup_wal)?;
        }
        Ok(())
    }

    /// Restore the backup. The database moves last: until it does, the live
    /// graph is missing and the next open resumes here.
    pub fn restore_backup(&self) -> Result<()> {
        if exists(&self.backup_wal) {
            self.refuse_two_wals()?;
            rename(&self.backup_wal, &self.live_wal)?;
        }
        rename(&self.backup_db, &self.live_db)
    }

    pub fn refuse_two_wals(&self) -> Result<()> {
        if exists(&self.live_wal) && exists(&self.backup_wal) {
            return Err(GitCortexError::Store(format!(
                "cannot restore the graph: both {} and {} exist, and nothing shows which one belongs to it; nothing was changed. Run `gcx clean && gcx init` to rebuild the index",
                self.live_wal.display(),
                self.backup_wal.display()
            )));
        }
        Ok(())
    }

    /// Record that the live graph was verified against the backup, then delete
    /// the backup. An interrupted deletion is resumed by the next open.
    pub fn discard_backup(&self) -> Result<()> {
        sync_file(&self.live_db)?;
        if exists(&self.live_wal) {
            sync_file(&self.live_wal)?;
        }
        sync_parent(&self.live_db)?;
        rename(&self.backup_db, &self.discard_db)?;
        self.finish_discard()
    }

    /// The discarded database goes last: while it exists, the backup WAL is
    /// known to be unneeded.
    pub fn finish_discard(&self) -> Result<()> {
        remove_file(&self.backup_wal)?;
        self.remove_staging()?;
        remove_file(&self.discard_db)
    }

    /// Leave a placeholder where an unfinished swap has its staged graph.
    pub fn mark_unfinished(&self) -> Result<()> {
        if self.numbered {
            fs::create_dir_all(&self.staging)?;
            let placeholder = self.staging.join("graph.kuzu");
            File::create(&placeholder)?.sync_all()?;
            sync_dir(&self.staging)?;
            sync_parent(&self.staging)?;
        }
        Ok(())
    }

    pub fn remove_staging(&self) -> Result<()> {
        if self.numbered {
            remove_dir(&self.staging)?;
        }
        Ok(())
    }
}

/// Whether anything, including a broken symlink, is at `path`.
pub(crate) fn exists(path: &Path) -> bool {
    !matches!(fs::symlink_metadata(path), Err(err) if err.kind() == ErrorKind::NotFound)
}

pub(crate) fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

pub(crate) fn sync_file(path: &Path) -> Result<()> {
    OpenOptions::new().write(true).open(path)?.sync_all()?;
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn sync_parent(path: &Path) -> Result<()> {
    path.parent().map_or(Ok(()), sync_dir)
}

pub(crate) fn rename(from: &Path, to: &Path) -> Result<()> {
    before_step(from)?;
    fs::rename(from, to)?;
    sync_parent(to)?;
    if from.parent() != to.parent() {
        sync_parent(from)?;
    }
    Ok(())
}

pub(crate) fn remove_file(path: &Path) -> Result<()> {
    if !exists(path) {
        return Ok(());
    }
    before_step(path)?;
    fs::remove_file(path)?;
    sync_parent(path)
}

pub(crate) fn remove_dir(path: &Path) -> Result<()> {
    if !exists(path) {
        return Ok(());
    }
    before_step(path)?;
    fs::remove_dir_all(path)?;
    sync_parent(path)
}

#[cfg(test)]
type StepHook = Box<dyn FnMut(&Path) -> Result<()>>;

#[cfg(test)]
thread_local! {
    /// Called with the path about to be moved or deleted. An error stands in
    /// for a failure of that step.
    pub(crate) static BEFORE_STEP: std::cell::RefCell<Option<StepHook>> =
        const { std::cell::RefCell::new(None) };
}

fn before_step(path: &Path) -> Result<()> {
    #[cfg(test)]
    BEFORE_STEP.with(|hook| match hook.borrow_mut().as_mut() {
        Some(hook) => hook(path),
        None => Ok(()),
    })?;
    #[cfg(not(test))]
    let _ = path;
    Ok(())
}
