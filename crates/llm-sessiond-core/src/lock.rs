use std::cell::UnsafeCell;
use std::sync::{Condvar, Mutex, PoisonError};
use std::thread::{self, ThreadId};

use crate::core::CoreState;

/// The one reentrant lock of a [super::SessionCore] (std's own `ReentrantLock` is still unstable).
/// Ownership is tracked by thread id and depth under a `Mutex` + `Condvar` (uncontended on the
/// current_thread runtime, but real); nested acquisitions on the owning thread are plain
/// call-stack reentrancy, as when a subscriber calls back into Core from inside `publish`.
pub(crate) struct CoreLock {
    owner: Mutex<(Option<ThreadId>, usize)>,
    admitted: Condvar,
    state: UnsafeCell<CoreState>,
}

impl CoreLock {
    pub(crate) fn new(state: CoreState) -> Self {
        CoreLock {
            owner: Mutex::new((None, 0)),
            admitted: Condvar::new(),
            state: UnsafeCell::new(state),
        }
    }

    /// Runs `f` with exclusive access to the state. `f` is synchronous, so the lock can never be
    /// held across an `.await`; the returned value must not borrow from the closure.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut CoreState) -> R) -> R {
        self.enter();
        let _release = Release(self);
        // SAFETY: `enter` made this thread the owner, and `state` is only dereferenced by the owner
        // (see the invariants on the `Sync` implementation below).
        f(unsafe { &mut *self.state.get() })
    }

    fn enter(&self) {
        let me = thread::current().id();
        let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        while let Some(owner_id) = owner.0
            && owner_id != me
        {
            owner = self
                .admitted
                .wait(owner)
                .unwrap_or_else(PoisonError::into_inner);
        }
        owner.0 = Some(me);
        owner.1 += 1;
    }

    fn exit(&self) {
        let mut owner = self.owner.lock().unwrap_or_else(PoisonError::into_inner);
        owner.1 -= 1;
        if owner.1 == 0 {
            owner.0 = None;
            self.admitted.notify_one();
        }
    }
}

struct Release<'a>(&'a CoreLock);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.exit();
    }
}

// SAFETY: `state` is dereferenced only inside `with`, by the thread that owns the lock. Ownership is
// granted and released under the owner mutex, so its ordering publishes every state write of the
// previous owner before the next owner dereferences it.
unsafe impl Sync for CoreLock {}
