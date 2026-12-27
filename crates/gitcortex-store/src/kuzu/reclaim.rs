use std::{
    fs::{self, File},
    io::Read,
    path::Path,
};

use gitcortex_core::error::{GitCortexError, Result};
use serde::{Deserialize, Serialize};

use super::{
    recovery::{self, Recovery},
    CompactPhase, CompactReport, KuzuGraphStore,
};
use crate::{branch, meta};

const ATTEMPT_FILE: &str = "last_storage_reclaim";
const MAX_ATTEMPT_BYTES: u64 = 4096;
const COOLDOWN_SECS: u64 = 86_400;
const MIN_RECLAIM_BYTES: u64 = 16 * 1024 * 1024;
/// Growth that is always worth compacting, and the most that is ever tolerated.
const GROWTH_BYTES: u64 = 32 * 1024 * 1024;
const MAX_GROWTH_BYTES: u64 = 256 * 1024 * 1024;
const GROWTH_FACTOR: u64 = 3;
/// The source copy is removed before the import, so at most two of the source
/// copy, the export and the staged graph exist at once.
const STAGING_COPIES: u64 = 2;
const STAGING_RESERVE_BYTES: u64 = 64 * 1024 * 1024;

/// Result of an opt-in, nonblocking attempt to reclaim allocated graph space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimOutcome {
    /// The report uses allocated payload bytes on Unix.
    Reclaimed(CompactReport),
    Skipped(ReclaimSkip),
}

/// Why an attempt left the live graph untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReclaimSkip {
    NoGraph,
    NotGrown,
    Busy,
    InterruptedWrite,
    RecoveryArtifacts,
    PayloadTooSmall,
    Unchanged,
    Cooldown,
    InsufficientSpace,
    InsufficientSavings,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct PayloadFile {
    len: u64,
    allocated: u64,
    #[cfg(unix)]
    identity: (u64, u64, i64, i64, i64, i64),
    #[cfg(not(unix))]
    modified: Option<std::time::SystemTime>,
}

fn payload_file(path: &Path) -> Result<Option<PayloadFile>> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if !metadata.is_file() {
        return Err(GitCortexError::Store(
            "expected a regular graph payload file".to_owned(),
        ));
    }
    Ok(Some(PayloadFile {
        len: metadata.len(),
        #[cfg(unix)]
        allocated: metadata.blocks().saturating_mul(512),
        #[cfg(not(unix))]
        allocated: metadata.len(),
        #[cfg(unix)]
        identity: (
            metadata.dev(),
            metadata.ino(),
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ),
        #[cfg(not(unix))]
        modified: metadata.modified().ok(),
    }))
}

type Payload = [Option<PayloadFile>; 2];

fn payload(dir: &Path) -> Result<Payload> {
    let [db, wal] = branch::payload_files_in_dir(dir);
    Ok([payload_file(&db)?, payload_file(&wal)?])
}

fn sum_bytes(payload: &Payload, size: fn(&PayloadFile) -> u64) -> u64 {
    payload
        .iter()
        .flatten()
        .fold(0u64, |bytes, file| bytes.saturating_add(size(file)))
}

fn allocated_bytes(payload: &Payload) -> u64 {
    sum_bytes(payload, |file| file.allocated)
}

pub(super) fn allocated_bytes_in_dir(dir: &Path) -> Result<u64> {
    Ok(allocated_bytes(&payload(dir)?))
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Attempt {
    at: u64,
    /// Set once an attempt finishes. A failed or interrupted attempt is retried
    /// after the cooldown even when the payload has not changed.
    payload: Option<Payload>,
    /// Allocated bytes that growth is measured from. Absent in stores from
    /// before 0.8.3, which are therefore compacted once.
    #[serde(default)]
    baseline: Option<u64>,
    #[serde(default = "cools_down")]
    cooldown: bool,
}

fn cools_down() -> bool {
    true
}

impl Attempt {
    /// The payload is as compact as it gets: measure growth from here.
    fn settled(at: u64, payload: Payload) -> Self {
        Self {
            at,
            baseline: Some(allocated_bytes(&payload)),
            payload: Some(payload),
            cooldown: false,
        }
    }

    fn has_grown(&self, payload: &Payload) -> bool {
        self.baseline
            .is_none_or(|baseline| allocated_bytes(payload) >= growth_limit(baseline))
    }

    fn skip(&self, now: u64, payload: &Payload) -> Option<ReclaimSkip> {
        // Versions that recorded no size also used a higher savings limit.
        if self.baseline.is_some() && self.payload.as_ref() == Some(payload) {
            return Some(ReclaimSkip::Unchanged);
        }
        // A timestamp from the future must not suppress attempts indefinitely.
        let recent = now
            .checked_sub(self.at)
            .is_some_and(|age| age < COOLDOWN_SECS);
        (self.cooldown && recent).then_some(ReclaimSkip::Cooldown)
    }

    /// Unreadable contents only cost the cooldown: the next attempt replaces
    /// them before it stages anything.
    fn read(path: &Path) -> Result<Option<Self>> {
        let file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(err.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_ATTEMPT_BYTES).read_to_end(&mut bytes)?;
        match serde_json::from_slice(&bytes) {
            Ok(attempt) => Ok(Some(attempt)),
            Err(err) => {
                tracing::warn!(%err, "ignoring invalid storage reclaim state");
                Ok(None)
            }
        }
    }

    fn write(&self, path: &Path) -> Result<()> {
        let bytes = serde_json::to_vec(self)
            .map_err(|err| GitCortexError::Store(format!("encode storage reclaim state: {err}")))?;
        branch::write_atomic(path, &bytes)
    }
}

/// Compaction leftovers, or Kuzu recovery files such as a nonempty
/// `graph.kuzu.shadow` that a copy of the two payload files would lose.
fn has_recovery_artifacts(dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == "graph.kuzu.shadow" {
            // Kuzu truncates the shadow file after a completed checkpoint but
            // can leave it behind. `DirEntry::metadata` does not follow symlinks.
            let metadata = entry.metadata()?;
            if metadata.is_file() && metadata.len() == 0 {
                continue;
            }
        }
        if name.starts_with("compact-")
            || (name.starts_with("graph.kuzu.") && name != "graph.kuzu.wal")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn has_interrupted_write(dir: &Path) -> Result<bool> {
    for entry in fs::read_dir(dir)? {
        if entry?.file_name().to_string_lossy().ends_with(".mutating") {
            return Ok(true);
        }
    }
    Ok(false)
}

fn growth_limit(baseline: u64) -> u64 {
    baseline
        .saturating_mul(GROWTH_FACTOR)
        .max(baseline.saturating_add(GROWTH_BYTES))
        // A third of a very large graph, which leaves enough savings to compact.
        .min(baseline.saturating_add(MAX_GROWTH_BYTES.max(baseline / 3)))
}

/// Record the size of a graph that was just compacted, or created and filled in
/// one go. Losing it costs at most one extra compaction.
pub(super) fn record_compacted_size(dir: &Path) {
    let recorded = payload(dir).and_then(|payload| {
        Attempt::settled(meta::now_unix_secs(), payload).write(&dir.join(ATTEMPT_FILE))
    });
    if let Err(err) = recorded {
        tracing::warn!(%err, "failed to record the compacted graph size");
    }
}

fn enough_headroom(available: u64, payload: u64) -> bool {
    let needed = payload
        .saturating_mul(STAGING_COPIES)
        .saturating_add(STAGING_RESERVE_BYTES);
    available >= needed
}

fn enough_savings(before: u64, staged: u64, min_reclaim_bytes: u64) -> bool {
    let saved = before.saturating_sub(staged);
    saved >= min_reclaim_bytes && saved >= before.div_ceil(5)
}

fn preflight_skip(
    dir: &Path,
    live: &Payload,
    now: u64,
    min_reclaim_bytes: u64,
    last: Option<&Attempt>,
) -> Result<Option<ReclaimSkip>> {
    if live[0].is_none() {
        return Ok(Some(ReclaimSkip::NoGraph));
    }
    if allocated_bytes(live) < min_reclaim_bytes {
        return Ok(Some(ReclaimSkip::PayloadTooSmall));
    }
    if let Some(reason) = last.and_then(|last| last.skip(now, live)) {
        return Ok(Some(reason));
    }
    let apparent = sum_bytes(live, |file| file.len);
    if !enough_headroom(fs2::available_space(dir)?, apparent) {
        return Ok(Some(ReclaimSkip::InsufficientSpace));
    }
    Ok(None)
}

/// Decides whether a staged graph may replace the live one.
pub(super) struct SwapGate {
    live: Payload,
    min_reclaim_bytes: u64,
}

impl SwapGate {
    pub(super) fn live_bytes(&self) -> u64 {
        allocated_bytes(&self.live)
    }

    /// Whether the staged graph saves enough. It must already be synced, because
    /// block counts can lag behind buffered writes. Fails if the live payload is no
    /// longer the one that was staged.
    pub(super) fn allows(&self, dir: &Path, staging: &Path) -> Result<bool> {
        let staged = payload(staging)?;
        if staged[0].is_none() {
            return Err(GitCortexError::Store(
                "compaction did not stage a graph".to_owned(),
            ));
        }
        if payload(dir)? != self.live {
            return Err(GitCortexError::Store(
                "the graph changed while it was being compacted; it was not replaced".to_owned(),
            ));
        }
        Ok(enough_savings(
            self.live_bytes(),
            allocated_bytes(&staged),
            self.min_reclaim_bytes,
        ))
    }
}

impl KuzuGraphStore {
    /// Offer one opt-in maintenance attempt for this checkout. The caller owns
    /// scheduling. The repository lock protects the operation without waiting.
    pub fn reclaim_if_needed(repo_root: &Path) -> Result<ReclaimOutcome> {
        Self::reclaim_with_hook(repo_root, MIN_RECLAIM_BYTES, |_| Ok(()))
    }

    /// Take the present graph size as the one growth is measured from. Only
    /// correct right after an index run that created the graph, once it is closed.
    pub fn record_new_graph_size(repo_root: &Path) {
        record_compacted_size(&branch::data_dir(&branch::storage_repo_id(repo_root)));
    }

    /// Compact the graph if it has grown well past its last compacted size. Call
    /// it with the store closed. Usually this only reads file sizes; `on_start`
    /// runs before the slow part.
    pub fn reclaim_if_grown(repo_root: &Path, on_start: impl FnMut()) -> Result<ReclaimOutcome> {
        Self::reclaim_if_grown_with(repo_root, MIN_RECLAIM_BYTES, on_start)
    }

    #[doc(hidden)]
    pub fn reclaim_if_grown_with(
        repo_root: &Path,
        min_reclaim_bytes: u64,
        on_start: impl FnMut(),
    ) -> Result<ReclaimOutcome> {
        let dir = branch::data_dir(&branch::storage_repo_id(repo_root));
        let live = payload(&dir)?;
        if live[0].is_some() {
            if allocated_bytes(&live) < min_reclaim_bytes {
                return Ok(ReclaimOutcome::Skipped(ReclaimSkip::PayloadTooSmall));
            }
            if Attempt::read(&dir.join(ATTEMPT_FILE))?.is_some_and(|last| !last.has_grown(&live)) {
                return Ok(ReclaimOutcome::Skipped(ReclaimSkip::NotGrown));
            }
        }
        Self::reclaim(repo_root, min_reclaim_bytes, true, on_start, |_| Ok(()))
    }

    /// Entry point for tests, which cannot afford a graph large enough to pass
    /// the default minimum.
    #[doc(hidden)]
    pub fn reclaim_with_hook<F>(
        repo_root: &Path,
        min_reclaim_bytes: u64,
        on_phase: F,
    ) -> Result<ReclaimOutcome>
    where
        F: FnMut(CompactPhase) -> Result<()>,
    {
        Self::reclaim(repo_root, min_reclaim_bytes, false, || (), on_phase)
    }

    fn reclaim(
        repo_root: &Path,
        min_reclaim_bytes: u64,
        only_if_grown: bool,
        mut on_start: impl FnMut(),
        on_phase: impl FnMut(CompactPhase) -> Result<()>,
    ) -> Result<ReclaimOutcome> {
        let repo_id = branch::storage_repo_id(repo_root);
        let dir = branch::data_dir(&repo_id);
        // Acquiring the lock would create the directory.
        if !dir.try_exists()? {
            return Ok(ReclaimOutcome::Skipped(ReclaimSkip::NoGraph));
        }
        let Some(mut lock) = branch::RepositoryLock::try_acquire(repo_root)? else {
            return Ok(ReclaimOutcome::Skipped(ReclaimSkip::Busy));
        };
        // The lock may cover another directory if the store moved to its stable
        // ID in between.
        if branch::storage_repo_id(repo_root) != repo_id {
            return Ok(ReclaimOutcome::Skipped(ReclaimSkip::Busy));
        }
        lock.set_owner(&format!("pid {} (storage reclaim)", std::process::id()))?;
        if recovery::recover(&repo_id)? == Recovery::MayBeIncomplete
            || has_recovery_artifacts(&dir)?
        {
            return Ok(ReclaimOutcome::Skipped(ReclaimSkip::RecoveryArtifacts));
        }

        // The next index run rebuilds this graph.
        if has_interrupted_write(&dir)? {
            return Ok(ReclaimOutcome::Skipped(ReclaimSkip::InterruptedWrite));
        }

        let live = payload(&dir)?;
        let now = meta::now_unix_secs();
        let marker = dir.join(ATTEMPT_FILE);
        let last = Attempt::read(&marker)?;
        let grown = last.as_ref().is_none_or(|last| last.has_grown(&live));
        if only_if_grown && live[0].is_some() && !grown {
            return Ok(ReclaimOutcome::Skipped(ReclaimSkip::NotGrown));
        }
        if let Some(reason) = preflight_skip(&dir, &live, now, min_reclaim_bytes, last.as_ref())? {
            return Ok(ReclaimOutcome::Skipped(reason));
        }

        on_start();
        Attempt {
            at: now,
            payload: None,
            baseline: last.and_then(|last| last.baseline),
            cooldown: true,
        }
        .write(&marker)?;
        let gate = SwapGate {
            live,
            min_reclaim_bytes,
        };
        let report = Self::compact_locked(&repo_id, on_phase, Some(&gate))?;

        // Without enough savings the graph is nearly compact as it is, so growth
        // is measured from its present size.
        let finished = payload(&dir).and_then(|payload| {
            Attempt {
                cooldown: report.is_none(),
                ..Attempt::settled(now, payload)
            }
            .write(&marker)
        });
        // The cooldown written above still holds.
        if let Err(err) = finished {
            tracing::warn!(%err, "failed to refresh storage reclaim state");
        }
        Ok(report.map_or(
            ReclaimOutcome::Skipped(ReclaimSkip::InsufficientSavings),
            ReclaimOutcome::Reclaimed,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;

    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn write_synced(path: &Path, len: usize) {
        fs::write(path, vec![7u8; len]).unwrap();
        OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .sync_all()
            .unwrap();
    }

    #[test]
    fn savings_must_reach_both_the_minimum_and_a_fifth() {
        let enough = |before, staged| enough_savings(before, staged, MIN_RECLAIM_BYTES);
        assert!(enough(80 * MIB, 64 * MIB));
        assert!(!enough(80 * MIB, 64 * MIB + 1));
        assert!(enough(320 * MIB, 256 * MIB));
        assert!(!enough(320 * MIB, 256 * MIB + 1));
        assert!(!enough(20 * MIB, 5 * MIB));
        assert!(!enough(160 * MIB, 200 * MIB));
    }

    #[test]
    fn growth_is_limited_by_factor_and_by_size() {
        assert_eq!(growth_limit(MIB), 33 * MIB);
        assert_eq!(growth_limit(16 * MIB), 48 * MIB);
        assert_eq!(growth_limit(25 * MIB), 75 * MIB);
        assert_eq!(growth_limit(600 * MIB), 856 * MIB);
        let huge = 3000 * MIB;
        assert_eq!(growth_limit(huge), 4000 * MIB);
        assert!(enough_savings(growth_limit(huge), huge, MIN_RECLAIM_BYTES));
    }

    #[test]
    fn headroom_covers_two_copies_and_the_reserve() {
        let needed = 2 * 100 * MIB + STAGING_RESERVE_BYTES;
        assert!(enough_headroom(needed, 100 * MIB));
        assert!(!enough_headroom(needed - 1, 100 * MIB));
        assert!(!enough_headroom(u64::MAX - 1, u64::MAX));
    }

    #[test]
    fn finished_attempts_skip_unchanged_payloads_and_all_attempts_cool_down() {
        let dir = tempfile::tempdir().unwrap();
        write_synced(&dir.path().join("graph.kuzu"), 10);
        let old = payload(dir.path()).unwrap();
        write_synced(&dir.path().join("graph.kuzu.wal"), 10);
        let new = payload(dir.path()).unwrap();

        let at = 1_000_000;
        let due = at + COOLDOWN_SECS;
        let finished = Attempt {
            cooldown: true,
            ..Attempt::settled(at, old)
        };
        let old = finished.payload.as_ref().unwrap();
        assert_eq!(finished.skip(due, old), Some(ReclaimSkip::Unchanged));
        assert_eq!(finished.skip(due - 1, &new), Some(ReclaimSkip::Cooldown));
        assert_eq!(finished.skip(due, &new), None);
        assert_eq!(finished.skip(at - 1, &new), None);
        let reclaimed = Attempt {
            cooldown: false,
            ..finished
        };
        assert_eq!(reclaimed.skip(at + 1, &new), None);

        let failed = Attempt {
            payload: None,
            cooldown: true,
            ..reclaimed
        };
        assert_eq!(failed.skip(at, &new), Some(ReclaimSkip::Cooldown));
        assert_eq!(failed.skip(due, &new), None);
    }

    #[test]
    fn attempt_state_round_trips_and_invalid_state_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join(ATTEMPT_FILE);
        assert_eq!(Attempt::read(&marker).unwrap(), None);

        write_synced(&dir.path().join("graph.kuzu"), 10);
        let attempt = Attempt::settled(7, payload(dir.path()).unwrap());
        attempt.write(&marker).unwrap();
        assert!(fs::metadata(&marker).unwrap().len() < MAX_ATTEMPT_BYTES);
        assert_eq!(Attempt::read(&marker).unwrap(), Some(attempt));

        // Written by 0.8.1 and 0.8.2.
        fs::write(&marker, br#"{"at":7,"payload":null}"#).unwrap();
        let old = Attempt::read(&marker).unwrap().unwrap();
        assert!(old.cooldown && old.baseline.is_none());
        let current = payload(dir.path()).unwrap();
        assert!(old.has_grown(&current));
        let finished = Attempt {
            payload: Some(payload(dir.path()).unwrap()),
            ..old
        };
        assert_eq!(finished.skip(7 + COOLDOWN_SECS, &current), None);

        fs::write(&marker, b"{").unwrap();
        assert_eq!(Attempt::read(&marker).unwrap(), None);
        let oversized = format!("{{{}\"at\":7}}", " ".repeat(MAX_ATTEMPT_BYTES as usize));
        fs::write(&marker, oversized).unwrap();
        assert_eq!(Attempt::read(&marker).unwrap(), None);
    }

    #[test]
    fn recovery_files_are_told_apart_from_the_payload() {
        for (name, expected) in [
            ("graph.kuzu.wal", false),
            (ATTEMPT_FILE, false),
            ("graph.kuzu.shadow", true),
            ("graph.kuzu.pre-compact-1", true),
            ("graph.kuzu.discard-1", true),
            ("compact-1", true),
        ] {
            let dir = tempfile::tempdir().unwrap();
            fs::write(dir.path().join("graph.kuzu"), b"db").unwrap();
            fs::write(dir.path().join(name), b"x").unwrap();
            assert_eq!(
                has_recovery_artifacts(dir.path()).unwrap(),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn only_an_empty_regular_shadow_file_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let shadow = dir.path().join("graph.kuzu.shadow");
        fs::write(dir.path().join("graph.kuzu"), b"db").unwrap();
        fs::write(dir.path().join("graph.kuzu.wal"), b"wal").unwrap();
        fs::write(&shadow, b"").unwrap();
        assert!(!has_recovery_artifacts(dir.path()).unwrap());
        assert!(shadow.exists());

        for name in [
            "graph.kuzu.pre-compact-1",
            "graph.kuzu.shadow.old",
            "graph.kuzu.unknown",
        ] {
            let other = dir.path().join(name);
            fs::write(&other, b"").unwrap();
            assert!(has_recovery_artifacts(dir.path()).unwrap(), "{name}");
            fs::remove_file(other).unwrap();
        }
        let staging = dir.path().join("compact-1");
        fs::create_dir(&staging).unwrap();
        assert!(has_recovery_artifacts(dir.path()).unwrap());
        fs::remove_dir(staging).unwrap();

        fs::write(&shadow, b"x").unwrap();
        assert!(has_recovery_artifacts(dir.path()).unwrap());

        fs::remove_file(&shadow).unwrap();
        fs::create_dir(&shadow).unwrap();
        assert!(has_recovery_artifacts(dir.path()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_shadow_symlink_to_an_empty_file_is_protected() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("empty");
        fs::write(&target, b"").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("graph.kuzu.shadow")).unwrap();
        assert!(has_recovery_artifacts(dir.path()).unwrap());
    }

    #[test]
    fn swap_gate_requires_savings_and_an_unchanged_live_payload() {
        let dir = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let live_db = dir.path().join("graph.kuzu");
        let staged_db = staging.path().join("graph.kuzu");
        write_synced(&live_db, MIB as usize);
        let gate = SwapGate {
            live: payload(dir.path()).unwrap(),
            min_reclaim_bytes: 1,
        };

        assert!(gate.allows(dir.path(), staging.path()).is_err());
        write_synced(&staged_db, MIB as usize);
        assert!(!gate.allows(dir.path(), staging.path()).unwrap());
        write_synced(&staged_db, 4096);
        assert!(gate.allows(dir.path(), staging.path()).unwrap());
        write_synced(&live_db, MIB as usize + 1);
        assert!(gate.allows(dir.path(), staging.path()).is_err());
    }
}
