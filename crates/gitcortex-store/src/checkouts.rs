//! Looks for the checkouts of stores without `repo.json`. The name of a store is a
//! hash of the path of its checkout, so it can only be compared with folders that
//! exist, and not be turned back into a path.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use gitcortex_core::error::{GitCortexError, Result};

use crate::{
    branch,
    evidence::{answer_within, holds_drives, ANSWER_TIMEOUT},
    swap::exists,
};

/// Below the home folder. macOS asks for permission when a program looks into the
/// data of other apps.
const DATA_OF_OTHER_APPS: [&str; 2] = ["Library/Containers", "Library/Group Containers"];
const THREADS: usize = 8;

/// A folder to search, with everything below it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Folder {
    /// Chosen by the user. Includes the drives that are mounted in it.
    Named(PathBuf),
    Home(PathBuf),
    /// Left out if it cannot be read.
    Temporary(PathBuf),
}

impl Folder {
    fn path(&self) -> &Path {
        match self {
            Self::Named(path) | Self::Home(path) | Self::Temporary(path) => path,
        }
    }
}

/// The folders that are searched without being named.
pub fn usual_folders() -> Result<Vec<Folder>> {
    let home = directories::BaseDirs::new()
        .ok_or_else(|| GitCortexError::Store("cannot find the home folder".to_owned()))?;
    let temporary = [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
    ];
    Ok(std::iter::once(Folder::Home(home.home_dir().to_path_buf()))
        .chain(temporary.map(Folder::Temporary))
        .collect())
}

/// The result of a search for the checkouts of some stores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkouts {
    compared: HashSet<String>,
    found: HashMap<String, PathBuf>,
    pub searched: Vec<PathBuf>,
    /// Folders below `searched` that were left out or could not be read.
    pub not_searched: Vec<PathBuf>,
}

impl Checkouts {
    /// Compare `stores` with every folder in `folders`, and with the worktrees of
    /// the repositories there. Changes nothing.
    pub fn search(stores: HashSet<String>, folders: &[Folder], data_root: &Path) -> Result<Self> {
        let mut search = Search {
            data_root: fs::canonicalize(data_root).unwrap_or_else(|_| data_root.to_path_buf()),
            common_dirs: HashSet::new(),
            ways: HashSet::new(),
            left_out: Vec::new(),
            result: Self {
                compared: stores,
                ..Self::default()
            },
        };
        let (named, usual): (Vec<_>, Vec<_>) = folders
            .iter()
            .partition(|folder| matches!(folder, Folder::Named(_)));
        for folder in named {
            search.below(folder)?;
        }
        let complete = search.result.searched.clone();
        for folder in usual {
            search.below(folder)?;
        }
        search.compare_worktrees();
        let mut result = search.result;
        search
            .left_out
            .retain(|dir| !complete.iter().any(|top| dir.starts_with(top)));
        result.not_searched.extend(search.left_out);
        result.not_searched.sort();
        result.not_searched.dedup();
        Ok(result)
    }

    pub fn of_store(&self, store: &str) -> Option<&Path> {
        self.found.get(store).map(PathBuf::as_path)
    }

    /// Whether the search looked for the checkout of `store`.
    pub fn has_compared(&self, store: &str) -> bool {
        self.compared.contains(store)
    }

    fn compare(&self, path: &Path) -> Vec<(String, PathBuf)> {
        [branch::repo_id(path), branch::legacy_repo_id(path)]
            .into_iter()
            .filter(|id| self.compared.contains(id))
            .map(|id| (id, path.to_path_buf()))
            .collect()
    }
}

struct Search {
    data_root: PathBuf,
    /// Of the repositories that were found.
    common_dirs: HashSet<PathBuf>,
    /// Pairs of `Way::top` and `Way::named` that are done.
    ways: HashSet<(PathBuf, PathBuf)>,
    left_out: Vec<PathBuf>,
    result: Checkouts,
}

/// A folder on the way down. Knows the folders above it, because a bind mount can
/// show a folder again inside itself.
struct Step {
    path: PathBuf,
    id: Option<(u64, u64)>,
    above: Option<Arc<Step>>,
}

impl Step {
    fn is_loop(&self) -> bool {
        let above = std::iter::successors(self.above.as_deref(), |step| step.above.as_deref());
        self.id.is_some() && above.into_iter().any(|step| step.id == self.id)
    }
}

/// What one folder holds.
#[derive(Default)]
struct Listing {
    folders: Vec<Step>,
    found: Vec<(String, PathBuf)>,
    common_dirs: Vec<PathBuf>,
    left_out: Vec<PathBuf>,
    unreadable: Vec<PathBuf>,
}

/// How to go down from one folder that is searched.
struct Way {
    top: PathBuf,
    /// The same folder as the user or the system calls it.
    named: PathBuf,
    /// Set to stay on one drive.
    device: Option<u64>,
    left_out: Vec<PathBuf>,
}

impl Way {
    /// `path` itself, and its other names if it is below this folder.
    fn names(&self, path: &Path) -> Vec<PathBuf> {
        let renamed = |from: &Path, to: &Path| {
            let inner = path.strip_prefix(from).ok()?;
            Some(tidy(&to.join(inner)))
        };
        [
            renamed(&self.top, &self.named),
            renamed(&self.named, &self.top),
        ]
        .into_iter()
        .flatten()
        .filter(|other| other != path)
        .chain([path.to_path_buf()])
        .collect()
    }
}

impl Search {
    fn below(&mut self, folder: &Folder) -> Result<()> {
        let path = folder.path();
        let named = std::path::absolute(path)?;
        let top = match fs::canonicalize(&named).and_then(|top| fs::read_dir(&top).map(|_| top)) {
            Ok(top) => top,
            Err(error) if matches!(folder, Folder::Temporary(_)) => {
                if error.kind() != io::ErrorKind::NotFound {
                    self.result.not_searched.push(named);
                }
                return Ok(());
            }
            Err(error) => {
                return Err(GitCortexError::Store(format!(
                    "cannot search {}: {error}",
                    path.display()
                )))
            }
        };
        let id = folder_id(&top);
        let is_named = matches!(folder, Folder::Named(_));
        let way = Way {
            device: id.filter(|_| !is_named).map(|(device, _)| device),
            left_out: if cfg!(target_os = "macos") && matches!(folder, Folder::Home(_)) {
                DATA_OF_OTHER_APPS.map(|dir| top.join(dir)).into()
            } else {
                Vec::new()
            },
            named: tidy(&named),
            top: top.clone(),
        };
        if !self.ways.insert((way.top.clone(), way.named.clone())) {
            return Ok(());
        }

        let mut level = vec![Step {
            path: top.clone(),
            id,
            above: None,
        }];
        while !level.is_empty() {
            let mut inner = Vec::new();
            for listing in self.read_all(level, &way) {
                self.result.found.extend(listing.found);
                self.result.not_searched.extend(listing.unreadable);
                self.left_out.extend(listing.left_out);
                self.common_dirs.extend(listing.common_dirs);
                inner.extend(listing.folders);
            }
            level = inner;
        }
        if !self.result.searched.contains(&top) {
            self.result.searched.push(top);
        }
        Ok(())
    }

    fn read_all(&self, level: Vec<Step>, way: &Way) -> Vec<Listing> {
        let steps: Vec<_> = level.into_iter().map(Arc::new).collect();
        let part = steps.len().div_ceil(THREADS).max(1);
        let read_part = |steps: &[Arc<Step>]| -> Vec<Listing> {
            steps.iter().map(|step| self.read(step, way)).collect()
        };
        std::thread::scope(|scope| {
            let workers: Vec<_> = steps
                .chunks(part)
                .map(|steps| scope.spawn(move || read_part(steps)))
                .collect();
            workers
                .into_iter()
                .flat_map(|worker| {
                    worker
                        .join()
                        .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
                })
                .collect()
        })
    }

    fn read(&self, step: &Arc<Step>, way: &Way) -> Listing {
        let dir = &step.path;
        let mut listing = Listing {
            found: self.compare(dir, way),
            ..Listing::default()
        };
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return listing,
            Err(_) => {
                listing.unreadable.push(dir.clone());
                return listing;
            }
        };
        for entry in entries {
            let Ok(entry) = entry else {
                listing.unreadable.push(dir.clone());
                continue;
            };
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                listing.found.extend(self.compare(&path, way));
                listing.unreadable.push(path);
                continue;
            };
            if entry.file_name() == ".git" {
                listing
                    .common_dirs
                    .push(branch::resolve_git_common_dir(dir));
            } else if kind.is_dir() {
                if entry.file_name() == "worktrees" && exists(&dir.join("HEAD")) {
                    listing.common_dirs.push(dir.clone());
                }
                self.enter(path, step, way, &mut listing);
            } else if kind.is_symlink() {
                listing.found.extend(self.compare(&path, way));
                if let Ok(target) = fs::read_link(&path) {
                    let target = tidy(&dir.join(target));
                    listing.found.extend(self.compare(&target, way));
                }
            }
        }
        listing
    }

    fn compare(&self, path: &Path, way: &Way) -> Vec<(String, PathBuf)> {
        way.names(path)
            .iter()
            .flat_map(|name| self.result.compare(name))
            .collect()
    }

    fn enter(&self, path: PathBuf, above: &Arc<Step>, way: &Way, listing: &mut Listing) {
        if path == self.data_root {
            return;
        }
        let id = folder_id(&path);
        let other_drive =
            way.device.is_some() && id.map(|(device, _)| device) != way.device && exists(&path);
        if other_drive || way.left_out.contains(&path) {
            listing.found.extend(self.compare(&path, way));
            listing.left_out.push(path);
            return;
        }
        let step = Step {
            path,
            id,
            above: Some(Arc::clone(above)),
        };
        if step.is_loop() {
            listing.found.extend(self.compare(&step.path, way));
        } else {
            listing.folders.push(step);
        }
    }

    /// Worktrees can be anywhere, also on a drive that is not connected now.
    fn compare_worktrees(&mut self) {
        for common_dir in &self.common_dirs {
            let Ok(entries) = fs::read_dir(common_dir.join("worktrees")) else {
                continue;
            };
            for admin in entries.flatten().map(|entry| entry.path()) {
                for path in worktree_paths(&admin) {
                    let found = self.result.compare(&path);
                    self.result.found.extend(found);
                }
            }
        }
    }
}

/// The paths of the checkout that `admin` stands for. None if it was deleted.
fn worktree_paths(admin: &Path) -> Vec<PathBuf> {
    let Ok(raw) = fs::read_to_string(admin.join("gitdir")) else {
        return Vec::new();
    };
    let dot_git = tidy(&admin.join(raw.trim_end_matches(['\r', '\n'])));
    let Some(checkout) = dot_git.parent().map(Path::to_path_buf) else {
        return Vec::new();
    };
    let locked = exists(&admin.join("locked"));
    let path = checkout.clone();
    let look = move || {
        if exists(&path) {
            return fs::canonicalize(&path)
                .ok()
                .into_iter()
                .chain([path])
                .collect();
        }
        if locked || !path.parent().is_some_and(shows_deletions) {
            vec![path]
        } else {
            Vec::new()
        }
    };
    answer_within(ANSWER_TIMEOUT, look).unwrap_or_else(|| vec![checkout])
}

/// Whether something missing in `dir` was deleted. An unmounted drive leaves an
/// empty folder behind, or none.
fn shows_deletions(dir: &Path) -> bool {
    !holds_drives(dir) && fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
}

/// `path` without `.` and `..`, which is right only if no link comes before a `..`.
fn tidy(path: &Path) -> PathBuf {
    path.components()
        .fold(PathBuf::new(), |tidy, part| match part {
            Component::CurDir => tidy,
            Component::ParentDir => tidy.parent().map(Path::to_path_buf).unwrap_or(tidy),
            part => tidy.join(AsRef::<OsStr>::as_ref(&part)),
        })
}

#[cfg(unix)]
fn folder_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let facts = fs::symlink_metadata(path).ok()?;
    Some((facts.dev(), facts.ino()))
}

#[cfg(not(unix))]
fn folder_id(_path: &Path) -> Option<(u64, u64)> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    struct Case {
        dir: tempfile::TempDir,
    }

    impl Case {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
            }
        }

        /// The folder `path`, with symlinks resolved.
        fn folder(&self, path: &str) -> PathBuf {
            let folder = self.dir.path().join(path);
            fs::create_dir_all(&folder).unwrap();
            fs::canonicalize(folder).unwrap()
        }

        fn worktree(&self, common: &Path, name: &str, checkout: &Path) -> PathBuf {
            let admin = common.join("worktrees").join(name);
            fs::create_dir_all(&admin).unwrap();
            let target = checkout.join(".git");
            fs::write(admin.join("gitdir"), format!("{}\n", target.display())).unwrap();
            admin
        }
    }

    fn named(folders: &[PathBuf]) -> Vec<Folder> {
        folders.iter().cloned().map(Folder::Named).collect()
    }

    fn home(folder: PathBuf) -> Vec<Folder> {
        vec![Folder::Home(folder)]
    }

    fn search(paths: &[&Path], folders: &[Folder]) -> (Vec<bool>, Checkouts) {
        let ids: Vec<_> = paths.iter().map(|path| branch::repo_id(path)).collect();
        let stores = ids.iter().cloned().collect();
        let found = Checkouts::search(stores, folders, Path::new("/no/data")).unwrap();
        let hits = ids.iter().map(|id| found.of_store(id).is_some()).collect();
        (hits, found)
    }

    #[test]
    fn stores_are_matched_by_both_names_of_a_folder() {
        let case = Case::new();
        let near = case.folder("a/near");
        let deep = case.folder("a/b/c/d/deep");
        let stores = HashSet::from([
            branch::repo_id(&near),
            branch::legacy_repo_id(&deep),
            branch::repo_id(Path::new("/gone")),
        ]);
        let found =
            Checkouts::search(stores, &home(case.folder("a")), Path::new("/no/data")).unwrap();
        assert_eq!(found.of_store(&branch::repo_id(&near)), Some(&*near));
        assert_eq!(found.of_store(&branch::legacy_repo_id(&deep)), Some(&*deep));
        assert_eq!(found.of_store(&branch::repo_id(Path::new("/gone"))), None);
        assert!(found.not_searched.is_empty());
    }

    #[test]
    fn a_folder_reached_through_a_link_is_known_by_both_paths() {
        let case = Case::new();
        let repo = case.folder("real/repo");
        let link = case.folder("").join("link");
        std::os::unix::fs::symlink(case.folder("real"), &link).unwrap();
        let through_link = link.join("repo");
        let (hits, found) = search(
            &[&repo, &through_link, &link],
            &named(std::slice::from_ref(&link)),
        );
        assert_eq!(hits, [true, true, true]);
        assert_eq!(found.searched, [case.folder("real")]);
        // A link inside a folder is compared but not followed.
        let link = case.folder("links").join("link");
        std::os::unix::fs::symlink("../real/repo", &link).unwrap();
        let (hits, _) = search(&[&link, &repo, &through_link], &home(case.folder("links")));
        assert_eq!(hits, [true, true, false]);

        // Also by the name that a link above gives it.
        let alias = case.folder("").join("alias");
        std::os::unix::fs::symlink(case.folder("links"), &alias).unwrap();
        let (hits, _) = search(&[&alias.join("link")], &named(std::slice::from_ref(&alias)));
        assert_eq!(hits, [true]);
    }

    #[test]
    fn the_target_of_a_link_is_known_by_all_its_names() {
        let case = Case::new();
        let real = case.folder("real");
        let alias = case.folder("").join("alias");
        std::os::unix::fs::symlink(&real, &alias).unwrap();
        // Nothing is there, so only the links lead to these names.
        std::os::unix::fs::symlink("one", real.join("relative")).unwrap();
        std::os::unix::fs::symlink(alias.join("two"), real.join("absolute")).unwrap();
        let names = ["one", "two"].map(|name| [real.join(name), alias.join(name)]);
        let paths: Vec<_> = names.iter().flatten().map(PathBuf::as_path).collect();
        let (hits, _) = search(&paths, &named(std::slice::from_ref(&alias)));
        assert_eq!(hits, [true; 4]);

        // The link that is searched can be inside its own target.
        let inside = real.join("inside");
        std::os::unix::fs::symlink(&real, &inside).unwrap();
        std::os::unix::fs::symlink(inside.join("three"), real.join("to-three")).unwrap();
        let (hits, _) = search(
            &[&real.join("three")],
            &named(std::slice::from_ref(&inside)),
        );
        assert_eq!(hits, [true]);
    }

    #[test]
    fn worktrees_elsewhere_are_found_through_their_repository() {
        let case = Case::new();
        let main = case.folder("home/main");
        let bare = case.folder("home/bare");
        fs::create_dir(main.join(".git")).unwrap();
        fs::write(bare.join("HEAD"), "").unwrap();
        let live = case.folder("other/live");
        let of_bare = case.folder("other/of-bare");
        let locked = case.folder("other").join("locked");
        let deleted = case.folder("other").join("deleted");
        let unplugged = PathBuf::from("/no-such-drive/checkout");
        let git = main.join(".git");
        case.worktree(&git, "live", &live);
        case.worktree(&bare, "of-bare", &of_bare);
        fs::write(case.worktree(&git, "locked", &locked).join("locked"), "").unwrap();
        case.worktree(&git, "deleted", &deleted);
        case.worktree(&git, "unplugged", &unplugged);
        let (hits, _) = search(
            &[&live, &of_bare, &locked, &unplugged, &deleted],
            &home(case.folder("home")),
        );
        assert_eq!(hits, [true, true, true, true, false]);
    }

    #[test]
    fn what_was_not_searched_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let case = Case::new();
        let closed = case.folder("home/closed");
        let data = case.folder("home/data");
        let inner = case.folder("home/data/store");
        let mode = |mode| fs::set_permissions(&closed, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o000);
        let readable_anyway = fs::read_dir(&closed).is_ok();
        let stores = HashSet::from([branch::repo_id(&inner)]);
        let found = Checkouts::search(stores.clone(), &home(case.folder("home")), &data);
        let by_name =
            Checkouts::search(stores.clone(), &named(std::slice::from_ref(&closed)), &data);
        let temporary = [Folder::Temporary(closed.clone())];
        let temporary = Checkouts::search(stores.clone(), &temporary, &data).unwrap();
        mode(0o700);
        let found = found.unwrap();
        assert_eq!(found.of_store(&branch::repo_id(&inner)), None, "a store");
        if !readable_anyway {
            assert!(found.not_searched.contains(&closed));
            assert!(by_name.is_err(), "a named folder must be searched");
            assert_eq!(temporary.not_searched, [closed]);
        }
        let missing = case.folder("").join("missing");
        assert!(Checkouts::search(stores, &named(&[missing]), &data).is_err());
    }

    #[test]
    fn a_named_folder_is_searched_even_if_it_was_left_out() {
        if !cfg!(target_os = "macos") {
            return;
        }
        let case = Case::new();
        let home = case.folder("home");
        let repo = case.folder("home/Library/Containers/app/repo");
        let apps = home.join("Library/Containers");
        assert_eq!(search(&[&repo], &[Folder::Home(home.clone())]).0, [false]);
        let (hits, _) = search(&[&repo], &[Folder::Temporary(home.clone())]);
        assert_eq!(hits, [true]);
        for folders in [[home.clone(), apps.clone()], [apps, home]] {
            let (hits, found) = search(&[&repo], &named(&folders));
            assert_eq!(hits, [true]);
            assert!(!found.not_searched.contains(&folders[0]));
            assert!(!found.not_searched.contains(&folders[1]));
        }
    }

    #[test]
    fn worktrees_on_a_missing_drive_are_found_however_they_are_written() {
        let case = Case::new();
        let git = case.folder("home/main/.git");
        let relative = case.folder("nas").join("relative");
        let empty_mount_point = case.folder("drive").join("checkout");
        let used_folder = case.folder("used");
        fs::write(used_folder.join("other"), "").unwrap();
        let deleted = used_folder.join("deleted ");
        let admin = case.worktree(&git, "relative", &relative);
        fs::write(admin.join("gitdir"), "../../../../../nas/relative/.git\n").unwrap();
        case.worktree(&git, "mount-point", &empty_mount_point);
        let spaced = case.worktree(&git, "spaced", &deleted);
        let paths: [&Path; 4] = [
            &relative,
            &empty_mount_point,
            &deleted,
            Path::new("/Volumes/no-such-drive"),
        ];
        case.worktree(&git, "volume", paths[3]);
        let folders = home(case.folder("home"));
        assert_eq!(search(&paths, &folders).0, [true, true, false, true]);
        fs::write(spaced.join("locked"), "").unwrap();
        assert_eq!(search(&paths, &folders).0, [true; 4]);
    }

    #[test]
    fn overlapping_folders_are_known_by_all_their_names() {
        let case = Case::new();
        let repo = case.folder("real/work/repo");
        let alias = case.folder("").join("alias");
        std::os::unix::fs::symlink(case.folder("real"), &alias).unwrap();
        let folders = named(&[case.folder("real/work"), case.folder("real"), alias.clone()]);
        let (hits, found) = search(&[&repo, &alias.join("work/repo")], &folders);
        assert_eq!(hits, [true, true]);
        assert_eq!(found.searched.len(), 2);
    }

    #[test]
    fn a_folder_that_contains_itself_is_a_loop() {
        let step = |id, above| {
            Arc::new(Step {
                path: PathBuf::new(),
                id: Some((1, id)),
                above,
            })
        };
        let inner = step(3, Some(step(2, Some(step(1, None)))));
        assert!(!inner.is_loop());
        assert!(step(1, Some(inner)).is_loop());
    }
}
