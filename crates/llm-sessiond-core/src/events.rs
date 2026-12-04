use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::core::SessionRecord;
use crate::types::{CoreEvent, HarnessEvent, SessionStatus, SessionView};

pub(crate) fn session_view(session: &SessionRecord) -> SessionView {
    SessionView {
        session_id: session.id.clone(),
        status: session.status,
        harness: session.harness.clone(),
    }
}

pub(crate) fn accept_harness_event(
    session: &SessionRecord,
    generation: u64,
    event: HarnessEvent,
    out: &mut Vec<CoreEvent>,
) {
    if session.generation != generation
        || session.stop_requested
        || !matches!(
            session.status,
            SessionStatus::Starting | SessionStatus::Running
        )
    {
        return;
    }
    out.push(event.with_session_id(session.id.clone()));
}

pub type Subscriber = Arc<dyn Fn(&CoreEvent) + Send + Sync>;

struct PublisherInner {
    subscribers: Vec<(u64, Subscriber)>,
    next_id: u64,
    pending: VecDeque<(CoreEvent, Vec<Subscriber>)>,
    delivering: bool,
}

/// events.ts `createEventPublisher()`: publish-time recipient snapshots, every recipient at most
/// once per event, nested publications FIFO after the outer delivery, subscriber errors isolated.
/// Clones share one publisher, like the one TS object.
#[derive(Clone)]
pub struct EventPublisher {
    inner: Arc<Mutex<PublisherInner>>,
}

pub fn create_event_publisher() -> EventPublisher {
    EventPublisher {
        inner: Arc::new(Mutex::new(PublisherInner {
            subscribers: Vec::new(),
            next_id: 0,
            pending: VecDeque::new(),
            delivering: false,
        })),
    }
}

impl EventPublisher {
    /// Subscribes `listener`; the same `Arc` subscribed twice stays one recipient (a JS `Set`).
    pub fn subscribe(&self, listener: Subscriber) -> Subscription {
        let mut inner = self.locked();
        let existing = inner
            .subscribers
            .iter()
            .find(|(_, subscribed)| Arc::ptr_eq(subscribed, &listener));
        let id = match existing {
            Some((id, _)) => *id,
            None => {
                inner.next_id += 1;
                let id = inner.next_id;
                inner.subscribers.push((id, listener));
                id
            }
        };
        Subscription {
            inner: Arc::downgrade(&self.inner),
            id,
        }
    }

    pub fn publish(&self, event: CoreEvent) {
        {
            let mut inner = self.locked();
            let recipients = inner
                .subscribers
                .iter()
                .map(|(_, subscriber)| Arc::clone(subscriber))
                .collect();
            inner.pending.push_back((event, recipients));
            if inner.delivering {
                return;
            }
            // Reentrant publications keep their publish-time recipients and wait their turn.
            inner.delivering = true;
        }
        loop {
            let next = self.locked().pending.pop_front();
            let Some((event, recipients)) = next else {
                self.locked().delivering = false;
                return;
            };
            for subscriber in recipients {
                // Synchronous subscriber errors are isolated; callbacks are not sandboxed.
                let _ = catch_unwind(AssertUnwindSafe(|| subscriber(&event)));
            }
        }
    }

    fn unsubscribe(&self, id: u64) {
        self.locked()
            .subscribers
            .retain(|(subscriber_id, _)| *subscriber_id != id);
    }

    fn locked(&self) -> MutexGuard<'_, PublisherInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Unsubscribes when called or dropped; the publisher may already be gone, then it is a no-op.
pub struct Subscription {
    inner: Weak<Mutex<PublisherInner>>,
    id: u64,
}

impl Subscription {
    pub fn unsubscribe(&self) {
        if let Some(inner) = self.inner.upgrade() {
            EventPublisher { inner }.unsubscribe(self.id);
        }
    }
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.unsubscribe();
    }
}
