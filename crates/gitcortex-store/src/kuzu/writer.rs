//! Write-side Kuzu connection that caches prepared statements by query text.
//!
//! Kuzu caches a prepared statement's parse in the connection that prepared
//! it and re-binds and re-plans on every execute, so a cached statement never
//! goes stale after DDL; reuse only pays off on a connection that outlives one
//! `apply_diff`. Kuzu never frees a connection's prepared statements, so the
//! cache is kept for the connection's life and dropped only by replacing it.
//! The store keeps one [`Writer`] in a [`WriterCell`] next to its `Database`;
//! reads keep fresh connections so they never see an open write transaction.

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard, PoisonError,
    },
};

use gitcortex_core::error::{GitCortexError, Result};
use kuzu::{Connection, Database, LogicalType, PreparedStatement, QueryResult, Value};

self_cell::self_cell!(
    /// The store's `Database` plus the persistent [`Writer`] borrowing it.
    pub(super) struct WriterCell {
        owner: Database,
        #[not_covariant]
        dependent: Writer,
    }
);

struct CachedStatement(PreparedStatement);

// SAFETY: a PreparedStatement is an owned C++ heap object with no thread
// affinity. It is only reached through the Writer's Mutex and executed on the
// Connection that kuzu itself declares Send + Sync.
unsafe impl Send for CachedStatement {}

pub(super) struct Writer<'db> {
    // Declared before `conn` so statements drop before the connection whose
    // statement cache they refer to.
    stmts: Mutex<HashMap<String, CachedStatement>>,
    conn: Connection<'db>,
    in_txn: AtomicBool,
    broken: AtomicBool,
}

impl<'db> Writer<'db> {
    pub(super) fn new(conn: Connection<'db>) -> Self {
        Self {
            stmts: Mutex::new(HashMap::new()),
            conn,
            in_txn: AtomicBool::new(false),
            broken: AtomicBool::new(false),
        }
    }

    /// The store's persistent writer: incremental batches are small, and
    /// Kuzu's default all-core pool costs more CPU in scheduling than it
    /// saves in wall time.
    pub(super) fn persistent(db: &'db Database) -> Result<Self> {
        let mut conn = Connection::new(db)
            .map_err(|e| GitCortexError::Store(format!("open writer connection: {e}")))?;
        conn.set_max_num_threads_for_exec(1);
        Ok(Self::new(conn))
    }

    pub(super) fn conn(&self) -> &Connection<'db> {
        &self.conn
    }

    fn stmts(&self) -> MutexGuard<'_, HashMap<String, CachedStatement>> {
        self.stmts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Execute `query` with `params`, preparing it on first use. Table names
    /// are formatted into `query`; data must travel as `$params`.
    pub(super) fn execute(
        &self,
        query: &str,
        params: Vec<(&str, Value)>,
        ctx: &str,
    ) -> Result<QueryResult<'db>> {
        let mut stmts = self.stmts();
        if !stmts.contains_key(query) {
            let stmt = self
                .conn
                .prepare(query)
                .map_err(|e| GitCortexError::Store(format!("{ctx}: {e}")))?;
            stmts.insert(query.to_owned(), CachedStatement(stmt));
        }
        let stmt = stmts
            .get_mut(query)
            .ok_or_else(|| GitCortexError::Store(format!("{ctx}: statement cache miss")))?;
        self.conn
            .execute(&mut stmt.0, params)
            .map_err(|e| GitCortexError::Store(format!("{ctx}: {e}")))
    }

    pub(super) fn begin(&self, ctx: &str) -> Result<()> {
        // Kuzu enters manual mode before starting the transaction and does not
        // reset it when the start fails, so the connection is unusable after.
        self.conn.query("BEGIN TRANSACTION").map_err(|e| {
            self.broken.store(true, Ordering::Relaxed);
            GitCortexError::Store(format!("{ctx}: {e}"))
        })?;
        self.in_txn.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub(super) fn commit(&self, ctx: &str) -> Result<()> {
        self.conn
            .query("COMMIT")
            .map_err(|e| GitCortexError::Store(format!("{ctx}: {e}")))?;
        self.in_txn.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// Return the connection to auto-commit mode after a failed apply. Kuzu
    /// already rolls back when a statement fails during execution, so "no
    /// active transaction" counts as success; any other ROLLBACK failure
    /// marks the writer for replacement.
    pub(super) fn recover_after_error(&self) {
        if !self.in_txn.swap(false, Ordering::Relaxed) {
            return;
        }
        if let Err(error) = self.conn.query("ROLLBACK") {
            let detail = error.to_string();
            if !detail.contains("No active transaction") {
                tracing::warn!("writer rollback failed; reopening connection: {detail}");
                self.broken.store(true, Ordering::Relaxed);
            }
        }
    }

    pub(super) fn is_broken(&self) -> bool {
        self.broken.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(super) fn cached_statements(&self) -> usize {
        self.stmts().len()
    }
}

pub(super) fn s(value: impl Into<String>) -> Value {
    Value::String(value.into())
}

pub(super) fn str_list<I, S>(items: I) -> Value
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    Value::List(
        LogicalType::String,
        items.into_iter().map(|item| s(item)).collect(),
    )
}

/// `STRUCT(...)[]` parameter for `UNWIND $rows AS r`. Each row's values must
/// follow `fields` order; Kuzu rejects a struct type that does not match.
pub(super) fn struct_rows(fields: &[(&str, LogicalType)], rows: Vec<Vec<Value>>) -> Value {
    let row_type = LogicalType::Struct {
        fields: fields
            .iter()
            .map(|(name, ty)| ((*name).to_owned(), ty.clone()))
            .collect(),
    };
    let values = rows
        .into_iter()
        .map(|row| {
            Value::Struct(
                fields
                    .iter()
                    .map(|(name, _)| (*name).to_owned())
                    .zip(row)
                    .collect(),
            )
        })
        .collect();
    Value::List(row_type, values)
}
