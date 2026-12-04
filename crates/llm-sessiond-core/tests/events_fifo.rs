use std::sync::{Arc, Mutex};

use llm_sessiond_core::{
    CoreEvent, NativeQuestion, NotificationEvent, NotificationLevel, SessionStatus, SessionView,
    Subscriber, Subscription, ToolEvent, create_event_publisher,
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

/// `eventOf(type, id)`: one fixture event of the type, identified by `id` in every field.
fn event_of(kind: Kind, id: &str) -> CoreEvent {
    match kind {
        Kind::Session => CoreEvent::Session {
            session: SessionView {
                session_id: id.into(),
                status: SessionStatus::Created,
                harness: None,
            },
        },
        Kind::Tool => CoreEvent::Tool {
            tool: ToolEvent::Start {
                tool_call_id: id.into(),
                tool_name: "fixture".into(),
                args: json!({}),
            },
            session_id: id.into(),
        },
        Kind::Question => CoreEvent::Question {
            question: NativeQuestion::Input {
                request_id: id.into(),
                title: id.into(),
                timeout: None,
                placeholder: None,
            },
            session_id: id.into(),
        },
        Kind::Notification => CoreEvent::Notification {
            notification: NotificationEvent::Notify {
                message: id.into(),
                level: NotificationLevel::Info,
            },
            session_id: id.into(),
        },
        Kind::NativeRecord => CoreEvent::NativeRecord {
            record: json!({ "extra": { "id": id } }),
            session_id: id.into(),
        },
        Kind::Text => CoreEvent::Text {
            text: id.into(),
            session_id: id.into(),
        },
    }
}

fn id_of(event: &CoreEvent) -> &str {
    match event {
        CoreEvent::Session { session } => &session.session_id,
        CoreEvent::Tool { session_id, .. }
        | CoreEvent::Question { session_id, .. }
        | CoreEvent::Notification { session_id, .. }
        | CoreEvent::NativeRecord { session_id, .. }
        | CoreEvent::Text { session_id, .. } => session_id,
    }
}

fn fifo_with_publish_time_recipients(outer: Kind, nested: Kind) {
    let publisher = create_event_publisher();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    // Subscriptions created inside a listener must outlive the delivery that created them.
    let kept: Arc<Mutex<Vec<Subscription>>> = Arc::default();
    let remove_b: Arc<Mutex<Option<Subscription>>> = Arc::default();
    let subscription_a = publisher.subscribe({
        let (publisher, seen, kept, remove_b) = (
            publisher.clone(),
            seen.clone(),
            kept.clone(),
            remove_b.clone(),
        );
        Arc::new(move |event: &CoreEvent| {
            let id = id_of(event);
            seen.lock().unwrap().push(format!("A:{id}"));
            if id == "outer" {
                publisher.publish(event_of(nested, "first"));
                remove_b.lock().unwrap().take();
                let newcomer: Subscriber = {
                    let seen = seen.clone();
                    Arc::new(move |next: &CoreEvent| {
                        seen.lock().unwrap().push(format!("C:{}", id_of(next)))
                    })
                };
                kept.lock().unwrap().push(publisher.subscribe(newcomer));
                publisher.publish(event_of(Kind::Text, "second"));
            }
            if id == "first" {
                publisher.publish(event_of(Kind::Notification, "third"));
            }
        })
    });
    *remove_b.lock().unwrap() = Some(publisher.subscribe({
        let seen = seen.clone();
        Arc::new(move |event: &CoreEvent| seen.lock().unwrap().push(format!("B:{}", id_of(event))))
    }));
    publisher.publish(event_of(outer, "outer"));
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "A:outer", "B:outer", "A:first", "B:first", "A:second", "C:second", "A:third",
            "C:third",
        ]
    );
    seen.lock().unwrap().clear();
    publisher.publish(event_of(outer, "later"));
    assert_eq!(*seen.lock().unwrap(), ["A:later", "C:later"]);
    drop(subscription_a);
}

/// `await new Promise<void>((resolve) => setImmediate(resolve))`: one macrotask later, so the
/// tasks spawned by observers have run.
async fn macrotask() {
    tokio::task::yield_now().await;
}

async fn isolates_errors_during_reentry(outer: Kind) {
    let publisher = create_event_publisher();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let failing = publisher.subscribe({
        let publisher = publisher.clone();
        Arc::new(move |event: &CoreEvent| {
            if id_of(event) == "outer" {
                publisher.publish(event_of(outer, "nested"));
            }
            panic!("isolated sync error");
        })
    });
    // A rejected promise of an async observer: a task nobody joins.
    let rejecting = publisher.subscribe(Arc::new(|_: &CoreEvent| {
        tokio::spawn(async {
            panic!("isolated rejection");
        });
    }));
    // An observer that never completes: a pending task, not awaited by the publisher.
    let never = publisher.subscribe(Arc::new(|_: &CoreEvent| {
        tokio::spawn(std::future::pending::<()>());
    }));
    let recording = publisher.subscribe({
        let seen = seen.clone();
        Arc::new(move |event: &CoreEvent| {
            seen.lock().unwrap().push(id_of(event).to_owned());
        })
    });
    publisher.publish(event_of(outer, "outer"));
    assert_eq!(*seen.lock().unwrap(), ["outer", "nested"]);
    macrotask().await;
    publisher.publish(event_of(outer, "later"));
    assert_eq!(*seen.lock().unwrap(), ["outer", "nested", "later"]);
    drop((failing, rejecting, never, recording));
}

macro_rules! fifo_case {
    ($outer:ident, $nested:ident, $name:ident) => {
        #[test]
        fn $name() {
            fifo_with_publish_time_recipients(Kind::$outer, Kind::$nested);
        }
    };
}

macro_rules! isolate_case {
    ($outer:ident, $name:ident) => {
        #[tokio::test(flavor = "current_thread")]
        async fn $name() {
            isolates_errors_during_reentry(Kind::$outer).await;
        }
    };
}

/// Every outer type nested with every type, `events: FIFO {outer} → {nested}`.
macro_rules! outer_cases {
    ($outer:ident, $session:ident, $text:ident, $tool:ident, $question:ident, $notification:ident, $native_record:ident, $isolate:ident) => {
        fifo_case!($outer, Session, $session);
        fifo_case!($outer, Text, $text);
        fifo_case!($outer, Tool, $tool);
        fifo_case!($outer, Question, $question);
        fifo_case!($outer, Notification, $notification);
        fifo_case!($outer, NativeRecord, $native_record);
        isolate_case!($outer, $isolate);
    };
}

outer_cases!(
    Session,
    events_session_fifo_session,
    events_session_fifo_text,
    events_session_fifo_tool,
    events_session_fifo_question,
    events_session_fifo_notification,
    events_session_fifo_native_record,
    events_session_isolates_errors_during_reentry_without_waiting_for_async_observers
);
outer_cases!(
    Text,
    events_text_fifo_session,
    events_text_fifo_text,
    events_text_fifo_tool,
    events_text_fifo_question,
    events_text_fifo_notification,
    events_text_fifo_native_record,
    events_text_isolates_errors_during_reentry_without_waiting_for_async_observers
);
outer_cases!(
    Tool,
    events_tool_fifo_session,
    events_tool_fifo_text,
    events_tool_fifo_tool,
    events_tool_fifo_question,
    events_tool_fifo_notification,
    events_tool_fifo_native_record,
    events_tool_isolates_errors_during_reentry_without_waiting_for_async_observers
);
outer_cases!(
    Question,
    events_question_fifo_session,
    events_question_fifo_text,
    events_question_fifo_tool,
    events_question_fifo_question,
    events_question_fifo_notification,
    events_question_fifo_native_record,
    events_question_isolates_errors_during_reentry_without_waiting_for_async_observers
);
outer_cases!(
    Notification,
    events_notification_fifo_session,
    events_notification_fifo_text,
    events_notification_fifo_tool,
    events_notification_fifo_question,
    events_notification_fifo_notification,
    events_notification_fifo_native_record,
    events_notification_isolates_errors_during_reentry_without_waiting_for_async_observers
);
outer_cases!(
    NativeRecord,
    events_native_record_fifo_session,
    events_native_record_fifo_text,
    events_native_record_fifo_tool,
    events_native_record_fifo_question,
    events_native_record_fifo_notification,
    events_native_record_fifo_native_record,
    events_native_record_isolates_errors_during_reentry_without_waiting_for_async_observers
);
