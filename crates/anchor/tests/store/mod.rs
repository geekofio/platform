//! One read or write, each under its own lock.

use geekofio_anchor::{AnchorStore, Directory, StorageError};
use geekofio_audit::Head;

pub async fn list(store: &Directory) -> Result<Vec<Head>, StorageError> {
    let lock = store.lock().await?;
    store.list(&lock).await
}

pub async fn add(store: &Directory, head: &Head) -> Result<(), StorageError> {
    let lock = store.lock().await?;
    store.add(&lock, head).await
}
