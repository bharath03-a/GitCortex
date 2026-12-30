//! Looks for the checkouts of stores without `repo.json`. The name of a store is a
//! hash of the path of its checkout, so it can only be compared with folders that
//! exist, and not be turned back into a path.

use std::{
    collections::{HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
};

use gitcortex_core::error::{GitCortexError, Result};

use crate::{branch, swap::exists};

/// Below the home folder. macOS asks for permission when a program looks into the
/// data of other apps.
const DATA_OF_OTHER_APPS: [&str; 2] = ["Library/Containers", "Library/Group Containers"];
const THREADS: usize = 8;

/// The result of a search for the checkouts of some stores.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Checkouts {
    found: HashMap<String, PathBuf>,
    pub searched: Vec<PathBuf>,
    /// Folders below `searched` that were left out or could not be read.
    pub not_searched: Vec<PathBuf>,
}

impl Checkouts {
    /// Compare `stores` with every folder in `folders`, and with the worktrees of
    /// the repositories there. Folders on other drives are left out unless they are
    /// in `folders` themselves. Changes nothing.
    pub fn search(stores: &HashSet<String>, folders: &[PathBuf], data_root: &Path) -> Result<Self> {
        let mut search = Search {
            stores,
            data_root: resolved(data_root),
            left_out: HashSet::new(),
            visited: HashSet::new(),
            result: Self::default(),
        };
        for folder in folders {
            search.below(folder)?;
        }
        let mut result = search.result;
        let searched = &result.searched;
        result.not_searched.retain(|dir| !searched.contains(dir));
        result.not_searched.sort();
        result.not_searched.dedup();
        Ok(result)
    }

    pub fn of_store(&self, store: &str) -> Option<&Path> {
        self.found.get(store).map(PathBuf::as_path)
    }
}

/// The folders that are searched without being named: the home folder and the
/// temporary folders.
pub fn usual_folders() -> Vec<PathBuf> {
    let home = directories::BaseDirs::new().map(|dirs| dirs.home_dir().to_path_buf());
    let temporary = [
        std::env::temp_dir(),
        PathBuf::from("/tmp"),
        PathBuf::from("/var/tmp"),
    ];
    home.into_iter()
        .chain(temporary.into_iter().filter(|dir| dir.is_dir()))
        .collect()
}

struct Search<'a> {
    stores: &'a HashSet<String>,
    data_root: PathBuf,
    left_out: HashSet<PathBuf>,
    visited: HashSet<PathBuf>,
    result: Checkouts,
}

/// What one folder holds.
#[derive(Default)]
struct Listing {
    folders: Vec<PathBuf>,
    matches: Vec<(String, PathBuf)>,
    unreadable: Option<PathBuf>,
}

impl Search<'_> {
    fn below(&mut self, folder: &Path) -> Result<()> {
        let named = std::path::absolute(folder)?;
        let unreadable = |error: io::Error| {
            GitCortexError::Store(format!("cannot search {}: {error}", folder.display()))
        };
        let top = fs::canonicalize(&named).map_err(unreadable)?;
        fs::read_dir(&top).map_err(unreadable)?;
        let device = device(&top);
        if cfg!(target_os = "macos") {
            self.left_out
                .extend(DATA_OF_OTHER_APPS.map(|dir| top.join(dir)));
        }
        self.left_out.remove(&top);

        let mut level = vec![top.clone()];
        while !level.is_empty() {
            let mut inner = Vec::new();
            for listing in self.read_all(&level, &top, &named) {
                self.result.found.extend(listing.matches);
                self.result.not_searched.extend(listing.unreadable);
                inner.extend(listing.folders);
            }
            level = Vec::with_capacity(inner.len());
            for dir in inner {
                if dir == self.data_root {
                    continue;
                }
                if self.left_out.contains(&dir) || self::device(&dir) != device {
                    self.result.not_searched.push(dir);
                } else if self.visited.insert(dir.clone()) {
                    level.push(dir);
                }
            }
        }
        self.result.searched.push(top);
        Ok(())
    }

    fn read_all(&self, dirs: &[PathBuf], top: &Path, named: &Path) -> Vec<Listing> {
        let part = dirs.len().div_ceil(THREADS).max(1);
        let read_part = |dirs: &[PathBuf]| -> Vec<Listing> {
            dirs.iter().map(|dir| self.read(dir, top, named)).collect()
        };
        std::thread::scope(|scope| {
            let workers: Vec<_> = dirs
                .chunks(part)
                .map(|dirs| scope.spawn(move || read_part(dirs)))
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

    fn read(&self, dir: &Path, top: &Path, named: &Path) -> Listing {
        let mut listing = Listing::default();
        self.compare(dir, &mut listing);
        if let Ok(inner) = dir.strip_prefix(top) {
            // `components` drops the slash that joining nothing leaves behind.
            let as_named: PathBuf = named.join(inner).components().collect();
            self.compare(&as_named, &mut listing);
        }
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return listing,
            Err(_) => {
                listing.unreadable = Some(dir.to_path_buf());
                return listing;
            }
        };
        for entry in entries {
            let Ok((kind, entry)) = entry.and_then(|entry| Ok((entry.file_type()?, entry))) else {
                listing.unreadable = Some(dir.to_path_buf());
                continue;
            };
            let path = entry.path();
            if entry.file_name() == ".git" {
                self.compare_worktrees(&branch::resolve_git_common_dir(dir), &mut listing);
            } else if kind.is_dir() {
                if entry.file_name() == "worktrees" && exists(&dir.join("HEAD")) {
                    self.compare_worktrees(dir, &mut listing);
                }
                listing.folders.push(path);
            } else if kind.is_symlink() {
                self.compare(&path, &mut listing);
            }
        }
        listing
    }

    /// Worktrees can be anywhere, also on a drive that is not connected now.
    fn compare_worktrees(&self, common_dir: &Path, listing: &mut Listing) {
        let Ok(entries) = fs::read_dir(common_dir.join("worktrees")) else {
            return;
        };
        for admin in entries.flatten().map(|entry| entry.path()) {
            let Ok(raw) = fs::read_to_string(admin.join("gitdir")) else {
                continue;
            };
            let dot_git = admin.join(raw.trim());
            let Some(checkout) = dot_git.parent() else {
                continue;
            };
            let deleted = !exists(checkout)
                && !exists(&admin.join("locked"))
                && checkout.parent().is_some_and(exists);
            if deleted {
                continue;
            }
            self.compare(checkout, listing);
            if let Ok(resolved) = fs::canonicalize(checkout) {
                self.compare(&resolved, listing);
            }
        }
    }

    fn compare(&self, path: &Path, listing: &mut Listing) {
        for id in [branch::repo_id(path), branch::legacy_repo_id(path)] {
            if self.stores.contains(&id) {
                listing.matches.push((id, path.to_path_buf()));
            }
        }
    }
}

fn resolved(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    fs::symlink_metadata(path).ok().map(|facts| facts.dev())
}

#[cfg(not(unix))]
fn device(_path: &Path) -> Option<u64> {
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

    fn search(paths: &[&Path], folders: &[PathBuf]) -> (Vec<bool>, Checkouts) {
        let ids: Vec<_> = paths.iter().map(|path| branch::repo_id(path)).collect();
        let stores = ids.iter().cloned().collect();
        let found = Checkouts::search(&stores, folders, Path::new("/no/data")).unwrap();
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
        let found = Checkouts::search(&stores, &[case.folder("a")], Path::new("/no/data")).unwrap();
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
        let (hits, found) = search(&[&repo, &through_link, &link], std::slice::from_ref(&link));
        assert_eq!(hits, [true, true, true]);
        assert_eq!(found.searched, [case.folder("real")]);
        // A link inside a folder is compared but not followed.
        let (hits, _) = search(&[&link, &through_link], &[case.folder("")]);
        assert_eq!(hits, [true, false]);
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
            &[case.folder("home")],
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
        let found = Checkouts::search(&stores, &[case.folder("home")], &data);
        let named = Checkouts::search(&stores, std::slice::from_ref(&closed), &data);
        mode(0o700);
        let found = found.unwrap();
        assert_eq!(found.of_store(&branch::repo_id(&inner)), None, "a store");
        if !readable_anyway {
            assert!(found.not_searched.contains(&closed));
            assert!(named.is_err(), "a named folder must be searched");
        }
        let missing = case.folder("").join("missing");
        assert!(Checkouts::search(&stores, &[missing], &data).is_err());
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
        assert_eq!(search(&[&repo], std::slice::from_ref(&home)).0, [false]);
        for folders in [[home.clone(), apps.clone()], [apps, home]] {
            let (hits, found) = search(&[&repo], &folders);
            assert_eq!(hits, [true]);
            assert!(!found.not_searched.contains(&folders[0]));
            assert!(!found.not_searched.contains(&folders[1]));
        }
    }
}
