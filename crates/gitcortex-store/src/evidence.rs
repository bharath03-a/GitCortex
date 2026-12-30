//! Tells a checkout that was deleted from one that is only out of reach, such as
//! one on an ejected drive. Every doubt counts as out of reach.

use std::{
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use crate::{
    machine,
    meta::{dir_facts, FolderId, RepoMeta},
    swap,
};

/// A checkout on a network share whose server is gone can block for minutes.
pub(crate) const ANSWER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Checkout {
    Exists,
    Deleted,
    /// Missing or not readable, and not known to be deleted.
    Unproven(Doubt),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Doubt {
    NoAnswer,
    NotReadable,
    Locked,
    NoRepository,
    NotRecorded,
    OtherParent,
}

impl Doubt {
    pub fn reason(self) -> &'static str {
        match self {
            Self::NoAnswer => "its folder does not answer",
            Self::NotReadable => "its folder cannot be checked",
            Self::Locked => "its worktree is locked with `git worktree lock`",
            Self::NoRepository => "the repository of its worktree is missing or unreadable",
            Self::NotRecorded => "too little was recorded about its folder",
            Self::OtherParent => "the folder that held its checkout is gone too or was replaced, for example by an unmounted drive",
        }
    }
}

/// A temporary folder of the operating system.
#[derive(Debug, PartialEq, Eq)]
struct TempRoot {
    dir: PathBuf,
    /// Identifies the volume that holds `dir`. macOS creates `/private/tmp` anew
    /// at every start and `/private` with every update, but never `/Users`. On
    /// Linux only `dir` itself will do: a service can have a private `/tmp`.
    anchor: PathBuf,
}

/// The temporary folder that `path` is in. `path` has no symlinks. `$TMPDIR` is
/// not consulted, because it can name any folder.
fn temp_root(path: &Path, macos: bool) -> Option<TempRoot> {
    let names = path
        .components()
        .map(|part| match part {
            Component::RootDir => Some(""),
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    let depth = match (macos, names.as_slice()) {
        (true, ["", "private", "tmp", _, ..]) => 3,
        (true, ["", "private", "var", "tmp", _, ..]) => 4,
        (true, ["", "private", "var", "folders", _, _, "T", _, ..]) => 7,
        (false, ["", "tmp", _, ..]) => 2,
        (false, ["", "var", "tmp", _, ..]) => 3,
        _ => return None,
    };
    let dir: PathBuf = path.components().take(depth).collect();
    let anchor = if macos {
        PathBuf::from("/Users")
    } else {
        dir.clone()
    };
    Some(TempRoot { dir, anchor })
}

fn system_temp_root(path: &Path) -> Option<TempRoot> {
    if !cfg!(any(target_os = "macos", target_os = "linux")) {
        return None;
    }
    temp_root(path, cfg!(target_os = "macos"))
}

/// The volume of the temporary folder that holds `path`, unless `path` is on
/// something else that is mounted there.
pub(crate) fn temp_volume(path: &Path) -> Option<FolderId> {
    let root = system_temp_root(path)?;
    let (device, id) = live_temp_volume(&root)?;
    is_unmounted_to(path, &root.dir, device).then_some(id)
}

/// Whether what exists of `path` below `top` is part of the same volume.
fn is_unmounted_to(path: &Path, top: &Path, device: u64) -> bool {
    path.ancestors()
        .take_while(|dir| *dir != top)
        .find(|dir| swap::exists(dir))
        .is_none_or(|dir| dir_facts(dir).is_some_and(|facts| facts.device == device))
        && !machine::is_mounted_below(top, path)
}

fn live_temp_volume(root: &TempRoot) -> Option<(u64, FolderId)> {
    let anchor = dir_facts(&root.anchor)?;
    let id = anchor.id()?;
    (dir_facts(&root.dir)?.device == anchor.device).then_some((anchor.device, id))
}

/// The folder that is known to be the one that held the checkout, or its
/// temporary folder. What is missing below it was deleted.
fn proven_ancestor(meta: &RepoMeta) -> Option<PathBuf> {
    let parent = meta.worktree_root.parent()?;
    if meta.checkout_parent.is_some()
        && meta.checkout_parent == dir_facts(parent).and_then(|facts| facts.id())
    {
        return Some(parent.to_path_buf());
    }
    let recorded = meta.temp_volume?;
    let root = system_temp_root(&meta.worktree_root)?;
    let (device, live) = live_temp_volume(&root)?;
    (live == recorded && is_unmounted_to(parent, &root.dir, device)).then_some(root.dir)
}

/// Whether the recorded checkout still exists. Never blocks for long.
pub(crate) fn checkout(meta: &RepoMeta) -> Checkout {
    let meta = meta.clone();
    answer_within(ANSWER_TIMEOUT, move || look_for_checkout(&meta))
        .unwrap_or(Checkout::Unproven(Doubt::NoAnswer))
}

/// Whether a checkout was deleted as far as its path tells, for commands that ask
/// before they delete. Only for stores that gcx before 0.8.4 wrote with too little
/// evidence for [`checkout`].
pub(crate) fn probably_deleted(meta: &RepoMeta) -> bool {
    if meta.evidence_complete {
        return false;
    }
    let meta = meta.clone();
    answer_within(ANSWER_TIMEOUT, move || looks_deleted(&meta)).unwrap_or(false)
}

fn looks_deleted(meta: &RepoMeta) -> bool {
    let root = &meta.worktree_root;
    if !root.is_absolute() || swap::exists(root) {
        return false;
    }
    let Some(parent) = root.parent() else {
        return false;
    };
    let deleted = if nothing_recorded(meta) && parent.is_dir() {
        !holds_drives(parent)
    } else if meta.checkout_parent.is_some() && swap::exists(parent) {
        // Another folder than the recorded one.
        false
    } else {
        system_temp_root(root).is_some_and(|temp| {
            live_temp_volume(&temp).is_some() && !is_empty_mount_point(parent, &temp.dir)
        })
    };
    deleted && lock_doubt(meta) != Some(Doubt::Locked)
}

/// Whether drives are mounted directly in `dir`.
pub(crate) fn holds_drives(dir: &Path) -> bool {
    let is_one_of = |dir: &Path, names: &[&str]| names.iter().any(|name| dir == Path::new(name));
    is_one_of(dir, &["/Volumes", "/mnt", "/media"])
        || dir
            .parent()
            .is_some_and(|parent| is_one_of(parent, &["/media", "/run/media"]))
}

fn nothing_recorded(meta: &RepoMeta) -> bool {
    meta.checkout_parent.is_none() && meta.temp_volume.is_none()
}

/// Whether the part of `path` that still exists below `top` ends in an empty
/// folder. An ejected drive leaves one behind.
fn is_empty_mount_point(path: &Path, top: &Path) -> bool {
    path.ancestors()
        .take_while(|dir| *dir != top)
        .find(|dir| swap::exists(dir))
        .is_some_and(|dir| fs::read_dir(dir).map_or(true, |mut files| files.next().is_none()))
}

pub(crate) fn answer_within<T: Send + 'static>(
    timeout: Duration,
    ask: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .spawn(move || {
            let _ = sender.send(ask());
        })
        .ok()?;
    receiver.recv_timeout(timeout).ok()
}

fn look_for_checkout(meta: &RepoMeta) -> Checkout {
    let root = &meta.worktree_root;
    if !root.is_absolute() {
        return Checkout::Unproven(Doubt::NotReadable);
    }
    // Before and after, in case a drive comes or goes in between.
    let before = proven_ancestor(meta);
    match fs::symlink_metadata(root) {
        Ok(_) => return Checkout::Exists,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Checkout::Unproven(Doubt::NotReadable),
    }
    if before.is_none() || before != proven_ancestor(meta) {
        return Checkout::Unproven(if nothing_recorded(meta) {
            Doubt::NotRecorded
        } else {
            Doubt::OtherParent
        });
    }
    match lock_doubt(meta) {
        None => Checkout::Deleted,
        Some(doubt) => Checkout::Unproven(doubt),
    }
}

/// `git worktree lock` marks a worktree that is missing on purpose. `None` if the
/// missing checkout is not locked.
fn lock_doubt(meta: &RepoMeta) -> Option<Doubt> {
    let common = &meta.git_common_dir;
    // The repository was deleted together with the checkout.
    let deleted = meta
        .worktree_root
        .ancestors()
        .take_while(|dir| !swap::exists(dir))
        .last();
    if deleted.is_some_and(|dir| common.starts_with(dir)) {
        return None;
    }
    if !common.is_dir() {
        return Some(Doubt::NoRepository);
    }
    let entries = match fs::read_dir(common.join("worktrees")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Doubt::NoRepository),
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return Some(Doubt::NoRepository);
        };
        let admin = entry.path();
        if swap::exists(&admin.join("locked")) && may_belong_to(&admin, &meta.worktree_root) {
            return Some(Doubt::Locked);
        }
    }
    None
}

/// Whether a worktree entry can be that of a missing checkout. Compares only
/// names, because the same path can be written in several ways.
fn may_belong_to(admin: &Path, checkout: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(admin.join("gitdir")) else {
        return true;
    };
    let dot_git = admin.join(raw.trim());
    if dot_git.file_name() != Some(OsStr::new(".git")) {
        return true;
    }
    if fs::symlink_metadata(&dot_git).is_ok() {
        return false;
    }
    let name = |path: Option<&Path>| {
        path.and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .filter(|name| name.is_ascii())
            .map(str::to_ascii_lowercase)
    };
    match (name(dot_git.parent()), name(Some(checkout))) {
        (Some(entry), Some(checkout)) => entry == checkout,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn root_of(path: &str, macos: bool) -> Option<String> {
        temp_root(Path::new(path), macos).map(|root| root.dir.display().to_string())
    }

    #[test]
    fn only_the_temporary_folders_of_the_system_count() {
        for (path, dir) in [
            ("/private/tmp/a", "/private/tmp"),
            ("/private/tmp/claude-501/x/repo", "/private/tmp"),
            ("/private/var/tmp/a", "/private/var/tmp"),
            (
                "/private/var/folders/dt/x0/T/a/b",
                "/private/var/folders/dt/x0/T",
            ),
        ] {
            assert_eq!(root_of(path, true).as_deref(), Some(dir), "{path}");
            assert_eq!(root_of(path, false), None, "{path}");
        }
        for (path, dir) in [("/tmp/a/b", "/tmp"), ("/var/tmp/a", "/var/tmp")] {
            assert_eq!(root_of(path, false).as_deref(), Some(dir), "{path}");
        }
        for path in [
            "/private/tmp",
            "/private/var/folders/dt/x0/C/a",
            "/private/tmpfoo/a",
            "/Volumes/tmp/a",
            "/Users/me/tmp/a",
            "/Users/me/.t3/userdata/antigravity-tmp/a",
            "/home/me/tmp/a",
            "/mnt/tmp/a",
            "tmp/a",
            "/tmp/../home/me",
        ] {
            assert_eq!(root_of(path, true), None, "{path}");
            assert_eq!(root_of(path, false), None, "{path}");
        }
    }

    #[test]
    fn a_folder_that_does_not_answer_is_given_up_on() {
        let (hold, wait) = mpsc::channel::<()>();
        let answer = answer_within(Duration::from_millis(20), move || wait.recv().is_ok());
        assert_eq!(answer, None);
        drop(hold);
        assert_eq!(answer_within(ANSWER_TIMEOUT, || 1), Some(1));
    }

    #[test]
    fn folders_for_drives_are_known() {
        for dir in ["/Volumes", "/mnt", "/media", "/media/me", "/run/media/me"] {
            assert!(holds_drives(Path::new(dir)), "{dir}");
        }
        for dir in ["/", "/Volumes/disk", "/home/me", "/run/media/me/disk"] {
            assert!(!holds_drives(Path::new(dir)), "{dir}");
        }
    }
}
