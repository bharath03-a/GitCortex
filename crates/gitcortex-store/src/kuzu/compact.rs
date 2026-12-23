use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

use gitcortex_core::{
    error::{GitCortexError, Result},
    schema::SCHEMA_VERSION,
};
use kuzu::{Connection, Database, SystemConfig, Value};

use super::{
    acquire_repository_lock,
    escape::esc,
    queries::NODE_COLS,
    reclaim::{self, SwapGate},
    KuzuGraphStore,
};
use crate::{branch, meta, schema as db_schema};

/// Checkpoints inside [`KuzuGraphStore::compact_with`] used for fault-injection
/// and lock-contention tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactPhase {
    Exported,
    Imported,
    OldMovedAside,
    NewInPlace,
    Verified,
}

/// Before/after payload sizes (in bytes) reported by [`KuzuGraphStore::compact`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactReport {
    pub before: u64,
    pub after: u64,
}

fn payload_size_bytes(dir: &Path) -> u64 {
    branch::payload_files_in_dir(dir)
        .into_iter()
        .filter_map(|p| fs::metadata(p).ok().map(|m| m.len()))
        .sum()
}

fn remove_if_exists(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(GitCortexError::Io(err)),
    }
}

fn remove_dir_if_exists(path: &Path) -> Result<()> {
    match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(GitCortexError::Io(err)),
    }
}

/// Never equal to a rules hash, so the next index run replaces every file. A
/// missing marker would match a repository without ignore rules, and files
/// deleted since the restored graph was written would keep their symbols.
const REBUILD_RULES_MARKER: &str = "rebuild-after-restore";

/// Withdraw every branch's claim to hold its last indexed commit.
fn withdraw_index_claims(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "sha") {
            branch::write_atomic(
                &path.with_extension("ignore"),
                REBUILD_RULES_MARKER.as_bytes(),
            )?;
            remove_if_exists(&path)?;
        }
    }
    Ok(())
}

/// If a previous compaction crashed between moving the live payload aside and
/// renaming the compacted payload into place (`graph.kuzu` missing while a
/// `graph.kuzu.pre-compact-*` backup exists), restore the backup before opening.
///
/// Only an unfinished swap, whose staged graph is still in place, proves the
/// backup is the last live graph. Otherwise index claims are withdrawn first,
/// so neither an older backup nor an empty graph is certified.
///
/// Callers must hold the exclusive repository lock before calling this.
pub(super) fn recover_pre_compact_if_needed(repo_id: &str) -> Result<bool> {
    let dir = branch::data_dir(repo_id);
    let [live_db, live_wal] = branch::payload_files_in_dir(&dir);
    if live_db.exists() {
        return Ok(false);
    }

    let read_dir = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(GitCortexError::Io(err)),
    };

    let mut candidates: Vec<(Option<u64>, String)> = Vec::new();
    for entry in read_dir {
        let entry = entry?;
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Some(suffix) = name_str.strip_prefix("graph.kuzu.pre-compact-") else {
            continue;
        };
        if suffix.is_empty() || suffix.ends_with(".wal") {
            continue;
        }
        candidates.push((suffix.parse::<u64>().ok(), suffix.to_owned()));
    }

    candidates.sort();
    let Some((_, suffix)) = candidates.pop() else {
        withdraw_index_claims(&dir)?;
        return Ok(false);
    };
    let staging = dir.join(format!("compact-{suffix}"));
    if !staging.join("graph.kuzu").is_file() {
        withdraw_index_claims(&dir)?;
    }
    let bak_db = dir.join(format!("graph.kuzu.pre-compact-{suffix}"));
    let bak_wal = dir.join(format!("graph.kuzu.pre-compact-{suffix}.wal"));

    fs::rename(&bak_db, &live_db)?;
    if bak_wal.exists() {
        fs::rename(&bak_wal, &live_wal)?;
    }

    // Remove the matching uncommitted staging dir, if any, so recovery leaves
    // the data directory clean.
    let _ = remove_dir_if_exists(&staging);

    tracing::warn!(
        repo_id,
        backup = %suffix,
        "graph.kuzu was missing; restored it from a compaction backup"
    );
    Ok(true)
}

fn encode_value(val: &Value, out: &mut Vec<u8>) {
    match val {
        Value::Null(_) => out.push(0),
        Value::Bool(b) => {
            out.push(1);
            out.push(u8::from(*b));
        }
        Value::Int64(i) => {
            out.push(2);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::Int32(i) => {
            out.push(3);
            out.extend_from_slice(&i.to_le_bytes());
        }
        Value::String(s) => {
            out.push(4);
            let bytes = s.as_bytes();
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
        other => {
            out.push(255);
            let s = format!("{other:?}");
            let bytes = s.as_bytes();
            out.extend_from_slice(&(bytes.len() as u64).to_le_bytes());
            out.extend_from_slice(bytes);
        }
    }
}

fn hash_sorted_rows(rows: &mut [Vec<u8>], hasher: &mut blake3::Hasher) {
    rows.sort();
    hasher.update(&(rows.len() as u64).to_le_bytes());
    for row in rows.iter() {
        hasher.update(&(row.len() as u64).to_le_bytes());
        hasher.update(row);
    }
}

pub(super) fn list_all_table_names(conn: &Connection) -> Result<HashSet<String>> {
    let mut rows = conn
        .query("CALL show_tables() RETURN name")
        .map_err(|e| GitCortexError::Store(format!("list tables: {e}")))?;
    let mut names = HashSet::new();
    for row in rows.by_ref() {
        if let Some(Value::String(name)) = row.first() {
            names.insert(name.clone());
        }
    }
    Ok(names)
}

/// Compute a deterministic blake3 digest over all nodes, edges, and reference
/// facts for each branch table key in `table_keys`.
fn compute_db_fingerprints(
    conn: &Connection,
    table_keys: &[String],
) -> Result<BTreeMap<String, [u8; 32]>> {
    let existing_tables = list_all_table_names(conn)?;
    let mut digests = BTreeMap::new();

    for key in table_keys {
        let nt = format!("{key}_nodes");
        let et = format!("{key}_edges");
        let rt = format!("{key}_references");
        let mut hasher = blake3::Hasher::new();

        // Nodes
        let mut node_rows = Vec::new();
        let mut rows = conn
            .query(&format!("MATCH (n:{nt}) RETURN {NODE_COLS}"))
            .map_err(|e| GitCortexError::Store(format!("fingerprint nodes ({key}): {e}")))?;
        for row in rows.by_ref() {
            let mut buf = Vec::new();
            for val in &row {
                encode_value(val, &mut buf);
            }
            node_rows.push(buf);
        }
        hasher.update(b"NODES");
        hash_sorted_rows(&mut node_rows, &mut hasher);

        // Edges
        let mut edge_rows = Vec::new();
        if existing_tables.contains(&et) {
            let mut rows = conn
                .query(&format!(
                    "MATCH (s:{nt})-[e:{et}]->(d:{nt}) \
                     RETURN s.id, d.id, e.kind, e.line, e.confidence"
                ))
                .map_err(|e| GitCortexError::Store(format!("fingerprint edges ({key}): {e}")))?;
            for row in rows.by_ref() {
                let mut buf = Vec::new();
                for val in &row {
                    encode_value(val, &mut buf);
                }
                edge_rows.push(buf);
            }
        }
        hasher.update(b"EDGES");
        hash_sorted_rows(&mut edge_rows, &mut hasher);

        // References
        let mut ref_rows = Vec::new();
        if existing_tables.contains(&rt) {
            let mut rows = conn
                .query(&format!(
                    "MATCH (r:{rt}) \
                     RETURN r.id, r.src_id, r.src_file, r.target_name, r.kind, r.line"
                ))
                .map_err(|e| {
                    GitCortexError::Store(format!("fingerprint references ({key}): {e}"))
                })?;
            for row in rows.by_ref() {
                let mut buf = Vec::new();
                for val in &row {
                    encode_value(val, &mut buf);
                }
                ref_rows.push(buf);
            }
        }
        hasher.update(b"REFS");
        hash_sorted_rows(&mut ref_rows, &mut hasher);

        digests.insert(key.clone(), *hasher.finalize().as_bytes());
    }

    Ok(digests)
}

/// Check that the live graph in `dir` opens and returns the same rows as
/// `backup`. This scans tables, so damage confined to Kuzu's index pages is not
/// detected. Kuzu can exhaust memory opening some damaged files, outside its
/// buffer pool limit; the process then dies before anything is deleted.
/// Both databases are opened read-only. Callers must hold the repository lock.
pub(crate) fn verify_live_matches_backup(
    dir: &Path,
    backup: &Path,
) -> std::result::Result<(), String> {
    let contents = |path: &Path| -> Result<BTreeMap<String, [u8; 32]>> {
        let db = Database::new(path, SystemConfig::default().read_only(true))
            .map_err(|e| GitCortexError::Store(format!("open db: {e}")))?;
        let conn =
            Connection::new(&db).map_err(|e| GitCortexError::Store(format!("connect db: {e}")))?;
        compute_db_fingerprints(&conn, &db_schema::list_branch_table_keys(&conn)?)
    };
    let [live_db, _] = branch::payload_files_in_dir(dir);
    let live = contents(&live_db).map_err(|e| format!("the live graph cannot be read: {e}"))?;
    let saved = contents(backup).map_err(|e| format!("the backup cannot be read: {e}"))?;
    if live != saved {
        return Err("the live graph's rows differ from this backup".to_owned());
    }
    Ok(())
}

fn allocate_compact_ts(repo_id: &str) -> u64 {
    let mut ts = meta::now_unix_secs();
    loop {
        let staging = branch::staging_dir(repo_id, ts);
        let [bak_db, bak_wal] = branch::pre_compact_payload_files(repo_id, ts);
        if !staging.exists() && !bak_db.exists() && !bak_wal.exists() {
            return ts;
        }
        ts = ts.saturating_add(1);
    }
}

/// Copy the closed payload in `dir` into a new directory and return the copied
/// database path.
fn copy_payload(dir: &Path, copy_dir: &Path) -> Result<PathBuf> {
    fs::create_dir(copy_dir)?;
    let targets = branch::payload_files_in_dir(copy_dir);
    for (from, to) in branch::payload_files_in_dir(dir).iter().zip(&targets) {
        if from.try_exists()? {
            std::io::copy(&mut File::open(from)?, &mut File::create_new(to)?)?;
        }
    }
    let [copied_db, _] = targets;
    Ok(copied_db)
}

/// Fails unless `conn` holds exactly `pre_tables`, every registered key, and
/// the same per-branch fingerprints.
fn verify_compacted(
    conn: &Connection,
    pre_tables: &[String],
    expected_registered: &[String],
    pre_fingerprints: &BTreeMap<String, [u8; 32]>,
) -> Result<()> {
    let post_tables = db_schema::list_branch_table_keys(conn)?;
    if post_tables != pre_tables {
        return Err(GitCortexError::Store(format!(
            "compact verification failed: branch tables mismatch (before={pre_tables:?}, after={post_tables:?})"
        )));
    }
    let post_table_set: HashSet<&str> = post_tables.iter().map(String::as_str).collect();
    for key in expected_registered {
        if !post_table_set.contains(key.as_str()) {
            return Err(GitCortexError::Store(format!(
                "compact verification failed: registered branch key '{key}' missing after import"
            )));
        }
    }
    if &compute_db_fingerprints(conn, &post_tables)? != pre_fingerprints {
        return Err(GitCortexError::Store(
            "compact verification failed: branch content fingerprint mismatch".to_owned(),
        ));
    }
    Ok(())
}

fn verify_db_at(
    path: &Path,
    config: SystemConfig,
    pre_tables: &[String],
    expected_registered: &[String],
    pre_fingerprints: &BTreeMap<String, [u8; 32]>,
) -> Result<()> {
    let db = Database::new(path, config)
        .map_err(|e| GitCortexError::Store(format!("open staged db for verification: {e}")))?;
    let conn = Connection::new(&db)
        .map_err(|e| GitCortexError::Store(format!("connect staged db for verification: {e}")))?;
    verify_compacted(&conn, pre_tables, expected_registered, pre_fingerprints)
}

/// Open the staged graph read-write, verify it, and checkpoint it with a
/// checked query: Kuzu's destructor suppresses checkpoint errors.
fn verify_and_checkpoint_staged(
    path: &Path,
    pre_tables: &[String],
    expected_registered: &[String],
    pre_fingerprints: &BTreeMap<String, [u8; 32]>,
) -> Result<()> {
    let db = Database::new(path, SystemConfig::default())
        .map_err(|e| GitCortexError::Store(format!("open staged db for verification: {e}")))?;
    let conn = Connection::new(&db)
        .map_err(|e| GitCortexError::Store(format!("connect staged db for verification: {e}")))?;
    verify_compacted(&conn, pre_tables, expected_registered, pre_fingerprints)?;
    conn.query("CHECKPOINT")
        .map_err(|e| GitCortexError::Store(format!("checkpoint staged db: {e}")))?;
    Ok(())
}

/// Require the staging dir to hold only a regular `graph.kuzu` plus, at most,
/// an empty regular WAL and an empty regular shadow file, which Kuzu leaves
/// after a clean close. Those placeholders are removed, so publishing is one
/// rename.
fn require_self_contained(staging: &Path) -> Result<()> {
    let [staged_db, staged_wal] = branch::payload_files_in_dir(staging);
    let placeholders = [staged_wal, staging.join("graph.kuzu.shadow")];
    for entry in fs::read_dir(staging)? {
        let path = entry?.path();
        let meta = fs::symlink_metadata(&path)?;
        let ok = if path == staged_db {
            meta.file_type().is_file()
        } else {
            placeholders.contains(&path) && meta.file_type().is_file() && meta.len() == 0
        };
        if !ok {
            return Err(GitCortexError::Store(format!(
                "compact verification failed: staged graph is not self-contained ({})",
                path.display()
            )));
        }
    }
    placeholders
        .iter()
        .try_for_each(|path| remove_if_exists(path))
}

impl KuzuGraphStore {
    /// Reclaim unused space inside `graph.kuzu` by exporting to a same-filesystem
    /// staging directory, re-importing into a fresh Kuzu database, atomically
    /// swapping only the payload files under the repository lock, and verifying
    /// every table and branch fingerprint before deleting the pre-compact backup.
    pub fn compact(repo_root: &Path) -> Result<CompactReport> {
        Self::compact_with(repo_root, None)
    }

    /// Fault-injection entry point for compaction tests. When `fail_after` is
    /// `Some(phase)`, compaction aborts immediately after completing `phase`
    /// and rolls back so the original store and all sidecars remain intact.
    #[doc(hidden)]
    pub fn compact_with(
        repo_root: &Path,
        fail_after: Option<CompactPhase>,
    ) -> Result<CompactReport> {
        Self::compact_with_hook(repo_root, |phase| {
            if fail_after == Some(phase) {
                Err(GitCortexError::Store(format!(
                    "injected compaction failure after {phase:?}"
                )))
            } else {
                Ok(())
            }
        })
    }

    /// Phase-hook entry point used by integration tests to observe or inject
    /// failures at each [`CompactPhase`] while holding the repository lock.
    #[doc(hidden)]
    pub fn compact_with_hook<F>(repo_root: &Path, on_phase: F) -> Result<CompactReport>
    where
        F: FnMut(CompactPhase) -> Result<()>,
    {
        // Acquire ONE exclusive repository lock and keep it alive (on its
        // original `serve.lock` inode) for the entire compaction.
        let _lock = acquire_repository_lock(repo_root, "storage compact")?;

        let repo_id = branch::storage_repo_id(repo_root);

        // If a prior compaction crashed mid-swap, restore before proceeding.
        recover_pre_compact_if_needed(&repo_id)?;

        Self::compact_locked(&repo_id, on_phase, None)?.ok_or_else(|| {
            GitCortexError::Store("compaction finished without replacing the graph".to_owned())
        })
    }

    /// Compact while the caller holds the repository lock.
    ///
    /// With a `gate`, the live payload is only read until the gate accepts the
    /// staged graph, and the report counts allocated bytes. Returns `None` if
    /// the gate declines. Without one, the swap always proceeds.
    pub(super) fn compact_locked<F>(
        repo_id: &str,
        mut on_phase: F,
        gate: Option<&SwapGate>,
    ) -> Result<Option<CompactReport>>
    where
        F: FnMut(CompactPhase) -> Result<()>,
    {
        let dir = branch::data_dir(repo_id);
        let [live_db, live_wal] = branch::payload_files_in_dir(&dir);
        if !live_db.exists() {
            return Err(GitCortexError::Store(
                "no graph store found for repository; run `gcx init` first".to_owned(),
            ));
        }

        let persisted_schema = branch::read_schema_version(repo_id);
        if persisted_schema != SCHEMA_VERSION {
            return Err(GitCortexError::Store(format!(
                "graph schema version {persisted_schema} is incompatible with expected version {SCHEMA_VERSION}; run `gcx init` to rebuild the local index"
            )));
        }

        let before = gate.map_or_else(|| payload_size_bytes(&dir), SwapGate::live_bytes);
        let ts = allocate_compact_ts(repo_id);
        let staging = branch::staging_dir(repo_id, ts);
        let source_dir = staging.join("source");
        let export_dir = staging.join("export");
        let [staged_db, staged_wal] = branch::payload_files_in_dir(&staging);
        let [bak_db, bak_wal] = branch::pre_compact_payload_files_in_dir(&dir, ts);

        let mut old_moved_aside = false;
        let mut new_in_place = false;
        let mut declined = false;

        let outcome: Result<()> = (|| {
            fs::create_dir_all(&staging)?;

            // Opening a graph for export can checkpoint it, so a gated run, which
            // may still decline the swap, exports from a copy.
            let source_db = if gate.is_some() {
                copy_payload(&dir, &source_dir)?
            } else {
                live_db.clone()
            };

            // Phase 1: open source DB, capture pre-compact fingerprints, EXPORT DATABASE.
            let (pre_tables, pre_fingerprints, expected_registered) = {
                let source = Database::new(&source_db, SystemConfig::default())
                    .map_err(|e| GitCortexError::Store(format!("open db for compact: {e}")))?;
                let conn = Connection::new(&source)
                    .map_err(|e| GitCortexError::Store(format!("connect db for compact: {e}")))?;

                let pre_tables = db_schema::list_branch_table_keys(&conn)?;
                let pre_table_set: HashSet<&str> = pre_tables.iter().map(String::as_str).collect();
                let registry = meta::read_branch_registry(repo_id)?;
                let expected_registered: Vec<String> = registry
                    .into_iter()
                    .map(|e| e.key)
                    .filter(|k| pre_table_set.contains(k.as_str()))
                    .collect();
                let pre_fingerprints = compute_db_fingerprints(&conn, &pre_tables)?;

                let export_escaped = esc(&export_dir.to_string_lossy());
                conn.query(&format!("EXPORT DATABASE '{export_escaped}'"))
                    .map_err(|e| GitCortexError::Store(format!("compact export database: {e}")))?;

                (pre_tables, pre_fingerprints, expected_registered)
            };
            // Source DB handle is dropped here before signaling Exported.
            remove_dir_if_exists(&source_dir)?;
            on_phase(CompactPhase::Exported)?;

            // Phase 2: IMPORT DATABASE into staging/graph.kuzu, then drop handle.
            {
                let staged = Database::new(&staged_db, SystemConfig::default()).map_err(|e| {
                    GitCortexError::Store(format!("create staged db for compact: {e}"))
                })?;
                let conn = Connection::new(&staged).map_err(|e| {
                    GitCortexError::Store(format!("connect staged db for compact: {e}"))
                })?;
                let export_escaped = esc(&export_dir.to_string_lossy());
                conn.query(&format!("IMPORT DATABASE '{export_escaped}'"))
                    .map_err(|e| GitCortexError::Store(format!("compact import database: {e}")))?;
            }
            // Staged DB handle is dropped here before moving files.
            on_phase(CompactPhase::Imported)?;

            // Recovery keeps any present live graph, so a gated run must only
            // publish a graph already verified and sealed in staging.
            let sealed = match gate {
                Some(gate) => {
                    remove_dir_if_exists(&export_dir)?;
                    // Refuse unexpected artifacts before Kuzu can replay them.
                    require_self_contained(&staging)?;
                    verify_and_checkpoint_staged(
                        &staged_db,
                        &pre_tables,
                        &expected_registered,
                        &pre_fingerprints,
                    )?;
                    require_self_contained(&staging)?;
                    verify_db_at(
                        &staged_db,
                        SystemConfig::default().read_only(true),
                        &pre_tables,
                        &expected_registered,
                        &pre_fingerprints,
                    )?;
                    require_self_contained(&staging)?;
                    if !gate.allows(&dir, &staging)? {
                        declined = true;
                        return Ok(());
                    }
                    true
                }
                None => false,
            };

            // Phase 3: rename live payload aside to graph.kuzu.pre-compact-<ts>{,.wal}.
            fs::rename(&live_db, &bak_db)?;
            old_moved_aside = true;
            if live_wal.exists() {
                fs::rename(&live_wal, &bak_wal)?;
            }
            on_phase(CompactPhase::OldMovedAside)?;

            // Phase 4: rename staged payload into live position.
            fs::rename(&staged_db, &live_db)?;
            new_in_place = true;
            if !sealed && staged_wal.exists() {
                fs::rename(&staged_wal, &live_wal)?;
            }
            on_phase(CompactPhase::NewInPlace)?;

            // Phase 5: reopen live payload and verify schema version, registry keys,
            // table set, and per-branch structural fingerprints.
            {
                let post_schema = branch::read_schema_version(repo_id);
                if post_schema != SCHEMA_VERSION {
                    return Err(GitCortexError::Store(format!(
                        "compact verification failed: schema version {post_schema} != {SCHEMA_VERSION}"
                    )));
                }
                let reopened = Database::new(&live_db, SystemConfig::default()).map_err(|e| {
                    GitCortexError::Store(format!("reopen compacted db for verification: {e}"))
                })?;
                let conn = Connection::new(&reopened).map_err(|e| {
                    GitCortexError::Store(format!("connect compacted db for verification: {e}"))
                })?;
                verify_compacted(&conn, &pre_tables, &expected_registered, &pre_fingerprints)?;
            }
            on_phase(CompactPhase::Verified)?;

            Ok(())
        })();

        if let Err(err) = outcome {
            // Best-effort rollback to the untouched pre-compact payload and clean up
            // staging artifacts so the store remains openable with zero Unknown files.
            if new_in_place {
                let _ = remove_if_exists(&live_db);
                let _ = remove_if_exists(&live_wal);
            }
            if old_moved_aside {
                if bak_db.exists() {
                    let _ = fs::rename(&bak_db, &live_db);
                }
                if bak_wal.exists() {
                    let _ = fs::rename(&bak_wal, &live_wal);
                }
            }
            let _ = remove_dir_if_exists(&staging);
            return Err(err);
        }
        if declined {
            remove_dir_if_exists(&staging)?;
            return Ok(None);
        }

        // Verification succeeded: delete pre-compact backup and staging dir.
        remove_if_exists(&bak_db)?;
        remove_if_exists(&bak_wal)?;
        remove_dir_if_exists(&staging)?;

        let after = match gate {
            Some(_) => reclaim::allocated_bytes_in_dir(&dir)?,
            None => payload_size_bytes(&dir),
        };
        Ok(Some(CompactReport { before, after }))
    }
}
