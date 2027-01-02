use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Read, Seek, Write},
    os::unix::ffi::OsStrExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use directories::BaseDirs;
use gitcortex_core::{
    error::{GitCortexError, Result},
    graph::UnindexedFile,
};
use serde::{Deserialize, Serialize};

use crate::{lifecycle::LifecycleLock, swap};

/// Version of the repository storage identity scheme.
///
/// External checkpoint and cache consumers include this value in their cache
/// keys so an identity scheme change cleanly invalidates older checkpoints.
pub const IDENTITY_VERSION: u32 = 1;

// ── Branch key classification ────────────────────────────────────────────────

/// Classification of a branch/snapshot key stored inside a repository graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchKind {
    /// Normal symbolic branch ref (e.g. `main`, `feat/auth`).
    Branch,
    /// Worktree detached-HEAD snapshot key (short SHA or `detached_<wt>_<sha>`).
    Detached,
    /// Immutable commit-tree snapshot keyed by a full 40- or 64-char hex SHA.
    Commit,
}

fn is_lower_hex(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Extract the 8-hex-character worktree id from a `detached_<wt>_<sha>` key,
/// if present.
pub fn detached_worktree_id(name: &str) -> Option<String> {
    let rest = name.strip_prefix("detached_")?;
    let (wt, sha) = rest.split_once('_')?;
    if wt.len() == 8 && is_lower_hex(wt) && !sha.is_empty() && is_lower_hex(sha) {
        Some(wt.to_owned())
    } else {
        None
    }
}

/// Classify a graph key into [`BranchKind`]. This is the single authoritative
/// classifier used by branch registration and garbage collection.
///
/// - Full 40- or 64-char lowercase hex object ids → [`BranchKind::Commit`].
/// - `detached_<8hex>_<short_sha>` or pre-worktree short lowercase hex SHAs
///   (7..40 chars) → [`BranchKind::Detached`].
/// - Everything else → [`BranchKind::Branch`].
pub fn key_kind(name: &str) -> BranchKind {
    if (name.len() == 40 || name.len() == 64) && is_lower_hex(name) {
        return BranchKind::Commit;
    }
    if detached_worktree_id(name).is_some() {
        return BranchKind::Detached;
    }
    if (7..40).contains(&name.len()) && is_lower_hex(name) {
        return BranchKind::Detached;
    }
    BranchKind::Branch
}

static ATOMIC_TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Write `content` to `path` via a same-directory temporary file and atomic
/// rename so concurrent readers never observe a truncated or partial file.
pub fn write_atomic(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let seq = ATOMIC_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "meta".to_owned());
    let tmp = path.with_file_name(format!(".{file_name}.tmp.{}.{seq}", std::process::id()));
    if let Err(error) = fs::write(&tmp, content) {
        let _ = fs::remove_file(&tmp);
        return Err(GitCortexError::Io(error));
    }
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(GitCortexError::Io(error));
    }
    Ok(())
}

// ── Branch name sanitization ──────────────────────────────────────────────────

/// Sanitize a branch name so it can be used as a KuzuDB table name prefix.
///
/// Rules applied (in order):
/// - `/`  → `__`  (preserves branch hierarchy visibility)
/// - any remaining non-alphanumeric char → `_`
/// - leading digit → prefix with `b_` (table names can't start with a digit)
/// - transformed refs receive a short digest suffix to prevent collisions
///
/// Examples:
/// - `main`           → `main`
/// - `feat/auth`      → `feat__auth`
/// - `feat/auth-v2`   → `feat__auth_v2`
/// - `release/v1.0`   → `release__v1_0`
pub fn sanitize(branch: &str) -> String {
    let expanded = branch.replace('/', "__");
    let mut s: String = expanded
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();

    if s.starts_with(|c: char| c.is_ascii_digit()) {
        s.insert_str(0, "b_");
    }
    if s != branch {
        let digest = blake3::hash(branch.as_bytes());
        s.push_str("__");
        s.push_str(&digest.to_hex()[..8]);
    }
    s
}

// ── Repository identity ───────────────────────────────────────────────────────

/// Derive a stable 16-hex-character ID from the repo's absolute path.
///
/// BLAKE3 is deliberately specified here instead of `DefaultHasher`, whose
/// algorithm is an implementation detail and may change between Rust releases.
pub fn repo_id(repo_root: &Path) -> String {
    let digest = blake3::hash(repo_root.to_string_lossy().as_bytes());
    digest.to_hex()[..16].to_owned()
}

/// Derive a stable 8-hex-character worktree identifier from a canonicalized
/// worktree root path.
pub fn worktree_id(repo_root: &Path) -> String {
    let canonical = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let digest = blake3::hash(canonical.to_string_lossy().as_bytes());
    digest.to_hex()[..8].to_owned()
}

pub(crate) fn legacy_repo_id(repo_root: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    repo_root.to_string_lossy().hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Resolve the ID used on disk, retaining access to stores created before the
/// stable BLAKE3 ID was introduced. New repositories always use [`repo_id`].
pub fn storage_repo_id(repo_root: &Path) -> String {
    let stable = repo_id(repo_root);
    if data_dir(&stable).exists() {
        return stable;
    }

    let legacy = legacy_repo_id(repo_root);
    if data_dir(&legacy).exists() {
        legacy
    } else {
        stable
    }
}

/// Resolve the Git common directory for `repo_root` using filesystem inspection
/// (without `git2` or spawning a subprocess).
///
/// - Normal checkout: `<root>/.git` directory.
/// - Linked worktree / submodule: `<root>/.git` file pointing to `gitdir:`,
///   following `<gitdir>/commondir` when present.
/// - Bare repo or non-git directory: falls back to canonicalized `repo_root`.
pub fn resolve_git_common_dir(repo_root: &Path) -> PathBuf {
    let canonical_root = fs::canonicalize(repo_root).unwrap_or_else(|_| repo_root.to_path_buf());
    let dot_git = canonical_root.join(".git");
    if dot_git.is_dir() {
        return fs::canonicalize(&dot_git).unwrap_or(dot_git);
    }
    if dot_git.is_file() {
        if let Ok(contents) = fs::read_to_string(&dot_git) {
            if let Some(raw_gitdir) = contents
                .lines()
                .find_map(|line| line.trim().strip_prefix("gitdir:"))
            {
                let gitdir_rel = PathBuf::from(raw_gitdir.trim());
                let gitdir = if gitdir_rel.is_absolute() {
                    gitdir_rel
                } else {
                    canonical_root.join(gitdir_rel)
                };
                let canonical_gitdir = fs::canonicalize(&gitdir).unwrap_or(gitdir);
                let commondir_file = canonical_gitdir.join("commondir");
                if let Ok(common_raw) = fs::read_to_string(&commondir_file) {
                    let common_trimmed = common_raw.trim();
                    if !common_trimmed.is_empty() {
                        let common_rel = PathBuf::from(common_trimmed);
                        let common = if common_rel.is_absolute() {
                            common_rel
                        } else {
                            canonical_gitdir.join(common_rel)
                        };
                        return fs::canonicalize(&common).unwrap_or(common);
                    }
                }
                return canonical_gitdir;
            }
        }
    }
    canonical_root
}

/// Version 2 of the repository storage identity scheme (canonical Git common
/// directory plus per-worktree Git admin directory).
pub const IDENTITY_VERSION_V2: u32 = 2;

/// Verified canonical Git identity for an explicit worktree root (identity v2).
///
/// `common_repo_id` and `worktree_admin_id` are derived purely from the
/// canonical `git_common_dir` and `git_dir` paths respectively; neither is a
/// generation token, so deleting and recreating a repository or worktree at the
/// same canonical paths reuses the same identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeIdentityV2 {
    pub worktree_root: PathBuf,
    pub git_common_dir: PathBuf,
    pub git_dir: PathBuf,
    pub common_repo_id: String,
    /// Stable 8-hex-character identifier derived from canonical `git_dir`.
    /// Not a generation token: reused if the same canonical admin path is
    /// recreated.
    pub worktree_admin_id: String,
}

/// Variables that point git at another repository than its working directory.
pub const AMBIENT_GIT_DIR_ENV_VARS: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_COMMON_DIR",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_SUPER_PREFIX",
];

fn identity_err(msg: impl Into<String>) -> GitCortexError {
    GitCortexError::Store(msg.into())
}

fn resolve_git_pointer(base: &Path, raw: &str, label: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(['\n', '\r']) {
        return Err(identity_err(format!("invalid {label}")));
    }
    let path = PathBuf::from(trimmed);
    Ok(if path.is_absolute() {
        path
    } else {
        base.join(path)
    })
}

fn resolve_rev_parse_path(worktree_root: &Path, raw: &str, label: &str) -> Result<PathBuf> {
    if raw.is_empty() {
        return Err(identity_err(format!("empty {label}")));
    }
    let path = PathBuf::from(raw);
    let resolved = if path.is_absolute() {
        path
    } else {
        worktree_root.join(path)
    };
    fs::canonicalize(resolved).map_err(GitCortexError::Io)
}

fn is_valid_common_dir(dir: &Path) -> bool {
    dir.is_dir() && dir.join("HEAD").is_file() && dir.join("objects").is_dir()
}

const GIT_VERIFY_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_GIT_REV_PARSE_STDOUT_BYTES: usize = 64 * 1024;

fn git_rev_parse_timed_out() -> GitCortexError {
    GitCortexError::Io(io::Error::new(
        io::ErrorKind::TimedOut,
        "git rev-parse timed out",
    ))
}

fn read_bounded_pipe(
    pipe: impl Read + Send + 'static,
    max_bytes: usize,
) -> io::Result<mpsc::Receiver<io::Result<Vec<u8>>>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        let limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        let result = pipe.take(limit).read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(result);
    })?;
    Ok(receiver)
}

fn kill_and_reap(mut child: Child) {
    let _ = child.kill();
    // Reap off-thread so the caller never blocks on a stuck process after timeout.
    let _ = std::thread::Builder::new().spawn(move || {
        let _ = child.wait();
    });
}

fn wait_for_bounded_output(
    child: &mut Child,
    stdout_rx: &mpsc::Receiver<io::Result<Vec<u8>>>,
    deadline: Instant,
    max_stdout_bytes: usize,
) -> Result<(ExitStatus, Vec<u8>)> {
    let left = deadline.saturating_duration_since(Instant::now());
    let stdout = match stdout_rx.recv_timeout(left) {
        Ok(result) => result?,
        Err(mpsc::RecvTimeoutError::Timeout) => return Err(git_rev_parse_timed_out()),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err(identity_err("git rev-parse stdout reader disconnected"));
        }
    };
    if stdout.len() > max_stdout_bytes {
        return Err(identity_err("git rev-parse output exceeded size limit"));
    }
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, stdout));
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err(git_rev_parse_timed_out());
        };
        if remaining.is_zero() {
            return Err(git_rev_parse_timed_out());
        }
        std::thread::sleep(remaining.min(Duration::from_millis(5)));
    }
}

/// Spawn `cmd` with bounded stdout capture and a wall-clock timeout.
///
/// `timeout` bounds the child wait and stdout output-reading path after
/// spawning (process spawn itself is synchronous). On timeout or error, the
/// direct child is killed and reaped asynchronously, and the caller returns
/// without waiting for the pipe to drain; however, any delayed descendant that
/// inherited stdout can hold the background reader thread until it closes the
/// pipe.
fn run_bounded_command(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Result<(ExitStatus, Vec<u8>)> {
    let deadline = Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| identity_err("invalid git rev-parse timeout"))?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let Some(stdout_pipe) = child.stdout.take() else {
        kill_and_reap(child);
        return Err(identity_err("failed to capture git rev-parse stdout"));
    };
    let stdout_rx = match read_bounded_pipe(stdout_pipe, max_stdout_bytes) {
        Ok(rx) => rx,
        Err(err) => {
            kill_and_reap(child);
            return Err(GitCortexError::Io(err));
        }
    };
    let result = wait_for_bounded_output(&mut child, &stdout_rx, deadline, max_stdout_bytes);
    if result.is_err() {
        kill_and_reap(child);
    }
    result
}

fn verify_git_worktree(
    worktree_root: &Path,
    expected_git_dir: &Path,
    expected_common_dir: &Path,
) -> Result<()> {
    let mut cmd = Command::new("git");
    for var in AMBIENT_GIT_DIR_ENV_VARS {
        cmd.env_remove(var);
    }
    cmd.arg("-C").arg(worktree_root).args([
        "rev-parse",
        "--is-inside-work-tree",
        "--is-bare-repository",
        "--show-toplevel",
        "--absolute-git-dir",
        "--git-common-dir",
    ]);
    let (status, raw_stdout) =
        run_bounded_command(&mut cmd, GIT_VERIFY_TIMEOUT, MAX_GIT_REV_PARSE_STDOUT_BYTES)?;
    if !status.success() {
        return Err(identity_err("git worktree verification failed"));
    }
    let stdout =
        String::from_utf8(raw_stdout).map_err(|_| identity_err("non-utf8 git rev-parse output"))?;
    let mut lines = stdout.lines();
    let is_inside = lines
        .next()
        .ok_or_else(|| identity_err("incomplete git rev-parse output"))?;
    let is_bare = lines
        .next()
        .ok_or_else(|| identity_err("incomplete git rev-parse output"))?;
    let toplevel_raw = lines
        .next()
        .ok_or_else(|| identity_err("incomplete git rev-parse output"))?;
    let git_dir_raw = lines
        .next()
        .ok_or_else(|| identity_err("incomplete git rev-parse output"))?;
    let common_dir_raw = lines
        .next()
        .ok_or_else(|| identity_err("incomplete git rev-parse output"))?;
    if lines.next().is_some() {
        return Err(identity_err("unexpected extra git rev-parse output"));
    }

    if is_inside != "true" || is_bare != "false" {
        return Err(identity_err("path is not a non-bare Git worktree"));
    }
    if resolve_rev_parse_path(worktree_root, toplevel_raw, "git toplevel")?.as_path()
        != worktree_root
    {
        return Err(identity_err("git toplevel does not match worktree root"));
    }
    if resolve_rev_parse_path(worktree_root, git_dir_raw, "git dir")?.as_path() != expected_git_dir
    {
        return Err(identity_err("git dir does not match verified metadata"));
    }
    if resolve_rev_parse_path(worktree_root, common_dir_raw, "git common dir")?.as_path()
        != expected_common_dir
    {
        return Err(identity_err(
            "git common dir does not match verified metadata",
        ));
    }
    Ok(())
}

/// Resolve and verify the canonical v2 identity for an explicit Git worktree
/// root. Fails closed on missing, non-worktree, bare, or mismatched Git
/// metadata.
///
/// Admin path identity (`worktree_admin_id`, as well as `common_repo_id`) is
/// derived from canonical paths rather than a generation token, so deleting and
/// recreating a repository or worktree at the same canonical paths reuses the
/// same identity.
pub fn resolve_worktree_identity_v2(repo_root: &Path) -> Result<WorktreeIdentityV2> {
    let worktree_root = fs::canonicalize(repo_root)?;
    if !worktree_root.is_dir() {
        return Err(identity_err("worktree root is not a directory"));
    }

    let dot_git = worktree_root.join(".git");
    let dot_git_type = fs::symlink_metadata(&dot_git)?.file_type();
    let (git_common_dir, git_dir) = if dot_git_type.is_dir() {
        let git_dir = fs::canonicalize(&dot_git)?;
        if !is_valid_common_dir(&git_dir) || git_dir.join("commondir").exists() {
            return Err(identity_err("unverified main .git directory"));
        }
        (git_dir.clone(), git_dir)
    } else if dot_git_type.is_file() {
        let raw_dot_git = fs::read_to_string(&dot_git)?;
        let raw_gitdir = raw_dot_git
            .trim()
            .strip_prefix("gitdir:")
            .ok_or_else(|| identity_err("invalid .git pointer file"))?;
        let git_dir = fs::canonicalize(resolve_git_pointer(&worktree_root, raw_gitdir, "gitdir")?)?;
        if !git_dir.is_dir() || !git_dir.join("HEAD").is_file() {
            return Err(identity_err("unverified worktree admin directory"));
        }
        let raw_common = fs::read_to_string(git_dir.join("commondir"))?;
        let git_common_dir =
            fs::canonicalize(resolve_git_pointer(&git_dir, &raw_common, "commondir")?)?;
        if !is_valid_common_dir(&git_common_dir) {
            return Err(identity_err("unverified Git common directory"));
        }
        let worktrees_dir = fs::canonicalize(git_common_dir.join("worktrees"))?;
        if git_dir.parent() != Some(worktrees_dir.as_path()) {
            return Err(identity_err(
                "worktree admin dir not registered under common dir",
            ));
        }
        let raw_back = fs::read_to_string(git_dir.join("gitdir"))?;
        let back_dot_git = resolve_git_pointer(&git_dir, &raw_back, "worktree gitdir")?;
        let back_root = back_dot_git
            .parent()
            .filter(|_| back_dot_git.file_name() == Some(OsStr::new(".git")))
            .ok_or_else(|| identity_err("invalid worktree gitdir backlink"))?;
        if fs::canonicalize(back_root)? != worktree_root {
            return Err(identity_err("worktree root does not match admin gitdir"));
        }
        (git_common_dir, git_dir)
    } else {
        return Err(identity_err("unsupported .git entry"));
    };

    verify_git_worktree(&worktree_root, &git_dir, &git_common_dir)?;

    let common_repo_id = repo_id(&git_common_dir);
    let worktree_admin_id =
        blake3::hash(git_dir.to_string_lossy().as_bytes()).to_hex()[..8].to_owned();
    Ok(WorktreeIdentityV2 {
        worktree_root,
        git_common_dir,
        git_dir,
        common_repo_id,
        worktree_admin_id,
    })
}

// ── Platform data and cache paths ─────────────────────────────────────────────

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .or_else(|| BaseDirs::new().map(|dirs| dirs.home_dir().to_owned()))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Machine-local durable data root.
///
/// `GCX_STORE_PATH` is the explicit application override. Otherwise the native
/// platform data directory is used (`$XDG_DATA_HOME` on Linux and
/// `~/Library/Application Support` on macOS). Existing macOS installations in
/// `~/.local/share/gitcortex` continue using that location until moved.
pub fn data_root() -> PathBuf {
    if let Some(path) = std::env::var_os("GCX_STORE_PATH") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(path).join("gitcortex");
    }

    let native = BaseDirs::new()
        .map(|dirs| dirs.data_local_dir().join("gitcortex"))
        .unwrap_or_else(|| home_dir().join(".local/share/gitcortex"));
    let legacy = home_dir().join(".local/share/gitcortex");
    if cfg!(target_os = "macos") && legacy.exists() && !native.exists() {
        legacy
    } else {
        native
    }
}

/// Root data directory for a repository.
pub fn data_dir(repo_id: &str) -> PathBuf {
    data_root().join(repo_id)
}

/// Create the folder of a new store. A missing store under the old ID was pruned
/// and may have been replaced: creating it again would give the repository two.
fn create_data_dir(repo_root: &Path, id: &str) -> Result<()> {
    if id == repo_id(repo_root) {
        fs::create_dir_all(data_dir(id))?;
    }
    Ok(())
}

/// Make sure that the folder of this repository's store exists, for files that
/// are written before the store is locked.
pub fn ensure_data_dir(repo_root: &Path) -> Result<()> {
    create_data_dir(repo_root, &storage_repo_id(repo_root))
}

/// How often to reopen a lock file that is deleted while it is being locked.
const LOCK_ATTEMPTS: usize = 5;

#[cfg(test)]
thread_local! {
    static AFTER_LOCK_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs after an opener chose a store and before it locks anything.
    pub(crate) static AFTER_RESOLVE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
    /// Runs once the lifecycle lock is held, before the store is locked.
    pub(crate) static BEFORE_LOCK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(unix)]
fn is_file_at(file: &File, path: &Path) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    let held = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(found) => Ok((held.dev(), held.ino()) == (found.dev(), found.ino())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

/// An open file cannot be deleted here.
#[cfg(not(unix))]
fn is_file_at(_file: &File, _path: &Path) -> Result<bool> {
    Ok(true)
}

/// Delete a store while holding its lock. The lock file goes last, so that a
/// process waiting to recreate the store never has its own files deleted.
pub(crate) fn remove_store_dir(dir: &Path) -> Result<()> {
    remove_entries_except_lock(dir)?;
    match fs::remove_file(dir.join("serve.lock")) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    match fs::remove_dir(dir) {
        Err(error)
            if !matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
            ) =>
        {
            Err(error.into())
        }
        _ => Ok(()),
    }
}

/// Cross-process ownership guard for operations that may open or mutate one
/// repository's embedded graph. The operating system releases it on crashes.
pub struct RepositoryLock {
    // Dropped in this order, the reverse of locking.
    file: File,
    lifecycle: Option<LifecycleLock>,
    repo_id: String,
}

impl RepositoryLock {
    /// Try to claim repository ownership without waiting. Use [`Self::repo_id`]
    /// for the store that was claimed.
    pub fn try_acquire(repo_root: &Path) -> Result<Option<Self>> {
        for _ in 0..LOCK_ATTEMPTS {
            let repo_id = storage_repo_id(repo_root);
            #[cfg(test)]
            if let Some(hook) = AFTER_RESOLVE.with(std::cell::RefCell::take) {
                hook();
            }
            let Some(lifecycle) = LifecycleLock::try_shared(&data_root(), &repo_id)? else {
                return Ok(None);
            };
            // Another store takes over when this one is removed.
            if storage_repo_id(repo_root) != repo_id {
                continue;
            }
            #[cfg(test)]
            if let Some(hook) = BEFORE_LOCK.with(std::cell::RefCell::take) {
                hook();
            }
            let dir = data_dir(&repo_id);
            create_data_dir(repo_root, &repo_id)?;
            let Some(attempt) = Self::try_acquire_in(&dir)? else {
                continue;
            };
            // gcx before 0.8.3 removes stores without the lifecycle lock.
            if attempt.is_some() && storage_repo_id(repo_root) != repo_id {
                continue;
            }
            return Ok(attempt.map(|lock| Self {
                lifecycle: Some(lifecycle),
                ..lock
            }));
        }
        Ok(None)
    }

    /// Claim a store in order to remove it. Fails while anyone is opening it.
    pub(crate) fn try_acquire_for_removal(dir: &Path) -> Result<Option<Self>> {
        let (Some(root), Some(name)) = (dir.parent(), dir.file_name()) else {
            return Ok(None);
        };
        let Some(lifecycle) = LifecycleLock::try_exclusive(root, &name.to_string_lossy())? else {
            return Ok(None);
        };
        let lock = crate::usage::try_lock_store_dir(dir)?;
        Ok(lock.map(|lock| Self {
            lifecycle: Some(lifecycle),
            ..lock
        }))
    }

    /// Let new openers in once the store is out of their way.
    pub(crate) fn release_lifecycle(&mut self) {
        self.lifecycle = None;
    }

    /// The store that this lock covers. Resolving the name again can give another
    /// store, which this lock does not protect.
    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// `None` if the lock file was deleted before it could be locked. Holding it
    /// would not exclude the owner of its replacement.
    pub(crate) fn try_acquire_in(dir: &Path) -> Result<Option<Option<Self>>> {
        let path = dir.join("serve.lock");
        let opened = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path);
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        #[cfg(test)]
        if let Some(hook) = AFTER_LOCK_OPEN.with(std::cell::RefCell::take) {
            hook();
        }
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) if !is_file_at(&file, &path)? => Ok(None),
            Ok(()) => Ok(Some(Some(Self {
                file,
                lifecycle: None,
                repo_id: dir
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default(),
            }))),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => Ok(Some(None)),
            Err(error) => Err(GitCortexError::Io(error)),
        }
    }

    /// Read the diagnostic owner text left by the current or previous owner.
    pub fn owner(&mut self) -> String {
        let mut owner = String::new();
        if self.file.rewind().is_ok() {
            let _ = self.file.read_to_string(&mut owner);
        }
        owner.trim().to_owned()
    }

    /// Replace diagnostic owner text after ownership has been acquired.
    pub fn set_owner(&mut self, owner: &str) -> Result<()> {
        self.file.set_len(0)?;
        self.file.rewind()?;
        write!(self.file, "{owner}")?;
        self.file.sync_data()?;
        Ok(())
    }
}

pub fn repository_lock_owner(repo_root: &Path) -> String {
    let repo_id = storage_repo_id(repo_root);
    fs::read_to_string(data_dir(&repo_id).join("serve.lock"))
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// Machine-local cache root. Downloadable model weights are cache data, not
/// durable application state.
pub fn cache_root() -> PathBuf {
    if let Some(path) = std::env::var_os("GCX_CACHE_PATH") {
        return PathBuf::from(path);
    }
    if let Some(path) = std::env::var_os("XDG_CACHE_HOME") {
        return PathBuf::from(path).join("gitcortex");
    }
    BaseDirs::new()
        .map(|dirs| dirs.cache_dir().join("gitcortex"))
        .unwrap_or_else(|| home_dir().join(".cache/gitcortex"))
}

/// Shared model cache directory. On first use, migrate the legacy model cache
/// out of the durable data directory when a same-filesystem rename is possible.
pub fn models_dir() -> PathBuf {
    let target = cache_root().join("models");
    let legacy = data_root().join("models");
    if !target.exists() && legacy.exists() {
        if let Some(parent) = target.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if fs::rename(&legacy, &target).is_err() {
            return legacy;
        }
    }
    target
}

/// Path to the single KuzuDB file for a repo (all branches, namespaced by table prefix).
pub fn db_path(repo_id: &str) -> PathBuf {
    data_dir(repo_id).join("graph.kuzu")
}

/// KuzuDB payload files inside an explicit store directory (`graph.kuzu` and
/// its write-ahead log `graph.kuzu.wal`). Single source of truth shared by
/// data-dir inventory and compaction.
pub fn payload_files_in_dir(dir: &Path) -> [PathBuf; 2] {
    [dir.join("graph.kuzu"), dir.join("graph.kuzu.wal")]
}

/// KuzuDB payload files for `repo_id` (`graph.kuzu` and `graph.kuzu.wal`).
pub fn payload_files(repo_id: &str) -> [PathBuf; 2] {
    payload_files_in_dir(&data_dir(repo_id))
}

/// Staging directory inside a repository's data dir (`{data_dir}/compact-<ts>/`),
/// kept on the same filesystem so payload swaps are atomic renames.
pub fn staging_dir(repo_id: &str, ts: u64) -> PathBuf {
    data_dir(repo_id).join(format!("compact-{ts}"))
}

/// Backup paths inside `dir` used while moving the live payload aside during
/// compaction (`graph.kuzu.pre-compact-<ts>` and `.wal`).
pub fn pre_compact_payload_files_in_dir(dir: &Path, ts: u64) -> [PathBuf; 2] {
    [
        dir.join(format!("graph.kuzu.pre-compact-{ts}")),
        dir.join(format!("graph.kuzu.pre-compact-{ts}.wal")),
    ]
}

/// Backup paths for `repo_id` during compaction.
pub fn pre_compact_payload_files(repo_id: &str, ts: u64) -> [PathBuf; 2] {
    pre_compact_payload_files_in_dir(&data_dir(repo_id), ts)
}

/// Path to the last-indexed SHA file for a specific branch.
pub fn last_sha_path(repo_id: &str, branch: &str) -> PathBuf {
    data_dir(repo_id).join(format!("{}.sha", sanitize(branch)))
}

/// Path to the persisted schema version marker for a repo.
pub fn schema_version_path(repo_id: &str) -> PathBuf {
    data_dir(repo_id).join("schema_version")
}

/// Read the persisted schema version, returning 0 if not present.
pub fn read_schema_version(repo_id: &str) -> u32 {
    let path = schema_version_path(repo_id);
    std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// Write the schema version marker atomically.
pub fn write_schema_version(repo_id: &str, version: u32) -> Result<()> {
    let path = schema_version_path(repo_id);
    write_atomic(&path, version.to_string().as_bytes())
}

/// Path to the marker recording that the interactive `gcx init` editor
/// prompt has already run for this repository on this machine.
pub fn editor_prompt_marker_path(repo_id: &str) -> PathBuf {
    data_dir(repo_id).join("editor_prompted")
}

/// Whether the interactive editor prompt has already run for this repo.
/// Machine-local (not repo-committed): editor choice is a per-developer
/// preference, not a team-wide setting.
pub fn has_prompted_for_editor(repo_id: &str) -> bool {
    editor_prompt_marker_path(repo_id).exists()
}

/// Record that the interactive editor prompt has run, regardless of what
/// (if anything) the user picked, so `gcx init` never asks again — use
/// `gcx init --editor <name>` to add an assistant later.
pub fn mark_editor_prompted(repo_id: &str) -> Result<()> {
    let path = editor_prompt_marker_path(repo_id);
    write_atomic(&path, b"")
}

/// Whether a repository data directory contains anything other than its
/// reusable ownership lock file.
pub fn has_repo_data(repo_id: &str) -> Result<bool> {
    let entries = match fs::read_dir(data_dir(repo_id)) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(GitCortexError::Io(error)),
    };
    for entry in entries {
        if entry?.file_name() != "serve.lock" {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Wipe per-repository graph data while preserving the advisory ownership
/// lock inode. Keeping the lock file in place prevents a new daemon from
/// slipping through while an explicit clean or schema rebuild is in progress.
pub fn wipe_repo_data(repo_id: &str) -> Result<()> {
    remove_entries_except_lock(&data_dir(repo_id))
}

/// Index claims go before the WAL, and the WAL before its database. Killed in
/// between, the store is rebuilt instead of served without the WAL's rows.
fn remove_entries_except_lock(dir: &Path) -> Result<()> {
    if !dir.try_exists()? {
        return Ok(());
    }
    withdraw_index_claims(dir)?;
    let [db, wal] = payload_files_in_dir(dir);
    swap::remove_file(&wal)?;
    swap::remove_file(&db)?;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name() == "serve.lock" {
            continue;
        }
        if entry.file_type()?.is_dir() {
            swap::remove_dir(&entry.path())?;
        } else {
            swap::remove_file(&entry.path())?;
        }
    }
    Ok(())
}

/// Withdraw every branch's claim to hold its last indexed commit, by moving the
/// claim over the branch's rules marker. A commit SHA never equals a rules hash,
/// so the next index run replaces every file, and files deleted since the graph
/// was written do not keep their symbols. A move also works on a full disk.
pub(crate) fn withdraw_index_claims(dir: &Path) -> Result<()> {
    // Listed first: a move during the listing could hide another claim.
    let entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    for claim in entries.iter().map(fs::DirEntry::path) {
        if claim.extension().is_some_and(|ext| ext == "sha") {
            // gcx 0.8.1 reads an empty marker as "no ignore rules".
            swap::sync_file(&claim)?;
            swap::rename(&claim, &claim.with_extension("ignore"))?;
        }
    }
    Ok(())
}

// ── last_sha persistence ──────────────────────────────────────────────────────

pub fn read_last_sha(repo_id: &str, branch: &str) -> Result<Option<String>> {
    let path = last_sha_path(repo_id, branch);
    match fs::read_to_string(&path) {
        Ok(s) => Ok(Some(s.trim().to_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GitCortexError::Io(e)),
    }
}

pub fn write_last_sha(repo_id: &str, branch: &str, sha: &str) -> Result<()> {
    let path = last_sha_path(repo_id, branch);
    write_atomic(&path, sha.as_bytes())
}

/// Path to the extractor derivation version recorded for a specific branch.
pub fn derivation_version_path(repo_id: &str, branch: &str) -> PathBuf {
    data_dir(repo_id).join(format!("{}.derivation", sanitize(branch)))
}

/// Read the recorded derivation version. Absent or unreadable content is
/// `None`, which readiness treats as outdated.
pub fn read_derivation_version(repo_id: &str, branch: &str) -> Result<Option<u32>> {
    match fs::read_to_string(derivation_version_path(repo_id, branch)) {
        Ok(raw) => Ok(raw.trim().parse().ok()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GitCortexError::Io(e)),
    }
}

/// Atomically record the extractor derivation version for `branch`.
pub fn write_derivation_version(repo_id: &str, branch: &str, version: u32) -> Result<()> {
    let path = derivation_version_path(repo_id, branch);
    write_atomic(&path, version.to_string().as_bytes())?;
    write_rebuild_attempts(repo_id, branch, version, 0)
}

/// Automatic rebuilds of an outdated graph that may start without finishing
/// before gcx waits for [`REBUILD_ATTEMPTS_EXPIRE`].
pub const MAX_AUTOMATIC_REBUILDS: u32 = 3;
/// Attempts are forgotten this long after the last one. Some only ended because
/// the process was stopped, and the cause of a failure may be gone.
pub const REBUILD_ATTEMPTS_EXPIRE: Duration = Duration::from_secs(24 * 60 * 60);

/// Path to the record of unfinished rebuilds: the derivation version they were
/// for, and how many were started.
pub fn rebuild_attempts_path(repo_id: &str, branch: &str) -> PathBuf {
    data_dir(repo_id).join(format!("{}.rebuild", sanitize(branch)))
}

fn write_rebuild_attempts(repo_id: &str, branch: &str, version: u32, attempts: u32) -> Result<()> {
    let path = rebuild_attempts_path(repo_id, branch);
    if attempts == 0 {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(GitCortexError::Io(e)),
            _ => Ok(()),
        };
    }
    write_atomic(&path, format!("{version} {attempts}").as_bytes())
}

/// Recent unfinished rebuilds of `branch` to derivation `version`.
fn rebuild_attempts(repo_id: &str, branch: &str, version: u32) -> Result<u32> {
    let path = rebuild_attempts_path(repo_id, branch);
    let (raw, modified) = match fs::read_to_string(&path)
        .and_then(|raw| Ok((raw, fs::metadata(&path)?.modified()?)))
    {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(GitCortexError::Io(e)),
    };
    // A record from the future would otherwise never expire.
    let expired = modified
        .elapsed()
        .map_or(true, |age| age >= REBUILD_ATTEMPTS_EXPIRE);
    let attempts = raw
        .split_once(' ')
        .filter(|(target, _)| !expired && target.parse() == Ok(version))
        .and_then(|(_, attempts)| attempts.trim().parse().ok());
    Ok(attempts.unwrap_or(0))
}

/// Whether another automatic rebuild of `branch` to `version` may start.
pub fn may_rebuild(repo_id: &str, branch: &str, version: u32) -> Result<bool> {
    Ok(rebuild_attempts(repo_id, branch, version)? < MAX_AUTOMATIC_REBUILDS)
}

/// Count a rebuild before it starts, so that one that kills the process counts.
/// Recording the finished version clears the count.
pub fn claim_rebuild(repo_id: &str, branch: &str, version: u32) -> Result<bool> {
    let attempts = rebuild_attempts(repo_id, branch, version)?;
    if attempts >= MAX_AUTOMATIC_REBUILDS {
        return Ok(false);
    }
    write_rebuild_attempts(repo_id, branch, version, attempts + 1)?;
    Ok(true)
}

/// Uncount a rebuild that stopped for a reason other than a failure.
pub fn release_rebuild(repo_id: &str, branch: &str, version: u32) -> Result<()> {
    let attempts = rebuild_attempts(repo_id, branch, version)?;
    write_rebuild_attempts(repo_id, branch, version, attempts.saturating_sub(1))
}

/// Path to the list of sources that are missing from a branch's graph.
pub fn unindexed_files_path(repo_id: &str, branch: &str) -> PathBuf {
    data_dir(repo_id).join(format!("{}.unindexed", sanitize(branch)))
}

/// Read the sources missing from `branch`'s graph; no file means none.
pub fn read_unindexed_files(repo_id: &str, branch: &str) -> Result<Vec<UnindexedFile>> {
    let bytes = match fs::read(unindexed_files_path(repo_id, branch)) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(GitCortexError::Io(e)),
    };
    let damaged = || GitCortexError::Store("the list of unindexed files is damaged".to_owned());
    let mut fields = bytes
        .strip_suffix(b"\0")
        .ok_or_else(damaged)?
        .split(|b| *b == 0);
    let mut files = Vec::new();
    while let Some(path) = fields.next() {
        let reason = fields.next().ok_or_else(damaged)?;
        let retry = match fields.next() {
            Some(b"retry") => true,
            Some(b"") => false,
            _ => return Err(damaged()),
        };
        files.push(UnindexedFile {
            path: PathBuf::from(std::ffi::OsStr::from_bytes(path)),
            reason: String::from_utf8_lossy(reason).into_owned(),
            retry,
        });
    }
    Ok(files)
}

/// Atomically replace the list of sources missing from `branch`'s graph. NUL
/// separates the fields, because paths need not be UTF-8.
pub fn write_unindexed_files(repo_id: &str, branch: &str, files: &[UnindexedFile]) -> Result<()> {
    let path = unindexed_files_path(repo_id, branch);
    if files.is_empty() {
        return match fs::remove_file(&path) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(GitCortexError::Io(e)),
            _ => Ok(()),
        };
    }
    let mut bytes = Vec::new();
    for file in files {
        bytes.extend_from_slice(file.path.as_os_str().as_bytes());
        bytes.push(0);
        bytes.extend(file.reason.bytes().filter(|b| *b != 0));
        bytes.push(0);
        bytes.extend_from_slice(if file.retry { b"retry" } else { b"" });
        bytes.push(0);
    }
    write_atomic(&path, &bytes)
}

/// Path to the persisted `.gitcortex/ignore` rules hash for a specific branch.
pub fn indexed_ignore_path(repo_id: &str, branch: &str) -> PathBuf {
    data_dir(repo_id).join(format!("{}.ignore", sanitize(branch)))
}

/// Read the persisted `.gitcortex/ignore` blob hash under which `branch` was
/// last indexed:
/// - `Ok(None)`: no `.ignore` marker file exists (legacy store or direct SHA write).
/// - `Ok(Some(None))`: indexed with no `.gitcortex/ignore` file present.
/// - `Ok(Some(Some(oid)))`: indexed with `.gitcortex/ignore` matching `oid`. An
///   empty or withdrawn marker is returned as is and matches no rules.
pub fn read_indexed_ignore_hash(repo_id: &str, branch: &str) -> Result<Option<Option<String>>> {
    let path = indexed_ignore_path(repo_id, branch);
    match fs::read_to_string(&path) {
        Ok(raw) => {
            let trimmed = raw.trim();
            if trimmed == "none" {
                Ok(Some(None))
            } else {
                Ok(Some(Some(trimmed.to_owned())))
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(GitCortexError::Io(e)),
    }
}

/// Atomically persist the `.gitcortex/ignore` blob hash under which `branch`
/// was indexed (`None` when no `.gitcortex/ignore` file was present).
pub fn write_indexed_ignore_hash(repo_id: &str, branch: &str, hash: Option<&str>) -> Result<()> {
    let path = indexed_ignore_path(repo_id, branch);
    let value = hash.unwrap_or("none");
    write_atomic(&path, value.as_bytes())
}

/// Path to the interruption marker for the branch's physical Kuzu tables.
pub fn mutation_marker_path(repo_id: &str, branch: &str) -> PathBuf {
    // The Kuzu catalog compares table names case-insensitively.
    data_dir(repo_id).join(format!(
        "{}.mutating",
        sanitize(branch).to_ascii_lowercase()
    ))
}

pub fn interrupted_mutation_action(branch: &str) -> String {
    let recovery = if key_kind(branch) == BranchKind::Commit {
        format!("Run gcx index --commit {branch} to rebuild this snapshot.")
    } else {
        "gcx repairs it by itself, up to three times. If this message stays, run gcx init on the affected checkout.".to_owned()
    };
    format!("A graph mutation was interrupted. {recovery}")
}

pub(crate) fn interrupted_mutation_error(branch: &str) -> GitCortexError {
    GitCortexError::Store(format!(
        "index unavailable on branch '{branch}': {}",
        interrupted_mutation_action(branch)
    ))
}

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_MARKER_SYNC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn begin_graph_mutation(repo_id: &str, branch: &str, resume: bool) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create(resume)
        .create_new(!resume)
        .truncate(false)
        .open(mutation_marker_path(repo_id, branch))
        .map_err(|error| {
            if error.kind() == io::ErrorKind::AlreadyExists {
                interrupted_mutation_error(branch)
            } else {
                error.into()
            }
        })?;
    let synced = (|| -> Result<()> {
        #[cfg(test)]
        if FAIL_MARKER_SYNC.with(std::cell::Cell::get) {
            return Err(GitCortexError::Store("injected marker sync failure".into()));
        }
        file.sync_all()?;
        File::open(data_dir(repo_id))?.sync_all()?;
        Ok(())
    })();
    if synced.is_err() && !resume {
        let _ = fs::remove_file(mutation_marker_path(repo_id, branch));
    }
    synced
}

/// A repair that never finishes must not run again on every start.
pub const MAX_AUTOMATIC_REPAIRS: usize = 3;

/// The interruption marker holds one byte for each repair that was started.
pub(crate) fn claim_repair(repo_id: &str, branch: &str) -> Result<bool> {
    let path = mutation_marker_path(repo_id, branch);
    let started = match fs::symlink_metadata(&path) {
        Ok(marker) => marker.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if started >= MAX_AUTOMATIC_REPAIRS as u64 {
        return Err(interrupted_mutation_error(branch));
    }
    let mut file = OpenOptions::new().append(true).open(&path)?;
    file.write_all(b"r")?;
    file.sync_all()?;
    Ok(true)
}

pub(crate) fn finish_graph_mutation(repo_id: &str, branch: &str) -> Result<()> {
    fs::remove_file(mutation_marker_path(repo_id, branch))?;
    File::open(data_dir(repo_id))?.sync_all()?;
    Ok(())
}

/// Path to the monotonic mutation epoch file for a specific branch.
pub fn mutation_epoch_path(repo_id: &str, branch: &str) -> PathBuf {
    data_dir(repo_id).join(format!("{}.epoch", sanitize(branch)))
}

/// Read the monotonic mutation epoch for `branch`, returning `0` when absent.
pub fn read_mutation_epoch(repo_id: &str, branch: &str) -> Result<u64> {
    let path = mutation_epoch_path(repo_id, branch);
    match fs::read_to_string(&path) {
        Ok(s) => s.trim().parse::<u64>().map_err(|e| {
            GitCortexError::Store(format!("corrupt mutation epoch in {}: {e}", path.display()))
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(GitCortexError::Io(e)),
    }
}

/// Increment and persist the monotonic mutation epoch for `branch` atomically.
pub fn bump_mutation_epoch(repo_id: &str, branch: &str) -> Result<u64> {
    let next = read_mutation_epoch(repo_id, branch)?.saturating_add(1);
    let path = mutation_epoch_path(repo_id, branch);
    write_atomic(&path, next.to_string().as_bytes())?;
    Ok(next)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lock_on_a_deleted_store_excludes_nobody_and_is_not_granted() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("store");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("graph.kuzu"), b"db").unwrap();
        let pruned = dir.clone();
        AFTER_LOCK_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                let _prune = RepositoryLock::try_acquire_in(&pruned).unwrap().flatten();
                remove_store_dir(&pruned).unwrap();
                assert!(!pruned.exists());
            }));
        });
        // Usually `None`. It is `Some(None)` if another test forks while the hook
        // holds the lock, because the child keeps it until it runs its program.
        assert!(!matches!(
            RepositoryLock::try_acquire_in(&dir).unwrap(),
            Some(Some(_))
        ));

        fs::create_dir(&dir).unwrap();
        let held = RepositoryLock::try_acquire_in(&dir).unwrap().flatten();
        assert!(held.is_some());
        assert!(matches!(
            RepositoryLock::try_acquire_in(&dir).unwrap(),
            Some(None)
        ));
    }

    #[test]
    fn deleting_a_store_removes_its_lock_last_and_can_repeat() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("store");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("serve.lock"), b"").unwrap();
        fs::create_dir(dir.join("worktrees")).unwrap();
        remove_entries_except_lock(&dir).unwrap();
        assert!(dir.join("serve.lock").exists() && !dir.join("worktrees").exists());
        remove_store_dir(&dir).unwrap();
        remove_store_dir(&dir).unwrap();
        assert!(!dir.exists());
    }

    #[test]
    fn sanitize_plain() {
        assert_eq!(sanitize("main"), "main");
    }

    #[test]
    fn sanitize_slash_becomes_double_underscore() {
        assert!(sanitize("feat/auth").starts_with("feat__auth__"));
    }

    #[test]
    fn sanitize_dash_and_dot() {
        assert!(sanitize("release/v1.0-rc").starts_with("release__v1_0_rc__"));
    }

    #[test]
    fn sanitize_leading_digit() {
        assert!(sanitize("1-hotfix").starts_with("b_1_hotfix__"));
    }

    #[test]
    fn sanitized_storage_keys_do_not_collide() {
        assert_ne!(sanitize("feat/a-b"), sanitize("feat/a.b"));
    }

    #[test]
    fn repo_id_is_stable() {
        let path = Path::new("/home/user/myproject");
        assert_eq!(repo_id(path), "b6dd9f32aba035a6");
    }

    #[test]
    fn repo_id_differs_across_paths() {
        let a = repo_id(Path::new("/home/user/proj-a"));
        let b = repo_id(Path::new("/home/user/proj-b"));
        assert_ne!(a, b);
    }

    #[test]
    fn write_atomic_replaces_content_without_leaving_temp_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("main.sha");
        write_atomic(&target, b"1111111").expect("first write");
        assert_eq!(fs::read_to_string(&target).expect("read"), "1111111");
        write_atomic(&target, b"2222222").expect("second write");
        assert_eq!(fs::read_to_string(&target).expect("read"), "2222222");
        let entries: Vec<_> = fs::read_dir(dir.path())
            .expect("read_dir")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("main.sha")]);
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_runs_legitimate_short_command() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf 'true\\nfalse\\n'"]);
        let (status, stdout) = run_bounded_command(&mut cmd, Duration::from_secs(5), 64)
            .expect("short command should succeed");
        assert!(status.success());
        assert_eq!(stdout, b"true\nfalse\n");
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_times_out_stalled_helper() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec sleep 20"]);
        let start = Instant::now();
        let err = run_bounded_command(&mut cmd, Duration::from_millis(150), 64)
            .expect_err("stalled helper should time out");
        assert!(start.elapsed() < Duration::from_secs(5));
        match err {
            GitCortexError::Io(io_err) => assert_eq!(io_err.kind(), io::ErrorKind::TimedOut),
            other => panic!("expected TimedOut error, got: {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_times_out_when_stdout_closes_before_child_exits() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "exec 1>&-; exec sleep 20"]);
        let start = Instant::now();
        let err = run_bounded_command(&mut cmd, Duration::from_millis(150), 64)
            .expect_err("helper keeping alive after closing stdout should time out");
        assert!(start.elapsed() < Duration::from_secs(5));
        match err {
            GitCortexError::Io(io_err) => assert_eq!(io_err.kind(), io::ErrorKind::TimedOut),
            other => panic!("expected TimedOut error, got: {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_times_out_when_descendant_holds_stdout_open() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "sleep 3 & exit 0"]);
        let start = Instant::now();
        let err = run_bounded_command(&mut cmd, Duration::from_millis(150), 64)
            .expect_err("descendant holding stdout open should time out");
        assert!(start.elapsed() < Duration::from_secs(2));
        match err {
            GitCortexError::Io(io_err) => assert_eq!(io_err.kind(), io::ErrorKind::TimedOut),
            other => panic!("expected TimedOut error, got: {other}"),
        }
    }

    #[cfg(unix)]
    #[test]
    fn bounded_command_rejects_oversized_stdout() {
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", "printf '0123456789'"]);
        let err = run_bounded_command(&mut cmd, Duration::from_secs(5), 4)
            .expect_err("oversized stdout should fail");
        match err {
            GitCortexError::Store(msg) => assert!(msg.contains("exceeded size limit")),
            other => panic!("expected size limit error, got: {other}"),
        }
    }
}
