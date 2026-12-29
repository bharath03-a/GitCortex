//! The `.gitcortex/ignore` rules a working-tree graph was indexed under.
use std::{io::Read, os::unix::ffi::OsStrExt, path::Path};

const IGNORE_FILE: &str = ".gitcortex/ignore";
/// Never equals a blob hash. Not empty: gcx 0.8.1 reads that as "no rules".
const UNKNOWN_RULES: &str = "unknown";
const MAX_IGNORE_BYTES: u64 = 16 * 1024 * 1024;

/// Blob hash of the working-tree rules, `None` when there are none. A symlink
/// is followed, as the indexer follows it, so the hash names the rules that
/// apply. Errors when they cannot be read (a directory, denied, or oversized).
pub fn rules_hash(root: &Path) -> anyhow::Result<Option<String>> {
    let path = root.join(IGNORE_FILE);
    // Checked before opening: opening a FIFO would block.
    let metadata = match std::fs::metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    anyhow::ensure!(
        metadata.is_file() && metadata.len() <= MAX_IGNORE_BYTES,
        "{IGNORE_FILE} is not a regular file within {MAX_IGNORE_BYTES} bytes"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    std::fs::File::open(&path)?
        .take(MAX_IGNORE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() as u64 <= MAX_IGNORE_BYTES,
        "{IGNORE_FILE} grew while hashing"
    );
    Ok(Some(
        git2::Oid::hash_object(git2::ObjectType::Blob, &bytes)?.to_string(),
    ))
}

struct CommittedRules {
    id: String,
    is_link: bool,
    is_file: bool,
}

fn committed_rules(root: &Path, rev: &str) -> anyhow::Result<Option<CommittedRules>> {
    let repo = git2::Repository::open(root)?;
    let tree = repo.find_commit(git2::Oid::from_str(rev)?)?.tree()?;
    match tree.get_path(Path::new(IGNORE_FILE)) {
        Ok(entry) => Ok(Some(CommittedRules {
            id: entry.id().to_string(),
            is_link: entry.filemode() == i32::from(git2::FileMode::Link),
            is_file: entry.kind() == Some(git2::ObjectType::Blob)
                && entry.filemode() != i32::from(git2::FileMode::Link),
        })),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Hash of the rules under which `rev` is indexed from Git objects. `None` when
/// it has none, or only a symlink, whose target is not in the commit.
pub fn committed_rules_hash(root: &Path, rev: &str) -> anyhow::Result<Option<String>> {
    Ok(committed_rules(root, rev)?
        .filter(|rules| rules.is_file)
        .map(|rules| rules.id))
}

/// Whether committed rules at `head` were edited or deleted in the working
/// tree. For a committed symlink this compares the link itself: the rules it
/// points to are not in the commit, and `indexed_rules_match` checks them.
pub fn rules_modified(root: &Path, head: &str) -> anyhow::Result<bool> {
    let Some(committed) = committed_rules(root, head)? else {
        return Ok(false);
    };
    let path = root.join(IGNORE_FILE);
    let is_link = std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_symlink());
    if is_link != committed.is_link {
        return Ok(true);
    }
    let current = if is_link {
        let link = std::fs::read_link(&path)?;
        let link = git2::Oid::hash_object(git2::ObjectType::Blob, link.as_os_str().as_bytes())?;
        Some(link.to_string())
    } else {
        rules_hash(root)?
    };
    Ok(current != Some(committed.id))
}

/// Record the rules of a finished index run: `before` is their hash from when
/// it started, `None` if they could not be read. If they changed meanwhile,
/// nothing is known about the graph, and an old record must not match it. Then
/// this returns `false`, and the caller must leave the branch marked dirty,
/// because the record is only compared for the checked-out branch.
pub fn record_run_rules(
    root: &Path,
    branch: &str,
    before: Option<&Option<String>>,
) -> anyhow::Result<bool> {
    let settled = before.filter(|rules| rules_hash(root).is_ok_and(|now| now == **rules));
    let record = settled.map_or(Some(UNKNOWN_RULES), |rules| rules.as_deref());
    persist_indexed_rules(root, branch, record)?;
    Ok(settled.is_some())
}

/// Persist the `.gitcortex/ignore` rules hash under which `branch` was indexed.
pub fn persist_indexed_rules(root: &Path, branch: &str, hash: Option<&str>) -> anyhow::Result<()> {
    let repo_id = gitcortex_store::branch::storage_repo_id(root);
    gitcortex_store::branch::write_indexed_ignore_hash(&repo_id, branch, hash)?;
    Ok(())
}

/// Whether `branch`'s persisted `.ignore` rules marker agrees with `current`.
///
/// Legacy stores that predate `.ignore` markers (marker absent) are treated as
/// matching only when no `.gitcortex/ignore` file is present on disk (`None`),
/// so an untracked `.gitcortex/ignore` created or edited offline always fails
/// closed to `unverified`.
pub fn indexed_rules_match(
    root: &Path,
    branch: &str,
    current: &Option<String>,
) -> anyhow::Result<bool> {
    let repo_id = gitcortex_store::branch::storage_repo_id(root);
    match gitcortex_store::branch::read_indexed_ignore_hash(&repo_id, branch)? {
        Some(recorded) => Ok(recorded == *current),
        None => Ok(current.is_none()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::test_support::{commit_file, TempRepo};

    #[test]
    fn untracked_rules_are_not_modified_but_edited_tracked_rules_are() {
        let repo = TempRepo::init();
        let head = commit_file(repo.path(), "a.rs", "pub fn a() {}\n", "a");
        assert_eq!(rules_hash(repo.path()).expect("hash"), None);
        std::fs::create_dir_all(repo.path().join(".gitcortex")).expect("mkdir");
        std::fs::write(repo.path().join(IGNORE_FILE), "x.rs\n").expect("rules");
        assert!(!rules_modified(repo.path(), &head).expect("untracked"));
        let head = commit_file(repo.path(), IGNORE_FILE, "x.rs\n", "rules");
        assert!(!rules_modified(repo.path(), &head).expect("committed"));
        std::fs::write(repo.path().join(IGNORE_FILE), "y.rs\n").expect("edit");
        assert!(rules_modified(repo.path(), &head).expect("edited"));
        std::fs::remove_file(repo.path().join(IGNORE_FILE)).expect("delete");
        assert!(rules_modified(repo.path(), &head).expect("deleted"));
    }

    #[test]
    fn symlinked_rules_are_hashed_by_content_and_modified_by_link() {
        let repo = TempRepo::init();
        let root = repo.path();
        std::fs::create_dir_all(root.join(".gitcortex")).expect("mkdir");
        std::fs::write(root.join("rules"), "x.rs\n").expect("target");
        std::os::unix::fs::symlink("../rules", root.join(IGNORE_FILE)).expect("symlink");
        let head = commit_file(root, "a.rs", "pub fn a() {}\n", "link");
        let first = rules_hash(root).expect("hash");
        assert!(first.is_some());
        assert!(!rules_modified(root, &head).expect("unchanged link"));

        std::fs::write(root.join("rules"), "y.rs\n").expect("edit target");
        assert_ne!(rules_hash(root).expect("hash"), first);

        std::fs::remove_file(root.join(IGNORE_FILE)).expect("unlink");
        std::os::unix::fs::symlink("../gone", root.join(IGNORE_FILE)).expect("dangling");
        assert_eq!(rules_hash(root).expect("dangling"), None);
        assert!(rules_modified(root, &head).expect("relinked"));
    }

    #[test]
    fn a_link_never_equals_a_file_that_holds_its_target() {
        let repo = TempRepo::init();
        let root = repo.path();
        let head = commit_file(root, IGNORE_FILE, "shared", "file");
        std::fs::write(root.join(".gitcortex/shared"), "a.rs\n").expect("target");
        std::fs::remove_file(root.join(IGNORE_FILE)).expect("remove");
        std::os::unix::fs::symlink("shared", root.join(IGNORE_FILE)).expect("link");
        assert!(rules_modified(root, &head).expect("file became link"));

        let head = commit_file(root, "a.rs", "", "link");
        assert!(!rules_modified(root, &head).expect("committed link"));
        assert_eq!(committed_rules_hash(root, &head).expect("link"), None);
        std::fs::remove_file(root.join(IGNORE_FILE)).expect("remove");
        std::fs::write(root.join(IGNORE_FILE), "shared").expect("file");
        assert!(rules_modified(root, &head).expect("link became file"));
    }

    #[test]
    fn large_rules_are_hashed_and_a_directory_is_an_error() {
        let repo = TempRepo::init();
        let path = repo.path().join(IGNORE_FILE);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, "nothing/here\n".repeat(40_000)).expect("rules");
        assert!(rules_hash(repo.path()).expect("large").is_some());
        std::fs::remove_file(&path).expect("remove");
        std::fs::create_dir(&path).expect("directory");
        assert!(rules_hash(repo.path()).is_err());
    }
}
