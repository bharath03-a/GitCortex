//! One observation of the checkout, shared by every step of a readiness check.
use std::{
    path::Path,
    sync::{Mutex, MutexGuard, PoisonError},
};

use tokio::time::Instant;

use super::watcher::{head_key, resolve_checkout, BranchCache, HeadKey};

const READ_ATTEMPTS: usize = 3;

#[derive(Debug, Clone)]
pub(crate) struct Checkout {
    /// Graph key: the short name git gives HEAD.
    pub(crate) branch: String,
    /// Full commit ID; `None` while HEAD is unborn or its object is missing.
    pub(crate) head: Option<String>,
    key: HeadKey,
}

impl Checkout {
    fn new(key: HeadKey, branch: String) -> Self {
        Self {
            branch,
            head: key.head.map(|oid| oid.to_string()),
            key,
        }
    }

    pub(crate) fn read(root: &Path) -> Option<Self> {
        (0..READ_ATTEMPTS)
            .find_map(|_| resolve_checkout(root))
            .map(|(key, state)| Self::new(key, state.branch))
    }

    /// Git shortens the checked-out `main` to `heads/main` when a tag shares
    /// its name, so the full ref is compared as well.
    pub(crate) fn is(&self, branch: &str) -> bool {
        self.branch == branch
            || self
                .key
                .symbolic
                .as_deref()
                .and_then(|name| name.strip_prefix(b"refs/heads/"))
                == Some(branch.as_bytes())
    }

    pub(crate) fn is_current(&self, root: &Path) -> bool {
        head_key(root)
            .is_some_and(|now| now.symbolic == self.key.symbolic && now.head == self.key.head)
    }
}

/// Remembers only the short branch name. HEAD is read again on every use. A
/// name that no file stamp covers, such as a detached one, is not remembered.
#[derive(Default)]
pub(crate) struct CheckoutCache(Mutex<BranchCache>);

impl CheckoutCache {
    pub(crate) fn read(&self, root: &Path) -> Option<Checkout> {
        let now = Instant::now();
        let key = head_key(root)?;
        if let Some(branch) = self.lock().get(&key, now).map(str::to_owned) {
            return Some(Checkout::new(key, branch));
        }
        let checkout = Checkout::read(root);
        self.lock().entry = checkout
            .as_ref()
            .filter(|found| found.key.namespace.is_some())
            .map(|found| (found.key.clone(), found.branch.clone(), now));
        checkout
    }

    /// A scope that is not the checkout is answered from its commit alone, so
    /// a remembered name must not decide that: ask git again.
    pub(crate) fn read_for(&self, root: &Path, scopes: &[String]) -> Option<Checkout> {
        let checkout = self.read(root)?;
        if scopes.iter().all(|scope| *scope == checkout.branch) {
            return Some(checkout);
        }
        Checkout::read(root)
    }

    fn lock(&self) -> MutexGuard<'_, BranchCache> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    #[cfg(test)]
    pub(crate) fn poison(&self, root: &Path, branch: &str) {
        let key = head_key(root).expect("head");
        self.lock().entry = Some((key, branch.to_owned(), Instant::now()));
    }
}
