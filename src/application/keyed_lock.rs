use std::{
    borrow::Borrow,
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Weak},
};

use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

const KEYED_LOCK_PRUNE_THRESHOLD: usize = 256;

/// Per-key asynchronous mutex registry backed by weak references.
///
/// Concurrent callers for the same key serialize on one shared mutex while distinct keys proceed
/// independently. Once all guards for a key drop, the entry becomes eligible for pruning so the map
/// stays bounded over long server uptimes.
pub(crate) struct KeyedAsyncLocks<K> {
    locks: Arc<AsyncMutex<HashMap<K, Weak<AsyncMutex<()>>>>>,
}

impl<K> Clone for KeyedAsyncLocks<K> {
    fn clone(&self) -> Self {
        Self {
            locks: Arc::clone(&self.locks),
        }
    }
}

impl<K> Default for KeyedAsyncLocks<K> {
    fn default() -> Self {
        Self::new()
    }
}

impl<K> KeyedAsyncLocks<K> {
    pub(crate) fn new() -> Self {
        Self {
            locks: Arc::new(AsyncMutex::new(HashMap::new())),
        }
    }

    pub(crate) async fn lock_for<Q>(&self, key: &Q) -> Arc<AsyncMutex<()>>
    where
        K: Eq + Hash + Borrow<Q>,
        Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    {
        let mut locks = self.locks.lock().await;
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        if locks.len() >= KEYED_LOCK_PRUNE_THRESHOLD {
            locks.retain(|_, lock| lock.strong_count() > 0);
            if locks.capacity() > KEYED_LOCK_PRUNE_THRESHOLD * 4
                && locks.len() <= KEYED_LOCK_PRUNE_THRESHOLD
            {
                locks.shrink_to(KEYED_LOCK_PRUNE_THRESHOLD);
            }
        }
        let lock = Arc::new(AsyncMutex::new(()));
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }

    pub(crate) async fn acquire<Q>(&self, key: &Q) -> OwnedMutexGuard<()>
    where
        K: Eq + Hash + Borrow<Q>,
        Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    {
        self.lock_for(key).await.lock_owned().await
    }

    #[cfg(test)]
    pub(crate) async fn len(&self) -> usize {
        self.locks.lock().await.len()
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, path::PathBuf, sync::Arc};

    use super::{KEYED_LOCK_PRUNE_THRESHOLD, KeyedAsyncLocks};

    #[tokio::test]
    async fn keyed_locks_share_mutex_for_same_key_and_separate_distinct_keys() {
        let locks = KeyedAsyncLocks::<String>::new();
        let a1 = locks.lock_for("item-1").await;
        let a2 = locks.lock_for("item-1").await;
        let b = locks.lock_for("item-2").await;

        assert!(Arc::ptr_eq(&a1, &a2));
        assert!(!Arc::ptr_eq(&a1, &b));
    }

    #[tokio::test]
    async fn keyed_locks_support_path_keys_and_prune_dropped_entries() {
        let locks = KeyedAsyncLocks::<PathBuf>::new();
        let active = locks.lock_for(Path::new("keep.nfo")).await;

        for index in 0..(KEYED_LOCK_PRUNE_THRESHOLD + 64) {
            let path = PathBuf::from(format!("ephemeral-{index}.nfo"));
            let _guard = locks.acquire(&path).await;
        }

        assert!(locks.len().await <= KEYED_LOCK_PRUNE_THRESHOLD);
        let still_active = locks.lock_for(Path::new("keep.nfo")).await;
        assert!(Arc::ptr_eq(&active, &still_active));
    }
}
