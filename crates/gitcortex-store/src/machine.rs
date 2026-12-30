//! Whether a path that is missing here says anything about the machine that
//! recorded it.

use std::path::{Path, PathBuf};

use crate::swap;

/// Why stores below `data_root` cannot be cleaned up automatically, if so.
pub(crate) fn cannot_judge(data_root: &Path) -> Option<&'static str> {
    if in_container() {
        return Some("a container does not see all checkouts");
    }
    // It will be created there.
    let Ok(data_root) = std::path::absolute(data_root) else {
        return Some("the data folder cannot be found");
    };
    let existing = data_root.ancestors().find(|dir| swap::exists(dir));
    if existing.is_none_or(may_be_shared) {
        return Some("another machine may use the data folder, because it is on another volume or a network share");
    }
    None
}

/// Containers of one image can share a data volume while the same path is a
/// different checkout in each.
#[cfg(target_os = "linux")]
pub(crate) fn in_container() -> bool {
    [
        "/.dockerenv",
        "/run/.containerenv",
        "/run/systemd/container",
        "/var/run/secrets/kubernetes.io",
        "/.flatpak-info",
    ]
    .iter()
    .any(|marker| swap::exists(Path::new(marker)))
        || ["container", "KUBERNETES_SERVICE_HOST"]
            .iter()
            .any(|name| std::env::var_os(name).is_some())
        || read_mounts().is_none_or(|mounts| has_overlay_root(&mounts))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn in_container() -> bool {
    false
}

#[cfg(target_os = "macos")]
fn may_be_shared(data_root: &Path) -> bool {
    use crate::meta::dir_facts;
    let device = |path: &Path| dir_facts(path).map(|facts| facts.device);
    let data = std::fs::canonicalize(data_root)
        .ok()
        .and_then(|path| device(&path));
    data.is_none() || data != device(Path::new("/Users"))
}

#[cfg(target_os = "linux")]
fn may_be_shared(data_root: &Path) -> bool {
    let (Ok(path), Some(mounts)) = (std::fs::canonicalize(data_root), read_mounts()) else {
        return true;
    };
    is_on_shared_filesystem(&mounts, &path)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn may_be_shared(_data_root: &Path) -> bool {
    true
}

/// Whether something is mounted at `path` or above it, but below `top`. Bind
/// mounts have the device number of the folder that they show.
#[cfg(target_os = "linux")]
pub(crate) fn is_mounted_below(top: &Path, path: &Path) -> bool {
    read_mounts().is_none_or(|mounts| has_mount_between(&mounts, top, path))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_mounted_below(_top: &Path, _path: &Path) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn read_mounts() -> Option<String> {
    std::fs::read_to_string("/proc/mounts").ok()
}

/// Mount points and filesystem types, in the order of mounting.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn mount_points(mounts: &str) -> impl DoubleEndedIterator<Item = (PathBuf, &str)> {
    mounts.lines().filter_map(|line| {
        let mut fields = line.split_whitespace().skip(1);
        let dir = fields
            .next()?
            .replace("\\040", " ")
            .replace("\\011", "\t")
            .replace("\\134", "\\");
        Some((PathBuf::from(dir), fields.next()?))
    })
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn has_overlay_root(mounts: &str) -> bool {
    mount_points(mounts)
        .rev()
        .find(|(dir, _)| dir == Path::new("/"))
        .is_none_or(|(_, kind)| kind.contains("overlay") || kind == "aufs")
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn has_mount_between(mounts: &str, top: &Path, path: &Path) -> bool {
    mount_points(mounts).any(|(dir, _)| dir != top && dir.starts_with(top) && path.starts_with(dir))
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_on_shared_filesystem(mounts: &str, path: &Path) -> bool {
    const LOCAL: [&str; 10] = [
        "ext2", "ext3", "ext4", "xfs", "btrfs", "zfs", "f2fs", "bcachefs", "tmpfs", "ecryptfs",
    ];
    mount_points(mounts)
        .filter(|(dir, _)| path.starts_with(dir))
        // The last of equals is on top.
        .max_by_key(|(dir, _)| dir.components().count())
        .is_none_or(|(_, kind)| !LOCAL.contains(&kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn containers_and_unreadable_mount_lists_are_recognised() {
        assert!(!has_overlay_root(
            "/dev/sda1 / ext4 rw 0 0\noverlay /var/lib/docker/x overlay rw 0 0\n"
        ));
        assert!(has_overlay_root("overlay / overlay rw 0 0\n"));
        assert!(has_overlay_root(
            "rootfs / rootfs rw 0 0\noverlay / overlay rw 0 0\n"
        ));
        assert!(has_overlay_root(
            "fuse-overlayfs / fuse.fuse-overlayfs rw 0 0\n"
        ));
        assert!(has_overlay_root("none / aufs rw 0 0\n"));
        assert!(has_overlay_root(""));
    }

    #[test]
    fn only_data_on_a_local_filesystem_belongs_to_this_machine() {
        let mounts = "/dev/sda1 / ext4 rw 0 0\nserver:/home /home nfs4 rw 0 0\n\
             /dev/sdb1 /home/me/fast\\040disk xfs rw 0 0\nhost /mnt/share virtiofs rw 0 0\n";
        for (path, shared) in [
            ("/var/lib/gcx", false),
            ("/home/me/.local/share/gitcortex", true),
            ("/home/me/fast disk/gitcortex", false),
            ("/mnt/share/gitcortex", true),
        ] {
            assert_eq!(
                is_on_shared_filesystem(mounts, Path::new(path)),
                shared,
                "{path}"
            );
        }
        assert!(is_on_shared_filesystem("", Path::new("/a")));
    }

    #[test]
    fn mounts_inside_a_temporary_folder_are_found() {
        let mounts = "/dev/sda1 / ext4 rw 0 0\n/dev/sda1 /tmp ext4 rw 0 0\n\
             /dev/sda1 /tmp/box ext4 rw 0 0\n";
        let between = |path| has_mount_between(mounts, Path::new("/tmp"), Path::new(path));
        assert!(between("/tmp/box/repo"));
        assert!(between("/tmp/box"));
        assert!(!between("/tmp/boxes/repo"));
        assert!(!between("/tmp/other/repo"));
    }

    #[test]
    fn the_folders_of_this_test_belong_to_this_machine() {
        let dir = tempfile::tempdir().unwrap();
        if cfg!(target_os = "macos") {
            assert_eq!(cannot_judge(dir.path()), None);
        }
        let missing = dir.path().join("missing");
        assert_eq!(cannot_judge(&missing), cannot_judge(dir.path()));
    }
}
