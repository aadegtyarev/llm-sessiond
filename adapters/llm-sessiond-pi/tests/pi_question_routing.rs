//! test/pi-question-routing.test.ts.

use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use llm_sessiond_api::{QuestionMethod, QuestionReply};
use llm_sessiond_core::{InteractionEvent, NativeQuestion, ReplyOutcome};
use llm_sessiond_pi::questions::{PiQuestions, UiWrite};
use llm_sessiond_test_support::interaction_records::{answers, dialogs};
use serde_json::{Value, json};

type Frames = Arc<Mutex<Vec<Value>>>;

/// The TS `async record => { frames.push(record); return { kind: 'written' }; }`.
fn written(frames: &Frames) -> UiWrite {
    let frames = Arc::clone(frames);
    Arc::new(move |record| {
        frames.lock().unwrap().push(Value::Object(record));
        Box::pin(async { ReplyOutcome::Written })
    })
}

#[tokio::test(flavor = "current_thread")]
async fn pi_question_routing_original_concurrent_ids_methods_and_exact_no_ack_ui_frames() {
    let frames: Frames = Arc::default();
    let router = PiQuestions::new(|_| {}, written(&frames));
    for dialog in dialogs() {
        router.event(dialog.as_object().expect("a dialog is an object"));
    }
    for answer in answers() {
        assert_eq!(router.reply(&answer).await, ReplyOutcome::Written);
    }
    assert_eq!(
        *frames.lock().unwrap(),
        [
            json!({ "type": "extension_ui_response", "id": "confirm-id", "confirmed": true }),
            json!({ "type": "extension_ui_response", "id": "select-id", "value": "blue" }),
            json!({ "type": "extension_ui_response", "id": "input-id", "value": "hello" }),
        ]
    );
    // An unknown id and a method other than the question's are rejected without a write.
    assert_eq!(
        router
            .reply(&QuestionReply::Input {
                request_id: "unknown".into(),
                value: "x".into(),
            })
            .await,
        ReplyOutcome::Rejected
    );
    assert_eq!(
        router
            .reply(&QuestionReply::Confirm {
                request_id: "select-id".into(),
                confirmed: true,
            })
            .await,
        ReplyOutcome::Rejected
    );
    assert_eq!(frames.lock().unwrap().len(), 3);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn pi_question_routing_no_wrapper_expiry_options_or_consumption_engine_immediate_reentry_and_opaque_ids()
 {
    let request_id = "q".repeat(1025);
    let frames: Frames = Arc::default();
    type Reply = Pin<Box<dyn Future<Output = ReplyOutcome> + Send>>;
    let immediate: Arc<Mutex<Option<Reply>>> = Arc::default();
    // The emit closure reaches the router it belongs to through this slot.
    let slot: Arc<OnceLock<Arc<PiQuestions>>> = Arc::default();
    let router = Arc::new(PiQuestions::new(
        {
            let (slot, immediate) = (Arc::clone(&slot), Arc::clone(&immediate));
            move |event: InteractionEvent| {
                if let InteractionEvent::Question { question } = &event {
                    // Immediate reentry: the answer is written before `event` returns.
                    let router = Arc::clone(slot.get().expect("bound before the router publishes"));
                    let answer = QuestionReply::Select {
                        request_id: question_request_id(question).to_owned(),
                        value: "Native decides options".into(),
                    };
                    *immediate.lock().unwrap() =
                        Some(Box::pin(async move { router.reply(&answer).await }));
                }
            }
        },
        written(&frames),
    ));
    let _ = slot.set(Arc::clone(&router));
    router.event(
        json!({ "type": "extension_ui_request", "id": request_id, "method": "select",
            "title": "choose", "options": ["blue"], "timeout": 1 })
        .as_object()
        .expect("a dialog is an object"),
    );
    let reply = immediate
        .lock()
        .unwrap()
        .take()
        .expect("an immediate reply");
    assert_eq!(reply.await, ReplyOutcome::Written);
    tokio::time::advance(Duration::from_secs(60)).await;
    assert_eq!(
        router
            .reply(&QuestionReply::Cancelled {
                request_id,
                method: QuestionMethod::Select,
            })
            .await,
        ReplyOutcome::Written
    );
    let expected = [
        json!({ "type": "extension_ui_response", "id": "q".repeat(1025),
            "value": "Native decides options" }),
        json!({ "type": "extension_ui_response", "id": "q".repeat(1025), "cancelled": true }),
    ];
    assert_eq!(*frames.lock().unwrap(), expected);
    router.invalidate();
    assert_eq!(
        router
            .reply(&QuestionReply::Select {
                request_id: "q".repeat(1025),
                value: "blue".into(),
            })
            .await,
        ReplyOutcome::Unknown
    );
    assert_eq!(frames.lock().unwrap().len(), 2);
}

fn question_request_id(question: &NativeQuestion) -> &str {
    match question {
        NativeQuestion::Confirm { request_id, .. }
        | NativeQuestion::Select { request_id, .. }
        | NativeQuestion::Input { request_id, .. } => request_id,
    }
}
