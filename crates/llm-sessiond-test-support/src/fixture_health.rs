use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use async_trait::async_trait;
use llm_sessiond_api::{NativeCommand, QuestionReply};
use llm_sessiond_core::{
    CommandResult, CoreError, HarnessEmitter, HarnessPort, PortOutcome, ReplyOutcome,
};

/// Failures belong to the test, independently of Core's exception -> unknown isolation.
#[derive(Debug, Default)]
pub struct FixtureHealth {
    failures: Mutex<Vec<String>>,
}

pub fn fixture_health() -> Arc<FixtureHealth> {
    Arc::new(FixtureHealth::default())
}

impl FixtureHealth {
    /// Runs one synchronous fixture operation; a panic is recorded under `phase` and re-raised as is.
    pub fn run<T>(&self, phase: &str, operation: impl FnOnce() -> T) -> T {
        match catch_unwind(AssertUnwindSafe(operation)) {
            Ok(value) => value,
            Err(payload) => {
                self.record(phase, payload.as_ref());
                resume_unwind(payload)
            }
        }
    }

    /// Same for an asynchronous fixture operation, at whatever poll it panics.
    pub async fn run_async<T>(&self, phase: &str, operation: impl Future<Output = T> + Send) -> T {
        CatchPanic {
            inner: Box::pin(operation),
            phase,
            health: self,
        }
        .await
    }

    /// Wraps a harness port so that failures inside it are attributed to the fixture phases.
    pub fn wrap(self: &Arc<Self>, port: Arc<dyn HarnessPort>) -> Arc<dyn HarnessPort> {
        Arc::new(HealthPort {
            port,
            health: Arc::clone(self),
        })
    }

    pub fn assert_healthy(&self) {
        let failures = self.failures.lock().unwrap();
        assert!(
            failures.is_empty(),
            "fixture health failure: {}",
            failures.join("; ")
        );
    }

    fn record(&self, phase: &str, payload: &(dyn std::any::Any + Send)) {
        let detail = panic_message(payload).unwrap_or("fixture operation threw");
        self.failures
            .lock()
            .unwrap()
            .push(format!("{phase}: {detail}"));
    }
}

struct CatchPanic<'a, T> {
    inner: Pin<Box<dyn Future<Output = T> + Send + 'a>>,
    phase: &'a str,
    health: &'a FixtureHealth,
}

impl<T> Future for CatchPanic<'_, T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let this = self.get_mut();
        match catch_unwind(AssertUnwindSafe(|| this.inner.as_mut().poll(cx))) {
            Ok(poll) => poll,
            Err(payload) => {
                this.health.record(this.phase, payload.as_ref());
                resume_unwind(payload)
            }
        }
    }
}

struct HealthPort {
    port: Arc<dyn HarnessPort>,
    health: Arc<FixtureHealth>,
}

#[async_trait]
impl HarnessPort for HealthPort {
    async fn start(
        &self,
        session_id: String,
        emit: HarnessEmitter,
    ) -> Result<PortOutcome, CoreError> {
        self.health
            .run_async("start", self.port.start(session_id, emit))
            .await
    }

    async fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Result<Option<CommandResult>, CoreError> {
        self.health
            .run_async("command", self.port.command(session_id, command))
            .await
    }

    async fn stop(&self, session_id: &str) -> Result<PortOutcome, CoreError> {
        self.health
            .run_async("stop", self.port.stop(session_id))
            .await
    }

    async fn reply(
        &self,
        session_id: &str,
        reply: QuestionReply,
    ) -> Result<ReplyOutcome, CoreError> {
        self.health
            .run_async("reply", self.port.reply(session_id, reply))
            .await
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
}
