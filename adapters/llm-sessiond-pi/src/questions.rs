//! Native question routing: `pi-questions.ts`.

use std::any::Any;
use std::collections::HashMap;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::Poll;

use llm_sessiond_api::{QuestionMethod, QuestionReply};
use llm_sessiond_core::{InteractionEvent, NativeQuestion, ReplyOutcome};
use serde_json::{Value, json};

use crate::interaction_events::interaction_event;
use crate::wire::RecordValue;

/// `write(record)`: one UI response frame on its way to the child, with its local outcome.
pub type UiWrite =
    Arc<dyn Fn(RecordValue) -> Pin<Box<dyn Future<Output = ReplyOutcome> + Send>> + Send + Sync>;

/// Registers native questions before they are published and answers them by their original id
/// and method. No wrapper expiry, options or consumption engine: Pi decides those.
pub struct PiQuestions {
    emit: Arc<dyn Fn(InteractionEvent) + Send + Sync>,
    write: UiWrite,
    /// The known request ids with their methods; closed and empty after `invalidate`.
    requests: Mutex<Requests>,
}

#[derive(Default)]
struct Requests {
    lost: bool,
    methods: HashMap<String, QuestionMethod>,
}

impl PiQuestions {
    pub fn new(emit: impl Fn(InteractionEvent) + Send + Sync + 'static, write: UiWrite) -> Self {
        PiQuestions {
            emit: Arc::new(emit),
            write,
            requests: Mutex::new(Requests::default()),
        }
    }

    /// Registers a question before it is published, then publishes every whitelisted observation.
    /// After a loss nothing is registered or published any more.
    pub fn event(&self, record: &RecordValue) {
        let Some(observation) = interaction_event(record) else {
            return;
        };
        {
            let mut requests = self.locked();
            if requests.lost {
                return;
            }
            if let InteractionEvent::Question { question } = &observation {
                requests.methods.insert(
                    question_request_id(question).to_owned(),
                    question_method(question),
                );
            }
        }
        (self.emit)(observation);
    }

    /// `invalidate()`: the channel is lost; no reply is routed or written any more.
    pub fn invalidate(&self) {
        let mut requests = self.locked();
        requests.lost = true;
        requests.methods.clear();
    }

    /// `reply(answer)`: rejected for an unknown id or a method other than the question's, unknown
    /// after a loss or when the write threw, otherwise the outcome of the no-ACK UI write.
    pub async fn reply(&self, answer: &QuestionReply) -> ReplyOutcome {
        {
            let requests = self.locked();
            if requests.lost {
                return ReplyOutcome::Unknown;
            }
            match requests.methods.get(answer_request_id(answer)) {
                Some(method) if *method == answer_method(answer) => {}
                _ => return ReplyOutcome::Rejected,
            }
        }
        let record = ui_response(answer);
        match caught((self.write)(record)).await {
            Ok(outcome) => outcome,
            Err(_) => {
                self.invalidate();
                ReplyOutcome::Unknown
            }
        }
    }

    fn locked(&self) -> MutexGuard<'_, Requests> {
        self.requests.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The exact UI response frame: the original native id and one answer field.
fn ui_response(answer: &QuestionReply) -> RecordValue {
    let mut record = RecordValue::new();
    record.insert("type".into(), json!("extension_ui_response"));
    record.insert("id".into(), json!(answer_request_id(answer)));
    match answer {
        QuestionReply::Cancelled { .. } => {
            record.insert("cancelled".into(), Value::Bool(true));
        }
        QuestionReply::Confirm { confirmed, .. } => {
            record.insert("confirmed".into(), Value::Bool(*confirmed));
        }
        QuestionReply::Select { value, .. } | QuestionReply::Input { value, .. } => {
            record.insert("value".into(), Value::String(value.clone()));
        }
    }
    record
}

fn answer_request_id(answer: &QuestionReply) -> &str {
    match answer {
        QuestionReply::Confirm { request_id, .. }
        | QuestionReply::Select { request_id, .. }
        | QuestionReply::Input { request_id, .. }
        | QuestionReply::Cancelled { request_id, .. } => request_id,
    }
}

fn answer_method(answer: &QuestionReply) -> QuestionMethod {
    match answer {
        QuestionReply::Confirm { .. } => QuestionMethod::Confirm,
        QuestionReply::Select { .. } => QuestionMethod::Select,
        QuestionReply::Input { .. } => QuestionMethod::Input,
        QuestionReply::Cancelled { method, .. } => *method,
    }
}

fn question_request_id(question: &NativeQuestion) -> &str {
    match question {
        NativeQuestion::Confirm { request_id, .. }
        | NativeQuestion::Select { request_id, .. }
        | NativeQuestion::Input { request_id, .. } => request_id,
    }
}

fn question_method(question: &NativeQuestion) -> QuestionMethod {
    match question {
        NativeQuestion::Confirm { .. } => QuestionMethod::Confirm,
        NativeQuestion::Select { .. } => QuestionMethod::Select,
        NativeQuestion::Input { .. } => QuestionMethod::Input,
    }
}

/// The TS `try { await write(record) } catch { … }`: a panic raised inside the write at any poll
/// is delivered here as `Err` instead of unwinding through the caller.
async fn caught<T>(operation: impl Future<Output = T>) -> Result<T, Box<dyn Any + Send>> {
    let mut operation = Box::pin(operation);
    std::future::poll_fn(|cx| {
        catch_unwind(AssertUnwindSafe(|| operation.as_mut().poll(cx)))
            .map(|poll| poll.map(Ok))
            .unwrap_or_else(|payload| Poll::Ready(Err(payload)))
    })
    .await
}
