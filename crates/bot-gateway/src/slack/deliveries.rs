//! One delivery of a Slack post at a time: a mention in a channel comes twice, as `app_mention` and as `message`, and
//! the second must find what the first one did.
use crate::bounded::Bounded;
use std::{
    hash::{BuildHasher, RandomState},
    sync::Mutex,
};
use tokio::sync::{Mutex as Lane, MutexGuard};

/// Enough that unrelated posts rarely wait for each other.
const LANES: usize = 64;
const REMEMBERED: usize = 1_024;

pub(super) struct Deliveries {
    hasher: RandomState,
    lanes: [Lane<()>; LANES],
    stopped: Mutex<Bounded<String>>,
}

impl Default for Deliveries {
    fn default() -> Self {
        Self {
            hasher: RandomState::new(),
            lanes: std::array::from_fn(|_| Lane::new(())),
            stopped: Mutex::new(Bounded::new(REMEMBERED)),
        }
    }
}

impl Deliveries {
    /// Waits for other deliveries of `post` and holds back later ones until the guard is dropped.
    pub(super) async fn enter(&self, post: &str) -> MutexGuard<'_, ()> {
        let lane = self.hasher.hash_one(post) % LANES as u64;
        self.lanes[lane as usize].lock().await
    }

    /// A stop word that already stopped something is not a request when it comes again.
    pub(super) fn has_stopped(&self, post: &str) -> bool {
        self.stopped().contains(&post.to_owned())
    }

    pub(super) fn note_stop(&self, post: &str) {
        self.stopped().insert(post.to_owned());
    }

    fn stopped(&self) -> std::sync::MutexGuard<'_, Bounded<String>> {
        self.stopped.lock().unwrap_or_else(|e| e.into_inner())
    }
}
