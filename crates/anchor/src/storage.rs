use geekofio_audit::Head;

use crate::StorageError;

/// Write-once storage for anchored heads. No stored head is ever replaced or removed.
pub trait AnchorStore: Sync {
    /// Excludes other runs until dropped. [`AnchorStore::list`] and [`AnchorStore::add`]
    /// refuse a lock that another store gave out.
    type Lock: Send + Sync;

    /// Fails at once with [`StorageError::Busy`] if another run holds the lock.
    fn lock(&self) -> impl Future<Output = Result<Self::Lock, StorageError>> + Send;

    /// The heads that a dead run had not finished adding, and that taking `lock` stored.
    fn recovered<'a>(&self, lock: &'a Self::Lock) -> &'a [Head];

    /// Every anchored head, oldest first. An entry that cannot be read back is an error for
    /// the whole list: it is never left out.
    fn list(
        &self,
        lock: &Self::Lock,
    ) -> impl Future<Output = Result<Vec<Head>, StorageError>> + Send;

    /// Adds `head`, and returns only once it would survive a crash. Fails if a different
    /// head of the same count is already stored; adding a stored head again succeeds.
    fn add(
        &self,
        lock: &Self::Lock,
        head: &Head,
    ) -> impl Future<Output = Result<(), StorageError>> + Send;
}
