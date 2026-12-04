use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use llm_sessiond_core::{
    CoreEvent, EventPublisher, NativeQuestion, NotificationEvent, NotificationLevel, SessionStatus,
    SessionView, Subscriber, Subscription, ToolEvent, create_event_publisher,
};
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Session,
    Text,
    Tool,
    Question,
    Notification,
    NativeRecord,
}

/// `eventOf(type)`: one fixture event of each public type, all for session `s`.
fn event_of(kind: Kind) -> CoreEvent {
    match kind {
        Kind::Session => CoreEvent::Session {
            session: SessionView {
                session_id: "s".into(),
                status: SessionStatus::Created,
                harness: None,
            },
        },
        Kind::Tool => CoreEvent::Tool {
            tool: ToolEvent::Start {
                tool_call_id: "t".into(),
                tool_name: "fixture".into(),
                args: json!({}),
            },
            session_id: "s".into(),
        },
        Kind::Question => CoreEvent::Question {
            question: NativeQuestion::Input {
                request_id: "q".into(),
                title: "title".into(),
                timeout: None,
                placeholder: None,
            },
            session_id: "s".into(),
        },
        Kind::Notification => CoreEvent::Notification {
            notification: NotificationEvent::Notify {
                message: "hello".into(),
                level: NotificationLevel::Info,
            },
            session_id: "s".into(),
        },
        Kind::NativeRecord => CoreEvent::NativeRecord {
            record: json!({ "extra": ["hello"] }),
            session_id: "s".into(),
        },
        Kind::Text => CoreEvent::Text {
            text: "hello".into(),
            session_id: "s".into(),
        },
    }
}

fn fixes_recipients_across_subscription_mutation(kind: Kind, asynchronous: bool) {
    let publisher = create_event_publisher();
    let seen: Arc<Mutex<Vec<&'static str>>> = Arc::default();
    let changed = Arc::new(AtomicBool::new(false));
    // `self` re-subscribes itself: the listener is fetched from its slot through a `Weak`.
    let self_slot: Arc<Mutex<Option<Subscriber>>> = Arc::default();
    let self_subscription: Arc<Mutex<Option<Subscription>>> = Arc::default();
    let removed_subscription: Arc<Mutex<Option<Subscription>>> = Arc::default();
    // Subscriptions created inside a listener must outlive the delivery that created them.
    let kept: Arc<Mutex<Vec<Subscription>>> = Arc::default();
    let self_listener: Subscriber = {
        let (publisher, seen, kept, changed) = (
            publisher.clone(),
            seen.clone(),
            kept.clone(),
            Arc::clone(&changed),
        );
        let self_slot = Arc::downgrade(&self_slot);
        let (self_subscription, removed_subscription) =
            (self_subscription.clone(), removed_subscription.clone());
        Arc::new(move |_: &CoreEvent| {
            seen.lock().unwrap().push("self");
            if !changed.swap(true, Ordering::SeqCst) {
                self_subscription.lock().unwrap().take();
                let listener = self_slot
                    .upgrade()
                    .expect("the slot outlives the test")
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("the listener is stored in its slot");
                *self_subscription.lock().unwrap() = Some(publisher.subscribe(listener));
                removed_subscription.lock().unwrap().take();
                let newcomer: Subscriber = {
                    let seen = seen.clone();
                    Arc::new(move |_: &CoreEvent| seen.lock().unwrap().push("new"))
                };
                let mut kept = kept.lock().unwrap();
                // The same function twice is one recipient (a JS `Set`).
                kept.push(publisher.subscribe(Arc::clone(&newcomer)));
                kept.push(publisher.subscribe(newcomer));
            }
            if asynchronous {
                // The TS listener is `async`: its promise is not awaited, like this task nobody joins.
                tokio::spawn(async {});
            }
        })
    };
    *self_slot.lock().unwrap() = Some(Arc::clone(&self_listener));
    *self_subscription.lock().unwrap() = Some(publisher.subscribe(self_listener));
    *removed_subscription.lock().unwrap() = Some(publisher.subscribe({
        let seen = seen.clone();
        Arc::new(move |_: &CoreEvent| seen.lock().unwrap().push("removed"))
    }));
    let steady = publisher.subscribe({
        let seen = seen.clone();
        Arc::new(move |_: &CoreEvent| seen.lock().unwrap().push("steady"))
    });
    publisher.publish(event_of(kind));
    assert_eq!(*seen.lock().unwrap(), ["self", "removed", "steady"]);
    seen.lock().unwrap().clear();
    publisher.publish(event_of(kind));
    assert_eq!(*seen.lock().unwrap(), ["steady", "self", "new"]);
    drop(steady);
}

/// `listener(id)`: records `id` and subscribes `listener(id + 1)` up to the fourth generation.
fn listener(
    id: usize,
    publisher: &EventPublisher,
    seen: &Arc<Mutex<Vec<usize>>>,
    kept: &Arc<Mutex<Vec<Subscription>>>,
) -> Subscriber {
    let (publisher, seen, kept) = (publisher.clone(), seen.clone(), kept.clone());
    Arc::new(move |_: &CoreEvent| {
        seen.lock().unwrap().push(id);
        if id < 4 {
            let subscription = publisher.subscribe(listener(id + 1, &publisher, &seen, &kept));
            kept.lock().unwrap().push(subscription);
        }
    })
}

fn new_recipient_chains_cannot_extend_a_delivery(kind: Kind) {
    let publisher = create_event_publisher();
    let seen: Arc<Mutex<Vec<usize>>> = Arc::default();
    let kept: Arc<Mutex<Vec<Subscription>>> = Arc::default();
    let subscription = publisher.subscribe(listener(0, &publisher, &seen, &kept));
    publisher.publish(event_of(kind));
    assert_eq!(*seen.lock().unwrap(), [0]);
    publisher.publish(event_of(kind));
    assert_eq!(*seen.lock().unwrap(), [0, 0, 1]);
    drop(subscription);
}

macro_rules! subscription_cases {
    ($kind:ident, $sync:ident, $asynchronous:ident, $chains:ident) => {
        #[test]
        fn $sync() {
            fixes_recipients_across_subscription_mutation(Kind::$kind, false);
        }

        #[tokio::test(flavor = "current_thread")]
        async fn $asynchronous() {
            fixes_recipients_across_subscription_mutation(Kind::$kind, true);
        }

        #[test]
        fn $chains() {
            new_recipient_chains_cannot_extend_a_delivery(Kind::$kind);
        }
    };
}

subscription_cases!(
    Session,
    events_session_fixes_recipients_sync,
    events_session_fixes_recipients_async,
    events_session_new_recipient_chains_cannot_extend_a_delivery
);
subscription_cases!(
    Text,
    events_text_fixes_recipients_sync,
    events_text_fixes_recipients_async,
    events_text_new_recipient_chains_cannot_extend_a_delivery
);
subscription_cases!(
    Tool,
    events_tool_fixes_recipients_sync,
    events_tool_fixes_recipients_async,
    events_tool_new_recipient_chains_cannot_extend_a_delivery
);
subscription_cases!(
    Question,
    events_question_fixes_recipients_sync,
    events_question_fixes_recipients_async,
    events_question_new_recipient_chains_cannot_extend_a_delivery
);
subscription_cases!(
    Notification,
    events_notification_fixes_recipients_sync,
    events_notification_fixes_recipients_async,
    events_notification_new_recipient_chains_cannot_extend_a_delivery
);
subscription_cases!(
    NativeRecord,
    events_native_record_fixes_recipients_sync,
    events_native_record_fixes_recipients_async,
    events_native_record_new_recipient_chains_cannot_extend_a_delivery
);
