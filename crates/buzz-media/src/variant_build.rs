//! Limits on building image variants in one relay process: a few builds run
//! at once, and each variant has at most one build in progress.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{watch, Semaphore, SemaphorePermit};

/// Concurrent variant builds per relay process. A build holds a full-size
/// decode in memory, so excess requests are turned away instead of waiting.
pub static VARIANT_BUILDS: Semaphore = Semaphore::const_new(2);

/// Variants being built in this process, by storage key, each with what its
/// build reported.
static BUILDING: LazyLock<Mutex<HashMap<String, watch::Receiver<State>>>> =
    LazyLock::new(Default::default);

/// How long a request waits for a build of the variant it asked for.
const WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq)]
enum State {
    Building,
    Stored,
    Failed,
}

/// The sole right to build one variant, and a build slot unless the build is
/// small enough to run without one, held until dropped. Dropped without
/// [`Build::stored`] or [`Build::failed`], it is abandoned.
pub struct Build {
    key: String,
    // Fields drop in order: the slot is free before dropping `state` wakes
    // waiters of an abandoned build, so the one that builds again isn't
    // turned away as busy.
    _slot: Option<SemaphorePermit<'static>>,
    state: watch::Sender<State>,
}

/// A build of the same variant that someone else holds.
pub struct InProgress(watch::Receiver<State>);

/// The outcome of [`start`]: at most one build of a variant runs at a time,
/// and nobody waits for a build slot.
pub enum Start {
    /// The caller owns the build and must report its result on the [`Build`].
    Started(Build),
    /// Another caller is building this variant; [`InProgress::wait`] for it.
    InProgress(InProgress),
    /// Every build slot is taken.
    Busy,
}

/// How a build that a request waited for ended.
#[derive(Debug, PartialEq)]
pub enum Waited {
    /// The variant is in storage.
    Stored,
    /// The original can't make this variant; building again would fail too.
    Failed,
    /// The build ended without a result, such as a request that went away or
    /// a transient storage error, so the variant can be built again.
    Abandoned,
    /// Still building after [`WAIT`].
    TimedOut,
}

/// Start building the variant stored at `key`.
pub fn start(key: String) -> Start {
    let mut building = BUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(state) = building.get(&key) {
        return Start::InProgress(InProgress(state.clone()));
    }
    let Ok(slot) = VARIANT_BUILDS.try_acquire() else {
        return Start::Busy;
    };
    Start::Started(insert(&mut building, key, Some(slot)))
}

/// Start building the variant stored at `key` without a build slot, for a
/// build that never holds a full-size decode.
pub fn claim(key: String) -> Result<Build, InProgress> {
    let mut building = BUILDING.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(state) = building.get(&key) {
        return Err(InProgress(state.clone()));
    }
    Ok(insert(&mut building, key, None))
}

fn insert(
    building: &mut HashMap<String, watch::Receiver<State>>,
    key: String,
    slot: Option<SemaphorePermit<'static>>,
) -> Build {
    let (state, receiver) = watch::channel(State::Building);
    building.insert(key.clone(), receiver);
    Build {
        key,
        state,
        _slot: slot,
    }
}

impl Build {
    /// The variant is in storage.
    pub fn stored(self) {
        self.state.send_replace(State::Stored);
    }

    /// The original can't make this variant.
    pub fn failed(self) {
        self.state.send_replace(State::Failed);
    }
}

impl InProgress {
    /// Wait up to [`WAIT`] for the build to end.
    pub async fn wait(mut self) -> Waited {
        let ended = self.0.wait_for(|state| *state != State::Building);
        match tokio::time::timeout(WAIT, ended).await {
            Err(_) => Waited::TimedOut,
            Ok(Err(_)) => Waited::Abandoned,
            Ok(Ok(state)) if *state == State::Stored => Waited::Stored,
            Ok(Ok(_)) => Waited::Failed,
        }
    }
}

impl Drop for Build {
    fn drop(&mut self) {
        // Runs before `state` drops, so a waiter that wakes can start again.
        BUILDING
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

/// Held by tests that take build slots, so tests running in parallel never
/// find every slot taken.
#[cfg(test)]
pub(crate) static SLOTS_IN_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
mod tests {
    use super::*;

    fn key(variant: &str) -> String {
        format!("{}.{variant}.webp", uuid::Uuid::new_v4())
    }

    fn started(key: &str) -> Build {
        let Start::Started(build) = start(key.to_owned()) else {
            panic!("nothing else builds {key}");
        };
        build
    }

    #[tokio::test]
    async fn a_waiter_learns_how_the_build_ended() {
        let _slots = SLOTS_IN_TESTS.lock().await;
        let ends: [(fn(Build), Waited); 3] = [
            (Build::stored, Waited::Stored),
            (Build::failed, Waited::Failed),
            (drop, Waited::Abandoned),
        ];
        for (end, want) in ends {
            let key = key("medium");
            let build = started(&key);
            let Start::InProgress(waiting) = start(key.clone()) else {
                panic!("a second start of the same key must wait");
            };
            let waiter = tokio::spawn(waiting.wait());
            end(build);
            assert_eq!(waiter.await.unwrap(), want);
            assert!(matches!(start(key), Start::Started(_)), "key is free again");
        }
    }

    #[tokio::test]
    async fn a_claim_excludes_other_builds_of_its_key() {
        let key = key("thumb");
        let Ok(claimed) = claim(key.clone()) else {
            panic!("first claim");
        };
        assert!(matches!(start(key.clone()), Start::InProgress(_)));
        assert!(claim(key.clone()).is_err(), "one build per key");
        drop(claimed);
        assert!(claim(key).is_ok(), "key is free again");
    }

    #[tokio::test(start_paused = true)]
    async fn a_waiter_gives_up_after_the_wait() {
        let _slots = SLOTS_IN_TESTS.lock().await;
        let key = key("emoji");
        let _held = start(key.clone());
        let Start::InProgress(waiting) = start(key) else {
            panic!("second start must wait");
        };
        assert_eq!(waiting.wait().await, Waited::TimedOut);
    }
}
