//! Shared Git retention rules for daemon, hook, and manual branch GC.
use std::{
    cell::{Cell, RefCell},
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::mpsc,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gitcortex_store::{
    branch::{self, BranchKind},
    kuzu::{BranchGcReport, KuzuGraphStore},
    meta::BranchEntry,
};

struct GitOutput {
    code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

/// Limit on collecting the whole Git inventory; past it nothing is deleted.
const GIT_INVENTORY_TIMEOUT: Duration = Duration::from_secs(10);

fn git_timed_out() -> anyhow::Error {
    io::Error::new(io::ErrorKind::TimedOut, "git inventory timed out").into()
}

type PipeBytes = mpsc::Receiver<io::Result<Vec<u8>>>;

fn read_pipe(mut pipe: impl Read + Send + 'static) -> PipeBytes {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let result = pipe.read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    });
    receiver
}

fn wait_for_git(
    child: &mut std::process::Child,
    stdout: &PipeBytes,
    stderr: &PipeBytes,
    deadline: Instant,
) -> Result<GitOutput> {
    let receive = |pipe: &PipeBytes| -> Result<Vec<u8>> {
        let left = deadline.saturating_duration_since(Instant::now());
        Ok(pipe.recv_timeout(left).map_err(|_| git_timed_out())??)
    };
    let (stdout, stderr) = (receive(stdout)?, receive(stderr)?);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(GitOutput {
                code: status.code(),
                stdout,
                stderr,
            });
        }
        if Instant::now() >= deadline {
            return Err(git_timed_out());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Run Git, never blocking past `deadline` even if a helper keeps its pipes open.
fn run_git(program: &OsStr, root: &Path, args: &[&str], deadline: Instant) -> Result<GitOutput> {
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANGUAGE", "C")
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("start git")?;
    let stdout = read_pipe(child.stdout.take().context("git stdout")?);
    let stderr = read_pipe(child.stderr.take().context("git stderr")?);
    let result = wait_for_git(&mut child, &stdout, &stderr, deadline);
    if result.is_err() {
        let _ = child.kill();
        // Reap off-thread: a process stuck in the kernel may not die promptly.
        std::thread::spawn(move || child.wait());
    }
    result
}

const BRANCH_REF: &str = "branch refs/heads/";

/// Kuzu ignores case in table names, and some filesystems do in sidecar names,
/// so keys that fold together can name the same storage. Per-character folding also matches
/// pairs such as the Greek sigmas that lowercasing alone keeps apart.
fn storage_identity(key: &str) -> String {
    key.chars()
        .flat_map(char::to_uppercase)
        .flat_map(char::to_lowercase)
        .collect()
}

pub struct GitKeepState {
    /// Full names under `refs/heads/`, plus every checked-out spelling.
    local_branches: HashSet<String>,
    preserve_detached: bool,
    /// `(worktree_id_8hex, full_head_sha)` for each currently detached worktree.
    detached_heads: Vec<(String, String)>,
}

impl GitKeepState {
    /// Collect the inventory by running Git. Call this without the store lock.
    pub fn load(repo_root: &Path) -> Result<Self> {
        Self::load_with(OsStr::new("git"), repo_root, GIT_INVENTORY_TIMEOUT)
    }

    pub(crate) fn load_with(program: &OsStr, repo_root: &Path, timeout: Duration) -> Result<Self> {
        let deadline = Instant::now() + timeout;
        let git = |args: &[&str]| run_git(program, repo_root, args, deadline);
        let refs = git(&["for-each-ref", "--format=%(refname:lstrip=2)", "refs/heads"])
            .context("git for-each-ref failed")?;
        if refs.code != Some(0) {
            anyhow::bail!("git for-each-ref refs/heads failed");
        }
        let local_branches: HashSet<String> = String::from_utf8(refs.stdout)?
            .lines()
            .filter(|l| !l.is_empty())
            .map(ToOwned::to_owned)
            .collect();

        let worktrees =
            git(&["worktree", "list", "--porcelain", "-z"]).context("git worktree list failed")?;
        Self::from_inventory(local_branches, &worktrees, || {
            git(&["worktree", "list", "--porcelain"]).context("legacy git worktree list failed")
        })
    }

    fn from_inventory(
        mut local_branches: HashSet<String>,
        wt_out: &GitOutput,
        legacy_list: impl FnOnce() -> Result<GitOutput>,
    ) -> Result<Self> {
        // Older Git (including 2.15) rejects -z. Its line-oriented output
        // cannot represent every worktree path unambiguously. Validate that
        // the inventory is available, then keep every detached snapshot.
        if wt_out.code == Some(129)
            && String::from_utf8_lossy(&wt_out.stderr).contains("unknown switch `z'")
        {
            let legacy = legacy_list()?;
            if legacy.code != Some(0) || !legacy.stdout.starts_with(b"worktree ") {
                anyhow::bail!("legacy git worktree inventory unavailable");
            }
            local_branches.extend(
                String::from_utf8_lossy(&legacy.stdout)
                    .lines()
                    .filter_map(|line| line.strip_prefix(BRANCH_REF))
                    .map(ToOwned::to_owned),
            );
            return Ok(Self {
                local_branches,
                preserve_detached: true,
                detached_heads: Vec::new(),
            });
        }
        if wt_out.code != Some(0) || !wt_out.stdout.starts_with(b"worktree ") {
            anyhow::bail!("git worktree list failed");
        }
        // Treat unreadable inventories as unknown rather than pruning from them.
        let text = std::str::from_utf8(&wt_out.stdout)?;
        let mut detached_heads = Vec::new();
        for record in text.split("\0\0") {
            let mut path = None;
            let mut head = None;
            let mut detached = false;
            for field in record.split('\0') {
                if let Some(value) = field.strip_prefix("worktree ") {
                    path = Some(value);
                } else if let Some(value) = field.strip_prefix("HEAD ") {
                    head = Some(value);
                } else if field == "detached" {
                    detached = true;
                } else if let Some(value) = field.strip_prefix(BRANCH_REF) {
                    local_branches.insert(value.to_owned());
                }
            }
            if detached {
                let (Some(path), Some(head)) = (path, head) else {
                    anyhow::bail!("incomplete detached worktree record");
                };
                detached_heads.push((branch::worktree_id(Path::new(path)), head.to_owned()));
            }
        }

        Ok(Self {
            local_branches,
            preserve_detached: false,
            detached_heads,
        })
    }

    pub fn should_keep(&self, entry: &BranchEntry) -> bool {
        // A valid local ref can look like a detached snapshot key. Indexing uses
        // Git's short name, which gains a prefix when a tag shares the name.
        let name = entry.name.as_str();
        if [
            Some(name),
            name.strip_prefix("heads/"),
            name.strip_prefix("refs/heads/"),
        ]
        .into_iter()
        .flatten()
        .any(|branch| self.local_branches.contains(branch))
        {
            return true;
        }
        let storage = storage_identity(&entry.key);
        if self
            .local_branches
            .iter()
            .any(|live| storage_identity(&branch::sanitize(live)) == storage)
        {
            return true;
        }
        match entry.kind {
            BranchKind::Commit => true,
            // Uppercase hex shares storage with a possibly live snapshot key.
            BranchKind::Branch => branch::key_kind(&storage) != BranchKind::Branch,
            BranchKind::Detached if self.preserve_detached => true,
            BranchKind::Detached => {
                if let Some(wt_id) = entry.worktree_id.as_deref() {
                    let short_sha = entry
                        .name
                        .strip_prefix(&format!("detached_{wt_id}_"))
                        .unwrap_or(&entry.name);
                    self.detached_heads
                        .iter()
                        .any(|(id, sha)| id == wt_id && sha.starts_with(short_sha))
                } else {
                    self.detached_heads
                        .iter()
                        .any(|(_, sha)| sha.starts_with(&entry.name))
                }
            }
        }
    }
}

fn path_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Returns the `HEAD` path for a registered linked worktree, `Ok(None)` for
/// entries clearly unrelated to Git worktrees (such as `.DS_Store` or empty
/// leftover directories), and `Err` for genuine registrations whose link or
/// `HEAD` cannot be verified.
fn worktree_head_path(entry: &fs::DirEntry) -> Result<Option<PathBuf>> {
    let path = entry.path();
    let file_type = match entry.file_type() {
        Ok(file_type) => file_type,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if file_type.is_symlink() {
        match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => return Ok(None),
            Err(error) => {
                if !path_exists(&path)? {
                    return Ok(None);
                }
                return Err(error.into());
            }
        }
    } else if !file_type.is_dir() {
        return Ok(None);
    }

    let gitdir = path.join("gitdir");
    let head = path.join("HEAD");
    let commondir = path.join("commondir");
    if !path_exists(&gitdir)? {
        if path_exists(&head)? || path_exists(&commondir)? {
            anyhow::bail!("registered worktree is missing gitdir link");
        }
        return Ok(None);
    }

    let gitdir_meta = fs::metadata(&gitdir)?;
    anyhow::ensure!(gitdir_meta.is_file(), "worktree gitdir is not a file");
    let gitdir_bytes = fs::read(&gitdir)?;
    anyhow::ensure!(
        !gitdir_bytes.contains(&0) && gitdir_bytes.iter().any(|b| !b.is_ascii_whitespace()),
        "worktree gitdir link is empty or invalid"
    );

    let head_meta = fs::metadata(&head)?;
    anyhow::ensure!(head_meta.is_file(), "worktree HEAD is not a file");
    Ok(Some(head))
}

fn is_valid_oid(oid: &str) -> bool {
    (oid.len() == 40 || oid.len() == 64) && oid.as_bytes().iter().all(u8::is_ascii_hexdigit)
}

/// Branches and checkouts as they are now, read without starting Git so it is
/// safe under the store lock.
struct CurrentRefs {
    branches: GitKeepState,
    detached: Vec<String>,
}

impl CurrentRefs {
    fn read(repo_root: &Path) -> Result<Self> {
        let repo = git2::Repository::open(repo_root)?;
        let mut local_branches = HashSet::new();
        for branch in repo.branches(Some(git2::BranchType::Local))? {
            let (branch, _) = branch?;
            local_branches.insert(String::from_utf8(branch.name_bytes()?.to_vec())?);
        }

        // HEAD can name a branch with no commit yet, or spell one differently.
        let mut heads = vec![repo.commondir().join("HEAD")];
        match fs::read_dir(repo.commondir().join("worktrees")) {
            Ok(entries) => {
                for entry in entries {
                    let entry = entry?;
                    if let Some(head) = worktree_head_path(&entry)? {
                        heads.push(head);
                    }
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let mut detached = Vec::new();
        for head in heads {
            let head = fs::read_to_string(head)?;
            let trimmed = head.trim();
            anyhow::ensure!(!trimmed.is_empty(), "empty HEAD");
            match trimmed.strip_prefix("ref:") {
                Some(target) => {
                    let target = target.trim();
                    anyhow::ensure!(target.starts_with("refs/"), "invalid symbolic HEAD");
                    if let Some(branch) = target.strip_prefix("refs/heads/") {
                        local_branches.insert(branch.to_owned());
                    }
                }
                None => {
                    anyhow::ensure!(is_valid_oid(trimmed), "invalid detached HEAD");
                    detached.push(trimmed.to_ascii_lowercase());
                }
            }
        }
        Ok(Self {
            branches: GitKeepState {
                local_branches,
                preserve_detached: false,
                detached_heads: Vec::new(),
            },
            detached,
        })
    }

    /// A detached snapshot is kept for any worktree at its commit.
    fn should_keep(&self, entry: &BranchEntry) -> bool {
        let short_sha = entry.name.rsplit('_').next().unwrap_or(&entry.name);
        self.branches.should_keep(entry)
            || (entry.kind == BranchKind::Detached
                && self.detached.iter().any(|sha| sha.starts_with(short_sha)))
    }
}

/// Drop the branches that are stale both in `inventory`, collected before the
/// store was locked, and in the repository immediately before each drop.
pub fn prune_stale_branches(
    repo_root: &Path,
    store: &mut KuzuGraphStore,
    inventory: &GitKeepState,
) -> Result<BranchGcReport> {
    prune_confirmed(repo_root, store, inventory, || true)
}

/// Prune at most `max_drops` stale branches, starting no drop after
/// `deadline`. Also returns whether stale branches remain for a later run.
pub fn prune_stale_branches_bounded(
    repo_root: &Path,
    store: &mut KuzuGraphStore,
    inventory: &GitKeepState,
    max_drops: usize,
    deadline: Instant,
) -> Result<(BranchGcReport, bool)> {
    let dropping = Cell::new(0usize);
    let deferred = Cell::new(false);
    let report = prune_confirmed(repo_root, store, inventory, || {
        if dropping.get() >= max_drops || Instant::now() >= deadline {
            deferred.set(true);
            return false;
        }
        dropping.set(dropping.get() + 1);
        true
    })?;
    Ok((report, deferred.get()))
}

fn prune_confirmed(
    repo_root: &Path,
    store: &mut KuzuGraphStore,
    inventory: &GitKeepState,
    may_drop: impl Fn() -> bool,
) -> Result<BranchGcReport> {
    let unreadable = RefCell::new(None);
    let report = store.prune_branches(&|entry| {
        if inventory.should_keep(entry) || unreadable.borrow().is_some() {
            return true;
        }
        match CurrentRefs::read(repo_root) {
            Ok(now) => now.should_keep(entry) || !may_drop(),
            Err(error) => {
                unreadable.replace(Some(error));
                true
            }
        }
    })?;
    match unreadable.into_inner() {
        Some(error) => Err(error.context("could not recheck Git before dropping a branch")),
        None => Ok(report),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::test_support::{commit_file, git, TempRepo};

    const SHA: &str = "0123456789abcdef0123456789abcdef01234567";

    fn out(code: i32, stdout: &[u8], stderr: &str) -> GitOutput {
        GitOutput {
            code: Some(code),
            stdout: stdout.to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    fn legacy_reject() -> GitOutput {
        out(
            129,
            b"",
            "error: unknown switch `z'\nusage: git worktree list",
        )
    }

    fn entry(name: &str, kind: BranchKind, wt: Option<&str>) -> BranchEntry {
        BranchEntry {
            name: name.to_owned(),
            key: name.to_owned(),
            kind,
            worktree_id: wt.map(ToOwned::to_owned),
            last_indexed_at: 0,
        }
    }

    fn no_legacy() -> Result<GitOutput> {
        panic!("legacy listing must not run")
    }

    #[cfg(unix)]
    #[test]
    fn stalled_git_times_out_even_if_a_helper_holds_its_pipes() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("tempdir");
        let git = dir.path().join("git");
        fs::write(&git, "#!/bin/sh\nsleep 20\n").expect("script");
        fs::set_permissions(&git, fs::Permissions::from_mode(0o755)).expect("mode");
        let start = Instant::now();
        let error =
            GitKeepState::load_with(git.as_os_str(), dir.path(), Duration::from_millis(200))
                .err()
                .expect("must time out");
        assert!(start.elapsed() < Duration::from_secs(10));
        let io = error.root_cause().downcast_ref::<io::Error>();
        assert_eq!(io.map(io::Error::kind), Some(io::ErrorKind::TimedOut));
    }

    #[test]
    fn legacy_git_preserves_every_detached_snapshot() {
        let legacy = format!("worktree /r\nHEAD {SHA}\ndetached\n\n");
        let state = GitKeepState::from_inventory(
            HashSet::from(["main".to_owned()]),
            &legacy_reject(),
            || Ok(out(0, legacy.as_bytes(), "")),
        )
        .expect("legacy inventory");
        assert!(state.preserve_detached);
        assert!(state.should_keep(&entry("detached_aa_ffff", BranchKind::Detached, Some("aa"))));
        assert!(state.should_keep(&entry("main", BranchKind::Branch, None)));
        assert!(!state.should_keep(&entry("gone", BranchKind::Branch, None)));
    }

    #[test]
    fn every_short_form_of_a_live_branch_is_kept() {
        let state = GitKeepState::from_inventory(
            HashSet::from(["main".to_owned()]),
            &out(0, b"worktree /r\0branch refs/heads/main\0\0", ""),
            no_legacy,
        )
        .expect("inventory");
        for name in ["main", "heads/main", "refs/heads/main"] {
            assert!(
                state.should_keep(&entry(name, BranchKind::Branch, None)),
                "{name}"
            );
        }
        for name in ["gone", "heads/gone", "refs/heads/gone", "tags/main"] {
            assert!(
                !state.should_keep(&entry(name, BranchKind::Branch, None)),
                "{name}"
            );
        }
    }

    // On case-insensitive filesystems HEAD can spell a branch differently from
    // the ref listing, and indexing follows HEAD.
    #[test]
    fn branch_checked_out_under_another_spelling_is_kept() {
        let modern = format!("worktree /r\0HEAD {SHA}\0branch refs/heads/Main\0\0");
        let legacy = format!("worktree /r\nHEAD {SHA}\nbranch refs/heads/Main\n\n");
        let branches = HashSet::from(["main".to_owned()]);
        let states = [
            GitKeepState::from_inventory(
                branches.clone(),
                &out(0, modern.as_bytes(), ""),
                no_legacy,
            ),
            GitKeepState::from_inventory(branches, &legacy_reject(), || {
                Ok(out(0, legacy.as_bytes(), ""))
            }),
        ];
        for state in states {
            let state = state.expect("inventory");
            assert!(state.should_keep(&entry("Main", BranchKind::Branch, None)));
            assert!(state.should_keep(&entry("heads/Main", BranchKind::Branch, None)));
        }
    }

    #[test]
    fn entry_sharing_storage_with_a_live_branch_is_kept() {
        let state = GitKeepState::from_inventory(
            HashSet::from(["foo".to_owned(), "feat/x".to_owned(), "\u{3c3}a".to_owned()]),
            &out(0, b"worktree /r\0branch refs/heads/foo\0\0", ""),
            no_legacy,
        )
        .expect("inventory");
        let keeps = |name: &str, kind| {
            state.should_keep(&BranchEntry {
                key: branch::sanitize(name),
                ..entry(name, kind, None)
            })
        };
        // Final, medial and capital sigma all fold together.
        for name in ["Foo", "FOO", "\u{3a3}A", "\u{3c2}a"] {
            assert!(keeps(name, BranchKind::Branch), "{name}");
        }
        // Snapshot keys are lowercase hex, so this shares one's storage.
        assert!(keeps("DEADBEEF", BranchKind::Branch));
        // A digest of the exact name separates these keys.
        for name in ["Feat/x", "fool", "gone"] {
            assert!(!keeps(name, BranchKind::Branch), "{name}");
        }
    }

    #[test]
    fn legacy_git_with_unusable_inventory_aborts() {
        for legacy in [
            out(0, b"", ""),
            out(1, b"worktree /r\n", ""),
            out(0, b"garbage", ""),
        ] {
            let err =
                GitKeepState::from_inventory(HashSet::new(), &legacy_reject(), move || Ok(legacy));
            assert!(err.is_err());
        }
        let spawn_err = GitKeepState::from_inventory(HashSet::new(), &legacy_reject(), || {
            anyhow::bail!("spawn failed")
        });
        assert!(spawn_err.is_err());
    }

    #[test]
    fn other_129_failures_do_not_take_legacy_path() {
        let other = out(129, b"", "usage: git worktree list");
        assert!(GitKeepState::from_inventory(HashSet::new(), &other, no_legacy).is_err());
    }

    #[test]
    fn malformed_inventory_aborts() {
        let cases: Vec<GitOutput> = vec![
            out(128, b"", "fatal: not a git repository"),
            out(0, b"", ""),
            out(0, b"bogus\0\0", ""),
            out(0, b"worktree /r\0HEAD \xff\xfe\0detached\0\0", ""),
        ];
        for case in &cases {
            assert!(GitKeepState::from_inventory(HashSet::new(), case, no_legacy).is_err());
        }
    }

    #[test]
    fn incomplete_detached_record_aborts() {
        let missing_head = b"worktree /r\0branch refs/heads/main\0\0worktree /d\0detached\0\0";
        let missing_path = format!("worktree /r\0\0HEAD {SHA}\0detached\0\0");
        for case in [&missing_head[..], missing_path.as_bytes()] {
            let err = GitKeepState::from_inventory(HashSet::new(), &out(0, case, ""), no_legacy)
                .err()
                .expect("incomplete record must abort");
            assert!(err
                .to_string()
                .contains("incomplete detached worktree record"));
        }
    }

    #[test]
    fn complete_inventory_keeps_only_live_detached_heads() {
        let inv = format!("worktree /r\0HEAD {SHA}\0branch refs/heads/main\0\0worktree /d\0HEAD {SHA}\0detached\0\0");
        let state =
            GitKeepState::from_inventory(HashSet::new(), &out(0, inv.as_bytes(), ""), no_legacy)
                .expect("inventory");
        let wt = branch::worktree_id(Path::new("/d"));
        let live = format!("detached_{wt}_{}", &SHA[..8]);
        assert!(state.should_keep(&entry(&live, BranchKind::Detached, Some(&wt))));
        let stale = format!("detached_{wt}_deadbeef");
        assert!(!state.should_keep(&entry(&stale, BranchKind::Detached, Some(&wt))));
    }

    #[test]
    fn recheck_skips_unrelated_worktree_entries_and_reads_valid_worktrees() {
        let repo = TempRepo::init();
        commit_file(repo.path(), "fixture.rs", "fn target() {}\n", "base");
        let wt_dir = tempfile::tempdir().expect("tempdir");
        let wt_path = wt_dir.path().join("wt");
        let wt_str = wt_path.to_str().expect("utf-8 path");
        git(repo.path(), &["worktree", "add", "--detach", wt_str]);
        git(&wt_path, &["symbolic-ref", "HEAD", "refs/heads/unborn-wt"]);

        let worktrees = repo.path().join(".git/worktrees");
        fs::write(worktrees.join(".DS_Store"), b"finder metadata").expect("stray file");
        fs::create_dir_all(worktrees.join("stray-dir")).expect("stray dir");
        fs::write(worktrees.join("stray-dir/notes.txt"), b"unrelated").expect("stray note");

        let refs = CurrentRefs::read(repo.path()).expect("stray entries must be skipped");
        assert!(refs.should_keep(&entry("main", BranchKind::Branch, None)));
        assert!(refs.should_keep(&entry("unborn-wt", BranchKind::Branch, None)));
        assert!(!refs.should_keep(&entry("expired", BranchKind::Branch, None)));
    }

    #[test]
    fn recheck_fails_closed_for_malformed_genuine_worktree_registrations() {
        let repo = TempRepo::init();
        let sha = commit_file(repo.path(), "fixture.rs", "fn target() {}\n", "base");
        let wt_dir = tempfile::tempdir().expect("tempdir");
        let wt_path = wt_dir.path().join("wt");
        let wt_str = wt_path.to_str().expect("utf-8 path");
        git(repo.path(), &["worktree", "add", "--detach", wt_str]);
        let admin_dir = PathBuf::from(git(&wt_path, &["rev-parse", "--absolute-git-dir"]));

        // Keep a stray file alongside the genuine registration throughout.
        let worktrees = repo.path().join(".git/worktrees");
        fs::write(worktrees.join(".DS_Store"), b"finder metadata").expect("stray file");
        assert!(CurrentRefs::read(repo.path()).is_ok());

        // Missing or unreadable/malformed HEAD on a registered worktree fails closed.
        let head = admin_dir.join("HEAD");
        fs::remove_file(&head).expect("remove HEAD");
        assert!(CurrentRefs::read(repo.path()).is_err());

        fs::write(&head, b"").expect("empty HEAD");
        assert!(CurrentRefs::read(repo.path()).is_err());

        fs::write(&head, b"not-a-valid-head\n").expect("corrupt HEAD");
        assert!(CurrentRefs::read(repo.path()).is_err());

        fs::write(&head, format!("{sha}\n")).expect("restore HEAD");
        assert!(CurrentRefs::read(repo.path()).is_ok());

        // Missing or malformed gitdir link on a genuine registration fails closed.
        let gitdir = admin_dir.join("gitdir");
        let orig_gitdir = fs::read(&gitdir).expect("read gitdir");
        fs::write(&gitdir, b"   \n").expect("empty gitdir");
        assert!(CurrentRefs::read(repo.path()).is_err());

        fs::remove_file(&gitdir).expect("remove gitdir");
        assert!(CurrentRefs::read(repo.path()).is_err());

        fs::create_dir(&gitdir).expect("dir gitdir");
        assert!(CurrentRefs::read(repo.path()).is_err());

        fs::remove_dir(&gitdir).expect("remove dir gitdir");
        fs::write(&gitdir, orig_gitdir).expect("restore gitdir");
        assert!(CurrentRefs::read(repo.path()).is_ok());

        #[cfg(unix)]
        {
            let dangling = worktrees.join("dangling");
            std::os::unix::fs::symlink(repo.path().join("missing-target"), &dangling)
                .expect("dangling symlink");
            assert!(CurrentRefs::read(repo.path()).is_err());
            fs::remove_file(&dangling).expect("remove dangling symlink");
            assert!(CurrentRefs::read(repo.path()).is_ok());
        }
    }
}
