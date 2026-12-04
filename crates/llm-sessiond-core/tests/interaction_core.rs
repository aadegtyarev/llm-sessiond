use std::sync::{Arc, Mutex};

use llm_sessiond_api::QuestionReply;
use llm_sessiond_core::{
    CoreErrorCode, CoreEvent, HarnessEvent, NativeQuestion, NotificationEvent, NotificationLevel,
    PortOutcome, ReplyOutcome, SessionCore, SessionStatus, Subscription, ToolEvent,
};
use llm_sessiond_test_support::{
    Running, deferred, event_recorder, fake_port, rejects_code, running, view,
};
use serde_json::json;

/// The nine `[...tools, ...dialogs, ...notifications]` records of pi-interaction-records.ts as
/// the interaction events `interactionEvent(record)` yields (whitelist: display fields only).
fn observations() -> [HarnessEvent; 9] {
    let question = |question| HarnessEvent::Question { question };
    let tool = |tool| HarnessEvent::Tool { tool };
    [
        tool(ToolEvent::Start {
            tool_call_id: "tool-id".into(),
            tool_name: "fixture".into(),
            args: json!({ "nested": ["x"] }),
        }),
        tool(ToolEvent::Update {
            tool_call_id: "tool-id".into(),
            tool_name: "fixture".into(),
            args: json!({}),
            partial_result: json!({ "content": ["partial"] }),
        }),
        tool(ToolEvent::End {
            tool_call_id: "tool-id".into(),
            tool_name: "fixture".into(),
            result: json!({ "content": ["final"] }),
            is_error: false,
            duration_ms: Some(3.0),
        }),
        question(NativeQuestion::Confirm {
            request_id: "confirm-id".into(),
            title: "fixture confirm".into(),
            timeout: None,
            message: "benign?".into(),
        }),
        question(NativeQuestion::Select {
            request_id: "select-id".into(),
            title: "fixture select".into(),
            timeout: None,
            options: vec!["blue".into(), "green".into()],
        }),
        question(NativeQuestion::Input {
            request_id: "input-id".into(),
            title: "fixture input".into(),
            timeout: None,
            placeholder: Some("word".into()),
        }),
        HarnessEvent::Notification {
            notification: NotificationEvent::SetStatus {
                status_key: "fixture".into(),
                status_text: Some("waiting".into()),
            },
        },
        HarnessEvent::Notification {
            notification: NotificationEvent::SetStatus {
                status_key: "fixture".into(),
                status_text: None,
            },
        },
        HarnessEvent::Notification {
            notification: NotificationEvent::Notify {
                message: "benign".into(),
                level: NotificationLevel::Info,
            },
        },
    ]
}

/// `answers` of pi-interaction-records.ts.
fn answers() -> [QuestionReply; 3] {
    [
        QuestionReply::Confirm {
            request_id: "confirm-id".into(),
            confirmed: true,
        },
        QuestionReply::Select {
            request_id: "select-id".into(),
            value: "blue".into(),
        },
        QuestionReply::Input {
            request_id: "input-id".into(),
            value: "hello".into(),
        },
    ]
}

fn harness_type_of(event: &HarnessEvent) -> &'static str {
    match event {
        HarnessEvent::Tool { .. } => "tool",
        HarnessEvent::Question { .. } => "question",
        HarnessEvent::Notification { .. } => "notification",
        HarnessEvent::NativeRecord { .. } => "native-record",
        HarnessEvent::Text { .. } => "text",
    }
}

fn type_of(event: &CoreEvent) -> &'static str {
    match event {
        CoreEvent::Session { .. } => "session",
        CoreEvent::Tool { .. } => "tool",
        CoreEvent::Question { .. } => "question",
        CoreEvent::Notification { .. } => "notification",
        CoreEvent::NativeRecord { .. } => "native-record",
        CoreEvent::Text { .. } => "text",
    }
}

/// The `sessionId` of a non-session event.
fn session_id_of(event: &CoreEvent) -> Option<&str> {
    match event {
        CoreEvent::Session { .. } => None,
        CoreEvent::Tool { session_id, .. }
        | CoreEvent::Question { session_id, .. }
        | CoreEvent::Notification { session_id, .. }
        | CoreEvent::NativeRecord { session_id, .. }
        | CoreEvent::Text { session_id, .. } => Some(session_id),
    }
}

fn title_of(question: &NativeQuestion) -> &str {
    match question {
        NativeQuestion::Confirm { title, .. }
        | NativeQuestion::Select { title, .. }
        | NativeQuestion::Input { title, .. } => title,
    }
}

fn title_mut(question: &mut NativeQuestion) -> &mut String {
    match question {
        NativeQuestion::Confirm { title, .. }
        | NativeQuestion::Select { title, .. }
        | NativeQuestion::Input { title, .. } => title,
    }
}

async fn immutable_observation_during_startup_and_idle(observation: HarnessEvent) {
    let port = fake_port();
    let start = deferred::<PortOutcome>();
    port.set_start({
        let start = start.clone();
        move |_, _| {
            let start = start.clone();
            Box::pin(async move { Ok(start.wait().await) })
        }
    });
    let core = SessionCore::with_port(port.clone() as _);
    let seen: Arc<Mutex<Vec<CoreEvent>>> = Arc::default();
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    core.create("s", None).unwrap();
    let starting = core.start("s");
    port.emit("s", observation.clone());
    let last = seen.lock().unwrap().last().cloned();
    assert_eq!(
        last.as_ref().map(type_of),
        Some(harness_type_of(&observation))
    );
    // TS proves the published event frozen; a subscriber only ever gets `&CoreEvent`, so mutating
    // the published snapshot is a compile error rather than a throw.
    assert_eq!(
        core.get("s").unwrap(),
        view("s", SessionStatus::Starting, None)
    );
    start.resolve(PortOutcome::Confirmed);
    starting.await.unwrap();
    port.emit("s", observation.clone());
    let saved = seen
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("emitted while running");
    if let CoreEvent::Question {
        question: NativeQuestion::Select { options, .. },
        ..
    } = &saved
    {
        // TS pushes onto the frozen `options` and expects a throw.
        assert_eq!(options.as_slice(), ["blue", "green"]);
    }
    let count = seen.lock().unwrap().len();
    core.stop("s").await.unwrap();
    port.emit("s", observation);
    assert_eq!(seen.lock().unwrap().len(), count + 1);
    core.shutdown().await;
    drop(subscription);
}

async fn fifo_snapshot_reentry_isolation(observation: HarnessEvent) {
    let Running { core, port } = running().await;
    let kind = harness_type_of(&observation);
    core.create("s2", None).unwrap();
    core.start("s2").await.unwrap();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let titles: Arc<Mutex<Vec<String>>> = Arc::default();
    // Subscriptions created inside a listener must outlive the delivery that created them.
    let kept: Arc<Mutex<Vec<Subscription>>> = Arc::default();
    let remove_b: Arc<Mutex<Option<Subscription>>> = Arc::default();
    let subscription_a = core
        .subscribe({
            let (core, port, seen, kept, remove_b) = (
                core.clone(),
                port.clone(),
                seen.clone(),
                kept.clone(),
                remove_b.clone(),
            );
            let source = observation.clone();
            Arc::new(move |event: &CoreEvent| {
                let Some(session_id) = session_id_of(event) else {
                    return;
                };
                seen.lock()
                    .unwrap()
                    .push(format!("A:{session_id}:{}", type_of(event)));
                if session_id == "s1" {
                    // The port takes its own copy; mutating the source afterwards cannot reach the snapshot.
                    let mut source = source.clone();
                    port.emit("s2", source.clone());
                    if let HarnessEvent::Question { question } = &mut source {
                        *title_mut(question) = "mutated".into();
                    }
                    remove_b.lock().unwrap().take();
                    let newcomer = core
                        .subscribe({
                            let seen = seen.clone();
                            Arc::new(move |next: &CoreEvent| {
                                if let Some(session_id) = session_id_of(next) {
                                    seen.lock().unwrap().push(format!("C:{session_id}"));
                                }
                            })
                        })
                        .unwrap();
                    kept.lock().unwrap().push(newcomer);
                }
                panic!("listener failure");
            })
        })
        .unwrap();
    *remove_b.lock().unwrap() = Some(
        core.subscribe({
            let (seen, titles) = (seen.clone(), titles.clone());
            Arc::new(move |event: &CoreEvent| {
                let Some(session_id) = session_id_of(event) else {
                    return;
                };
                seen.lock()
                    .unwrap()
                    .push(format!("B:{session_id}:{}", type_of(event)));
                if let CoreEvent::Question { question, .. } = event {
                    titles.lock().unwrap().push(title_of(question).to_owned());
                }
                // The rejected promise of the async TS listener: a task nobody joins.
                tokio::spawn(async {
                    panic!("async listener failure");
                });
            })
        })
        .unwrap(),
    );
    port.emit("s1", observation);
    let expected = [
        format!("A:s1:{kind}"),
        format!("B:s1:{kind}"),
        format!("A:s2:{kind}"),
        format!("B:s2:{kind}"),
    ];
    assert_eq!(*seen.lock().unwrap(), expected);
    assert!(
        titles
            .lock()
            .unwrap()
            .iter()
            .all(|title| title != "mutated")
    );
    core.shutdown().await;
    drop((subscription_a, kept));
}

#[tokio::test(flavor = "current_thread")]
async fn interaction_core_reply_admission_exceptions_and_late_result() {
    let port = fake_port();
    let pending = deferred::<ReplyOutcome>();
    let calls: Arc<Mutex<Vec<(String, QuestionReply)>>> = Arc::default();
    port.set_reply({
        let (pending, calls) = (pending.clone(), calls.clone());
        move |id, reply| {
            calls.lock().unwrap().push((id.to_owned(), reply));
            let pending = pending.clone();
            Box::pin(async move { Ok(pending.wait().await) })
        }
    });
    let core = SessionCore::with_port(port.clone() as _);
    let answer = answers()[0].clone();
    core.create("s", None).unwrap();
    rejects_code(core.reply("s", answer.clone()), CoreErrorCode::InvalidState).await;
    rejects_code(
        core.reply("absent", answer.clone()),
        CoreErrorCode::SessionNotFound,
    )
    .await;
    core.start("s").await.unwrap();
    let result = core.reply("s", answer.clone());
    assert_eq!(
        core.get("s").unwrap(),
        view("s", SessionStatus::Running, None)
    );
    assert_eq!(*calls.lock().unwrap(), [("s".to_owned(), answer.clone())]);
    core.stop("s").await.unwrap();
    pending.resolve(ReplyOutcome::Written);
    assert_eq!(result.await.unwrap(), ReplyOutcome::Unknown);
    rejects_code(core.reply("s", answer.clone()), CoreErrorCode::InvalidState).await;
    core.shutdown().await;
    rejects_code(core.reply("s", answer.clone()), CoreErrorCode::Closed).await;
    let other = running().await;
    assert_eq!(
        other.core.reply("s1", answer).await.unwrap(),
        ReplyOutcome::Rejected
    );
    other.core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn interaction_core_reply_exception_is_unknown_not_native_consumption() {
    let port = fake_port();
    port.set_reply(|_, _| {
        Box::pin(async {
            panic!("private");
        })
    });
    let core = SessionCore::with_port(port.clone() as _);
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    assert_eq!(
        core.reply("s", answers()[0].clone()).await.unwrap(),
        ReplyOutcome::Unknown
    );
    assert_eq!(
        core.get("s").unwrap(),
        view("s", SessionStatus::Running, None)
    );
    core.shutdown().await;
}

macro_rules! observation_cases {
    ($index:literal, $immutable:ident, $fifo:ident) => {
        #[tokio::test(flavor = "current_thread")]
        async fn $immutable() {
            immutable_observation_during_startup_and_idle(observations()[$index].clone()).await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn $fifo() {
            fifo_snapshot_reentry_isolation(observations()[$index].clone()).await;
        }
    };
}

observation_cases!(
    0,
    interaction_core_immutable_tool_start_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_tool_start
);
observation_cases!(
    1,
    interaction_core_immutable_tool_update_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_tool_update
);
observation_cases!(
    2,
    interaction_core_immutable_tool_end_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_tool_end
);
observation_cases!(
    3,
    interaction_core_immutable_confirm_question_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_confirm_question
);
observation_cases!(
    4,
    interaction_core_immutable_select_question_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_select_question
);
observation_cases!(
    5,
    interaction_core_immutable_input_question_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_input_question
);
observation_cases!(
    6,
    interaction_core_immutable_status_with_text_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_status_with_text
);
observation_cases!(
    7,
    interaction_core_immutable_status_without_text_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_status_without_text
);
observation_cases!(
    8,
    interaction_core_immutable_notify_during_startup_and_idle,
    interaction_core_fifo_snapshot_reentry_isolation_notify
);
