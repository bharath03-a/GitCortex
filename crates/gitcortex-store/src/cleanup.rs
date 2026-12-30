//! Automatic removal of stores whose checkout was deleted.
//!
//! A store is an index that gcx can build again, but doing so takes time, so every
//! doubt keeps it. All state is in `{data_root}/.lifecycle`.

use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

use gitcortex_core::error::Result;
use serde::{Deserialize, Serialize};

use crate::{
    branch::{self, RepositoryLock, IDENTITY_VERSION},
    evidence::{self, Checkout},
    lifecycle::{self, LIFECYCLE_DIR},
    machine,
    meta::{self, RepoMeta, META_FORMAT_VERSION},
    swap, usage,
};

const DAY: u64 = 86_400;
/// How long a store must be unused, and its checkout known to be missing.
pub const WAIT_SECS: u64 = 7 * DAY;
const INTERVAL_SECS: u64 = DAY;
/// The most that the time between two runs counts for the wait. A clock that
/// jumps cannot use it up.
const MAX_STEP_SECS: u64 = 3 * DAY;
const MAX_LOG_BYTES: u64 = 256 * 1024;

/// What the next run does with a store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fate {
    InUse,
    Kept(&'static str),
    /// Removed about this Unix time if it stays unused, its checkout stays missing
    /// and daily runs see that.
    Waiting(u64),
    Removable,
}

/// A store and what the next run does with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    pub store: String,
    pub checkout: PathBuf,
    pub bytes: u64,
    pub fate: Fate,
}

fn state_dir(root: &Path) -> PathBuf {
    root.join(LIFECYCLE_DIR)
}

/// Unreadable counts as off.
pub fn is_off(root: &Path) -> bool {
    swap::exists(&state_dir(root).join("off"))
}

/// Switch automatic removal on or off. Both start the wait of every store again.
pub fn set_off(root: &Path, off: bool) -> Result<()> {
    let switch = state_dir(root).join("off");
    if off {
        branch::write_atomic(&switch, b"")?;
    }
    swap::remove_dir(&lifecycle::missing_dir(root))?;
    if !off {
        swap::remove_file(&switch)?;
    }
    Ok(())
}

/// Why nothing below `root` is removed automatically even if switched on.
pub fn unavailable(root: &Path) -> Option<&'static str> {
    machine::cannot_judge(root)
}

// ── When to run ──────────────────────────────────────────────────────────────

fn last_run_path(root: &Path) -> PathBuf {
    state_dir(root).join("last_run")
}

/// When the next run is due. `None` before the first hook.
pub fn next_run(root: &Path) -> Option<u64> {
    last_run(root).map(|last| last.saturating_add(INTERVAL_SECS))
}

/// When the last run was claimed. The first claim only records the time.
fn last_run(root: &Path) -> Option<u64> {
    fs::read_to_string(last_run_path(root))
        .ok()?
        .trim()
        .parse()
        .ok()
}

fn try_run_lock(root: &Path) -> Result<Option<File>> {
    fs::create_dir_all(state_dir(root))?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(state_dir(root).join("run.lock"))?;
    match fs2::FileExt::try_lock_exclusive(&file) {
        Ok(()) => Ok(Some(file)),
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Claim today's run. At most one caller a day gets `true`, and nobody on the
/// first day, which leaves time to switch it off.
pub fn claim_run(root: &Path, now: u64) -> Result<bool> {
    let ran_today =
        |last: Option<u64>| last.is_some_and(|last| last <= now && now - last < INTERVAL_SECS);
    if ran_today(last_run(root)) || !root.is_dir() || is_off(root) || unavailable(root).is_some() {
        return Ok(false);
    }
    let Some(_lock) = try_run_lock(root)? else {
        return Ok(false);
    };
    let last = last_run(root);
    if ran_today(last) {
        return Ok(false);
    }
    branch::write_atomic(&last_run_path(root), format!("{now}\n").as_bytes())?;
    // A time in the future was written while the clock was wrong.
    Ok(last.is_some_and(|last| last <= now))
}

/// [`claim_run`] at the current time.
pub fn claim_run_now(root: &Path) -> Result<bool> {
    claim_run(root, meta::now_unix_secs())
}

// ── What to remove ───────────────────────────────────────────────────────────

/// How long runs have found a checkout missing, without a use of its store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Missing {
    secs: u64,
    last_seen: u64,
}

impl Missing {
    fn seen_again(previous: Option<Self>, now: u64) -> Self {
        let secs = previous
            .filter(|missing| missing.last_seen <= now)
            .map_or(0, |missing| {
                let step = (now - missing.last_seen).min(MAX_STEP_SECS);
                missing.secs.saturating_add(step)
            });
        Self {
            secs,
            last_seen: now,
        }
    }
}

fn read_missing(root: &Path, store: &str) -> Option<Missing> {
    let raw = fs::read_to_string(lifecycle::missing_path(root, store)).ok()?;
    let (secs, last_seen) = raw.trim().split_once(' ')?;
    Some(Missing {
        secs: secs.parse().ok()?,
        last_seen: last_seen.parse().ok()?,
    })
}

fn record_missing(root: &Path, store: &str, now: u64) -> Result<Missing> {
    let missing = Missing::seen_again(read_missing(root, store), now);
    branch::write_atomic(
        &lifecycle::missing_path(root, store),
        format!("{} {}\n", missing.secs, missing.last_seen).as_bytes(),
    )?;
    Ok(missing)
}

pub(crate) fn is_store_name(name: &str) -> bool {
    name.len() == 16 && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The stores that a run looks at, sorted by name.
fn store_names(root: &Path) -> Result<Vec<String>> {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries.collect::<io::Result<Vec<_>>>()?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut names: Vec<String> = entries
        .iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_store_name(name))
        .collect();
    names.sort();
    Ok(names)
}

/// Metadata of the store in `dir` if its checkout was deleted.
enum Finding {
    /// Without `repo.json`: which checkout it belongs to is unknown.
    Unrecorded,
    Exists,
    Kept(PathBuf, &'static str),
    Deleted(RepoMeta),
}

fn find_checkout(dir: &Path) -> Finding {
    let Ok(Some(meta)) = meta::read_repo_meta_in_dir(dir) else {
        return Finding::Unrecorded;
    };
    let name = dir.file_name().unwrap_or_default().to_string_lossy();
    let kept = |why| Finding::Kept(meta.worktree_root.clone(), why);
    match evidence::checkout(&meta) {
        Checkout::Exists => return Finding::Exists,
        Checkout::Unproven(doubt) => return kept(doubt.reason()),
        Checkout::Deleted => {}
    }
    if (meta.format, meta.identity_version) != (META_FORMAT_VERSION, IDENTITY_VERSION) {
        return kept("another version of gcx wrote it");
    }
    if name != branch::repo_id(&meta.worktree_root) {
        return kept("its name does not match its checkout");
    }
    if !usage::data_dir_inventory_in_dir(dir).is_ok_and(|files| !files.has_unknown()) {
        return kept("it holds files that gcx does not know");
    }
    Finding::Deleted(meta)
}

/// The latest sign of use. gcx before 0.8 does not write `last_opened_at`, but
/// writes its owner to `serve.lock` at every open.
fn last_used(dir: &Path, meta: &RepoMeta) -> io::Result<u64> {
    let mut latest = meta.last_opened_at.max(meta.created_at);
    for entry in fs::read_dir(dir)? {
        let modified = entry?.metadata()?.modified()?;
        let secs = modified
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| age.as_secs().saturating_add(1));
        latest = latest.max(secs);
    }
    Ok(latest)
}

fn fate(dir: &Path, meta: &RepoMeta, missing: Missing, now: u64) -> Fate {
    let Ok(used) = last_used(dir, meta) else {
        return Fate::Kept("its files cannot be read");
    };
    let unused_enough = used.saturating_add(WAIT_SECS);
    let missing_enough = now.saturating_add(WAIT_SECS.saturating_sub(missing.secs));
    let ready = unused_enough.max(missing_enough);
    if ready <= now {
        Fate::Removable
    } else {
        Fate::Waiting(ready)
    }
}

/// What the next run does with each store whose checkout cannot be found. Changes
/// nothing.
pub fn preview(root: &Path, now: u64) -> Result<Vec<Preview>> {
    let mut found = Vec::new();
    for store in store_names(root)? {
        let dir = root.join(&store);
        let (checkout, fate) = match find_checkout(&dir) {
            Finding::Unrecorded | Finding::Exists => continue,
            Finding::Kept(checkout, why) => (checkout, Fate::Kept(why)),
            Finding::Deleted(meta) => {
                let missing = Missing::seen_again(read_missing(root, &store), now);
                let fate = if branch::is_store_locked(&dir) {
                    Fate::InUse
                } else {
                    fate(&dir, &meta, missing, now)
                };
                (meta.worktree_root, fate)
            }
        };
        found.push(Preview {
            bytes: usage::dir_size_bytes(&dir),
            store,
            checkout,
            fate,
        });
    }
    Ok(found)
}

/// [`preview`] at the current time.
pub fn preview_now(root: &Path) -> Result<Vec<Preview>> {
    preview(root, meta::now_unix_secs())
}

// ── Log ──────────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Removing,
    Removed,
    /// What a killed run or prune had moved aside is deleted.
    Finished,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
struct LogLine {
    time: u64,
    action: Action,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    store: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    checkout: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

pub fn log_path(root: &Path) -> PathBuf {
    state_dir(root).join("cleanup.log")
}

fn older_log_path(root: &Path) -> PathBuf {
    state_dir(root).join("cleanup.log.1")
}

fn write_log(root: &Path, line: &LogLine) -> Result<()> {
    let path = log_path(root);
    if fs::metadata(&path).is_ok_and(|log| log.len() >= MAX_LOG_BYTES) {
        fs::rename(&path, older_log_path(root))?;
    }
    let mut text = serde_json::to_string(line).map_err(io::Error::from)?;
    text.push('\n');
    let mut log = OpenOptions::new().create(true).append(true).open(&path)?;
    log.write_all(text.as_bytes())?;
    log.sync_all()?;
    Ok(())
}

/// Number and size of the stores removed since the Unix time `since`.
pub fn removed_since(root: &Path, since: u64) -> (usize, u64) {
    [older_log_path(root), log_path(root)]
        .iter()
        .filter_map(|path| fs::read_to_string(path).ok())
        .flat_map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str::<LogLine>(line).ok())
                .collect::<Vec<_>>()
        })
        .filter(|line| line.action == Action::Removed && line.time >= since)
        .fold((0, 0), |(count, bytes), line| {
            (count + 1, bytes + line.bytes.unwrap_or(0))
        })
}

/// [`removed_since`] for the last seven days.
pub fn removed_lately(root: &Path) -> (usize, u64) {
    removed_since(root, meta::now_unix_secs().saturating_sub(WAIT_SECS))
}

// ── Removal ──────────────────────────────────────────────────────────────────

#[cfg(test)]
thread_local! {
    /// Runs after a store was found removable and before it is locked.
    static BEFORE_REMOVAL: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Look at every store once and remove those that have waited long enough. Does
/// nothing while another run is active or if switched off.
pub fn run(root: &Path, now: u64) -> Result<()> {
    if !root.is_dir() || is_off(root) || unavailable(root).is_some() {
        return Ok(());
    }
    let Some(_lock) = try_run_lock(root)? else {
        return Ok(());
    };
    let freed = lifecycle::empty_trash(root)?;
    if freed > 0 {
        write_log(
            root,
            &LogLine {
                time: now,
                action: Action::Finished,
                store: None,
                checkout: None,
                bytes: Some(freed),
                error: None,
            },
        )?;
    }
    let stores = store_names(root)?;
    forget_removed_stores(root, &stores);
    for store in stores {
        if is_off(root) {
            break;
        }
        if let Err(error) = visit(root, &store, now) {
            write_log(
                root,
                &LogLine {
                    time: now,
                    action: Action::Failed,
                    store: Some(store),
                    checkout: None,
                    bytes: None,
                    error: Some(error.to_string()),
                },
            )?;
        }
    }
    Ok(())
}

/// [`run`] at the current time.
pub fn run_now(root: &Path) -> Result<()> {
    run(root, meta::now_unix_secs())
}

fn forget_removed_stores(root: &Path, stores: &[String]) {
    let Ok(entries) = fs::read_dir(lifecycle::missing_dir(root)) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !stores.contains(&name) {
            lifecycle::forget_missing(root, &name);
        }
    }
}

fn visit(root: &Path, store: &str, now: u64) -> Result<()> {
    let dir = root.join(store);
    let meta = match find_checkout(&dir) {
        Finding::Deleted(meta) if !branch::is_store_locked(&dir) => meta,
        _ => {
            lifecycle::forget_missing(root, store);
            return Ok(());
        }
    };
    let missing = record_missing(root, store, now)?;
    if fate(&dir, &meta, missing, now) != Fate::Removable {
        return Ok(());
    }
    #[cfg(test)]
    if let Some(hook) = BEFORE_REMOVAL.with(std::cell::RefCell::take) {
        hook();
    }
    remove(root, store, now)
}

fn remove(root: &Path, store: &str, now: u64) -> Result<()> {
    let dir = root.join(store);
    let Some(mut lock) = RepositoryLock::try_acquire_for_removal(&dir)? else {
        // In use, so the wait starts again.
        lifecycle::forget_missing(root, store);
        return Ok(());
    };
    let Finding::Deleted(meta) = find_checkout(&dir) else {
        lifecycle::forget_missing(root, store);
        return Ok(());
    };
    // Openers and the switch delete the record of how long it was missing.
    let Some(missing) = read_missing(root, store) else {
        return Ok(());
    };
    if !lock.excludes_openers()
        || is_off(root)
        || unavailable(root).is_some()
        || fate(&dir, &meta, missing, now) != Fate::Removable
    {
        return Ok(());
    }
    let bytes = usage::dir_size_bytes(&dir);
    let line = |action| LogLine {
        time: now,
        action,
        store: Some(store.to_owned()),
        checkout: Some(meta.worktree_root.clone()),
        bytes: Some(bytes),
        error: None,
    };
    write_log(root, &line(Action::Removing))?;
    let Some(aside) = lifecycle::move_to_trash(&dir)? else {
        return Err(io::Error::other("the store could not be moved aside").into());
    };
    lock.release_lifecycle();
    lifecycle::forget_missing(root, store);
    branch::remove_store_dir(&aside)?;
    write_log(root, &line(Action::Removed))
}

#[cfg(all(test, feature = "kuzu-backend"))]
#[path = "cleanup_tests.rs"]
mod tests;
