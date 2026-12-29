/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::sync::{Arc, Mutex};

use storage_traits::StorageThreads;

/// Shared by the constellation and the embedder's site data manager. A normal
/// browsing session need not open a second database or run four extra workers.
#[derive(Clone)]
pub struct PrivateStorage(Arc<Mutex<State>>);

enum State {
    Pending(Box<dyn FnOnce() -> StorageThreads + Send>),
    Running(StorageThreads),
    Closed,
}

impl PrivateStorage {
    pub fn new(start: impl FnOnce() -> StorageThreads + Send + 'static) -> Self {
        Self(Arc::new(Mutex::new(State::Pending(Box::new(start)))))
    }

    /// Only acquire the lock when creating an event loop or accessing site
    /// data. Script operations use the resulting channels directly.
    pub fn get(&self) -> Option<StorageThreads> {
        let mut state = self.0.lock().expect("Private storage lock poisoned");
        match &*state {
            State::Running(threads) => return Some(threads.clone()),
            State::Closed => return None,
            State::Pending(_) => {},
        }
        let State::Pending(start) = std::mem::replace(&mut *state, State::Closed) else {
            unreachable!()
        };
        let threads = start();
        *state = State::Running(threads.clone());
        Some(threads)
    }

    /// Prevent late site data requests from starting workers during teardown.
    pub(crate) fn close(&self) -> Option<StorageThreads> {
        let mut state = self.0.lock().expect("Private storage lock poisoned");
        match std::mem::replace(&mut *state, State::Closed) {
            State::Running(threads) => Some(threads),
            State::Pending(_) | State::Closed => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use servo_base::generic_channel::channel;

    use super::*;

    fn storage(starts: Arc<AtomicUsize>) -> PrivateStorage {
        PrivateStorage::new(move || {
            starts.fetch_add(1, Ordering::SeqCst);
            StorageThreads::new(
                channel().expect("client channel").0,
                channel().expect("IndexedDB channel").0,
                channel().expect("web channel").0,
                channel().expect("cache channel").0,
            )
        })
    }

    #[test]
    fn shutdown_skips_unused_private_storage() {
        let starts = Arc::new(AtomicUsize::new(0));
        let private = storage(starts.clone());
        let embedder = private.clone();
        assert!(private.close().is_none());
        assert!(embedder.get().is_none());
        assert_eq!(starts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn simultaneous_requests_share_one_group_and_one_shutdown() {
        let starts = Arc::new(AtomicUsize::new(0));
        let private = storage(starts.clone());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let handle = private.clone();
                scope.spawn(move || assert!(handle.get().is_some()));
            }
        });
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert!(private.close().is_some());
        assert!(private.close().is_none());
        assert!(private.get().is_none());
    }
}
