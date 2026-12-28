use geekofio_audit::Head;

use crate::StorageError;

/// Write-once storage for anchored heads. Nothing in it is ever replaced or removed.
pub trait AnchorStore {
    /// Every anchored head, oldest first. An entry that cannot be read back is an error for
    /// the whole list: it is never left out.
    fn list(&self) -> impl Future<Output = Result<Vec<Head>, StorageError>> + Send;

    /// Adds `head`, and returns only once it would survive a crash. Fails if a different
    /// head of the same count is already stored; adding a stored head again succeeds.
    fn add(&self, head: &Head) -> impl Future<Output = Result<(), StorageError>> + Send;
}
