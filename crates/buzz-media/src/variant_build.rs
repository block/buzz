//! Limits on building image variants in one relay process: a few builds run
//! at once, and each variant has at most one build in progress.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{watch, Semaphore, SemaphorePermit};

/// Concurrent variant builds per relay process. A build holds a full-size
/// decode in memory, so excess requests are turned away instead of waiting.
pub static VARIANT_BUILDS: Semaphore = Semaphore::const_new(2);

/// Variants being built in this process, by storage key. A [`Build`]'s sender
/// never sends: its receivers learn that the build ended when it drops.
static BUILDING: LazyLock<Mutex<HashMap<String, watch::Receiver<()>>>> =
    LazyLock::new(Default::default);

/// How long a request waits for a build of the variant it asked for.
const WAIT: Duration = Duration::from_secs(5);

/// A build slot and the sole right to build one variant, held until dropped.
pub struct Build {
    key: String,
    _done: watch::Sender<()>,
    _slot: SemaphorePermit<'static>,
}

/// A build of the same variant that someone else holds.
pub struct InProgress(watch::Receiver<()>);

pub enum Start {
    Started(Build),
    InProgress(InProgress),
    /// Every build slot is taken.
    Busy,
}

/// Start building the variant stored at `key`.
pub fn start(key: String) -> Start {
    let mut building = BUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(done) = building.get(&key) {
        return Start::InProgress(InProgress(done.clone()));
    }
    let Ok(slot) = VARIANT_BUILDS.try_acquire() else {
        return Start::Busy;
    };
    let (done, receiver) = watch::channel(());
    building.insert(key.clone(), receiver);
    Start::Started(Build {
        key,
        _done: done,
        _slot: slot,
    })
}

impl InProgress {
    /// Whether the build ended, successfully or not, within [`WAIT`].
    pub async fn finished(mut self) -> bool {
        // `changed` errs once the build's sender drops, which is the only way
        // it returns.
        tokio::time::timeout(WAIT, self.0.changed()).await.is_ok()
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        // Runs before `_done` drops, so a waiter that wakes can start again.
        BUILDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(variant: &str) -> String {
        format!("{}.{variant}.webp", uuid::Uuid::new_v4())
    }

    #[tokio::test]
    async fn a_second_start_waits_for_the_first_and_can_start_after_it() {
        let key = key("medium");
        let Start::Started(first) = start(key.clone()) else {
            panic!("first start");
        };
        let Start::InProgress(waiting) = start(key.clone()) else {
            panic!("a second start of the same key must wait");
        };
        let waiter = tokio::spawn(waiting.finished());
        drop(first);
        assert!(waiter.await.unwrap(), "waiter sees the build end");
        assert!(matches!(start(key), Start::Started(_)), "key is free again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_gives_up_after_the_wait() {
        let key = key("emoji");
        let _held = start(key.clone());
        let Start::InProgress(waiting) = start(key) else {
            panic!("second start must wait");
        };
        assert!(!waiting.finished().await);
    }
}
