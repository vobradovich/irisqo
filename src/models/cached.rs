//! Results of a read of the database served again for a while: whatever the number of requests,
//! this process reads once per key and period.

use std::{
    collections::HashMap,
    fmt,
    hash::Hash,
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use super::Error;

/// A failure is served no longer than this by default: the `Retry-After` of [`Error::Unavailable`].
const FAILED_FRESH: Duration = Duration::from_secs(1);
/// Keys come from requests: more than this and the oldest result makes room.
const KEYS_MAX: usize = 256;

struct Read<V> {
    at: Instant,
    /// None: the read failed. Remembered too, or the requests that waited would each run into the
    /// same deadline, one after the other.
    value: Option<Arc<V>>,
}

/// Locked while its value is read: the requests that come meanwhile wait for that read.
type Slot<V> = Arc<tokio::sync::Mutex<Option<Read<V>>>>;

pub struct Cached<K, V> {
    fresh: Duration,
    failed_fresh: Duration,
    slots: Mutex<HashMap<K, Slot<V>>>,
}

impl<K, V> fmt::Debug for Cached<K, V> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cached")
            .field("fresh", &self.fresh)
            .finish_non_exhaustive()
    }
}

impl<K: Eq + Hash + Clone, V> Cached<K, V> {
    /// A result is served for `fresh` from the end of its read, a failure for a second at most.
    pub fn new(fresh: Duration) -> Self {
        Cached {
            fresh,
            failed_fresh: fresh.min(FAILED_FRESH),
            slots: Mutex::default(),
        }
    }

    /// A failure is served as long as a result: for a costly read that would fail again, and no
    /// answer of the API with its `Retry-After`.
    #[must_use]
    pub fn keep_failures(mut self) -> Self {
        self.failed_fresh = self.fresh;
        self
    }

    /// The result of `key`, by `read` unless a fresh one is there; `read` runs only then.
    ///
    /// # Errors
    /// [`Error::Unavailable`] when the read failed, now or a moment ago.
    pub async fn get(
        &self,
        key: K,
        read: impl Future<Output = Result<V, Error>>,
    ) -> Result<Arc<V>, Error> {
        let slot = self.slot(key);
        let mut last = slot.lock().await;
        if let Some(Read { at, value }) = last.as_ref() {
            let fresh = match value {
                Some(_) => self.fresh,
                None => self.failed_fresh,
            };
            if at.elapsed() < fresh {
                return value.clone().ok_or(Error::Unavailable);
            }
        }
        let value = match read.await {
            Ok(value) => Some(Arc::new(value)),
            // logged by the read it is made of
            Err(Error::Unavailable) => None,
            Err(err) => {
                tracing::error!("cached read failed: {err:?}");
                None
            }
        };
        *last = Some(Read {
            at: Instant::now(),
            value: value.clone(),
        });
        value.ok_or(Error::Unavailable)
    }

    fn slot(&self, key: K) -> Slot<V> {
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        if !slots.contains_key(&key) {
            self.make_room(&mut slots);
        }
        Arc::clone(slots.entry(key).or_default())
    }

    /// Drops the results past their time, or the periods that move with the clock pile up, and past
    /// `KEYS_MAX` the oldest one; never one a request holds.
    fn make_room(&self, slots: &mut HashMap<K, Slot<V>>) {
        // the map alone holds it, so nobody has it locked
        let idle_since = |slot: &Slot<V>| {
            if Arc::strong_count(slot) > 1 {
                return None;
            }
            // no result: the request that made it was dropped
            let read_at = slot.try_lock().ok()?.as_ref().map(|read| read.at);
            Some(read_at)
        };
        slots.retain(|_, slot| match idle_since(slot) {
            Some(read_at) => read_at.is_some_and(|at| at.elapsed() < self.fresh),
            None => true,
        });
        if slots.len() >= KEYS_MAX {
            let oldest = slots
                .iter()
                .filter_map(|(key, slot)| idle_since(slot).map(|at| (at, key)))
                .min_by_key(|(at, _)| *at)
                .map(|(_, key)| key.clone());
            if let Some(key) = oldest {
                slots.remove(&key);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    const LONG: Duration = Duration::from_secs(3600);

    #[tokio::test]
    async fn concurrent_gets_of_a_key_read_once() {
        let cached = Cached::new(LONG);
        let reads = AtomicUsize::new(0);
        let get = |key| {
            cached.get(key, async {
                tokio::task::yield_now().await;
                Ok(reads.fetch_add(1, Ordering::Relaxed))
            })
        };
        let (a, b, other) = tokio::join!(get(1), get(1), get(2));
        let (a, b, other) = (a.expect("a"), b.expect("b"), other.expect("other"));
        assert_eq!(a, b, "the same read");
        assert_ne!(a, other, "a key of its own");
        assert_eq!(reads.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn get_past_fresh_reads_again() {
        let cached = Cached::new(Duration::ZERO);
        assert_eq!(*cached.get((), async { Ok(1) }).await.expect("first"), 1);
        assert_eq!(*cached.get((), async { Ok(2) }).await.expect("second"), 2);
    }

    #[tokio::test]
    async fn failed_read_is_remembered() {
        let cached = Cached::new(LONG);
        let failed = cached.get((), async { Err(Error::DbDeadline) }).await;
        assert!(matches!(failed, Err(Error::Unavailable)));
        let again = cached.get((), async { Ok(1) }).await;
        assert!(matches!(again, Err(Error::Unavailable)), "not read");
    }

    #[tokio::test]
    async fn failed_read_is_repeated_after_second_unless_kept() {
        let (short, kept) = (Cached::new(LONG), Cached::new(LONG).keep_failures());
        for cached in [&short, &kept] {
            let failed = cached.get((), async { Err(Error::DbDeadline) }).await;
            assert!(failed.is_err());
        }
        tokio::time::sleep(FAILED_FRESH).await;
        assert!(short.get((), async { Ok(1) }).await.is_ok(), "read again");
        assert!(kept.get((), async { Ok(1) }).await.is_err(), "kept");
    }

    #[tokio::test]
    async fn dropped_read_leaves_key_free() {
        let cached = Cached::new(LONG);
        let stuck = cached.get((), std::future::pending());
        assert!(
            tokio::time::timeout(Duration::from_millis(1), stuck)
                .await
                .is_err()
        );
        assert_eq!(*cached.get((), async { Ok(1) }).await.expect("read"), 1);
    }

    #[tokio::test]
    async fn new_key_past_limit_drops_oldest() {
        let cached = Cached::new(LONG);
        for key in 0..=KEYS_MAX {
            cached.get(key, async { Ok(0) }).await.expect("read");
        }
        assert_eq!(cached.slots.lock().expect("slots").len(), KEYS_MAX);
        let value = |key| cached.get(key, async { Ok(1) });
        assert_eq!(*value(KEYS_MAX).await.expect("newest"), 0, "kept");
        assert_eq!(*value(0).await.expect("oldest"), 1, "read again");
    }
}
