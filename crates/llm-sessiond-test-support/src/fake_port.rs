use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use llm_sessiond_api::{NativeCommand, QuestionReply};
use llm_sessiond_core::{
    CommandResult, CoreError, HarnessEmitter, HarnessEvent, HarnessPort, PortOutcome, ReplyOutcome,
};

pub type PortFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
/// Scripted `start`; TS tests assign `port.start = async (id, emit) => ...`.
pub type StartHook =
    Arc<dyn Fn(&str, HarnessEmitter) -> PortFuture<Result<PortOutcome, CoreError>> + Send + Sync>;
/// Scripted `command` (= TS `commandOperation`); `Ok(None)` is an expected-response loss.
pub type CommandHook = Arc<
    dyn Fn(NativeCommand) -> PortFuture<Result<Option<CommandResult>, CoreError>> + Send + Sync,
>;
/// Scripted `stop`; TS tests assign `port.stop = async (id) => ...`.
pub type StopHook = Arc<dyn Fn(&str) -> PortFuture<Result<PortOutcome, CoreError>> + Send + Sync>;
/// Scripted `reply`; the FakePort has none unless a test sets one (then Core answers rejected).
pub type ReplyHook =
    Arc<dyn Fn(&str, QuestionReply) -> PortFuture<Result<ReplyOutcome, CoreError>> + Send + Sync>;

#[derive(Default)]
struct Hooks {
    start: Option<StartHook>,
    command: Option<CommandHook>,
    stop: Option<StopHook>,
    reply: Option<ReplyHook>,
}

/// test/fake-port.ts: every call is recorded (emitters, starts, commands, stops) before the
/// configured hook or default answer runs, so hooks only script the outcome.
pub struct FakePort {
    emitters: Mutex<HashMap<String, HarnessEmitter>>,
    starts: Mutex<Vec<String>>,
    commands: Mutex<Vec<(String, NativeCommand)>>,
    stops: Mutex<Vec<String>>,
    start_outcome: Mutex<PortOutcome>,
    hooks: Mutex<Hooks>,
}

impl Default for FakePort {
    fn default() -> Self {
        FakePort {
            emitters: Mutex::new(HashMap::new()),
            starts: Mutex::new(Vec::new()),
            commands: Mutex::new(Vec::new()),
            stops: Mutex::new(Vec::new()),
            start_outcome: Mutex::new(PortOutcome::Confirmed),
            hooks: Mutex::new(Hooks::default()),
        }
    }
}

pub fn fake_port() -> Arc<FakePort> {
    Arc::new(FakePort::default())
}

impl FakePort {
    pub fn set_start_outcome(&self, outcome: PortOutcome) {
        *self.start_outcome.lock().unwrap() = outcome;
    }

    pub fn set_start(
        &self,
        hook: impl Fn(&str, HarnessEmitter) -> PortFuture<Result<PortOutcome, CoreError>>
        + Send
        + Sync
        + 'static,
    ) {
        self.hooks.lock().unwrap().start = Some(Arc::new(hook));
    }

    pub fn set_command_operation(
        &self,
        hook: impl Fn(NativeCommand) -> PortFuture<Result<Option<CommandResult>, CoreError>>
        + Send
        + Sync
        + 'static,
    ) {
        self.hooks.lock().unwrap().command = Some(Arc::new(hook));
    }

    pub fn set_stop(
        &self,
        hook: impl Fn(&str) -> PortFuture<Result<PortOutcome, CoreError>> + Send + Sync + 'static,
    ) {
        self.hooks.lock().unwrap().stop = Some(Arc::new(hook));
    }

    pub fn set_reply(
        &self,
        hook: impl Fn(&str, QuestionReply) -> PortFuture<Result<ReplyOutcome, CoreError>>
        + Send
        + Sync
        + 'static,
    ) {
        self.hooks.lock().unwrap().reply = Some(Arc::new(hook));
    }

    /// Delivers a harness event to the recorded emitter, if start has happened.
    pub fn emit(&self, session_id: &str, event: HarnessEvent) {
        let emit = self.emitters.lock().unwrap().get(session_id).cloned();
        if let Some(emit) = emit {
            emit(event);
        }
    }

    pub fn emitter(&self, session_id: &str) -> Option<HarnessEmitter> {
        self.emitters.lock().unwrap().get(session_id).cloned()
    }

    pub fn starts(&self) -> Vec<String> {
        self.starts.lock().unwrap().clone()
    }

    pub fn commands(&self) -> Vec<(String, NativeCommand)> {
        self.commands.lock().unwrap().clone()
    }

    pub fn stops(&self) -> Vec<String> {
        self.stops.lock().unwrap().clone()
    }
}

#[async_trait]
impl HarnessPort for FakePort {
    async fn start(
        &self,
        session_id: String,
        emit: HarnessEmitter,
    ) -> Result<PortOutcome, CoreError> {
        self.emitters
            .lock()
            .unwrap()
            .insert(session_id.clone(), emit.clone());
        self.starts.lock().unwrap().push(session_id.clone());
        let hook = self.hooks.lock().unwrap().start.clone();
        match hook {
            Some(hook) => hook(&session_id, emit).await,
            None => Ok(*self.start_outcome.lock().unwrap()),
        }
    }

    async fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Result<Option<CommandResult>, CoreError> {
        self.commands
            .lock()
            .unwrap()
            .push((session_id.to_owned(), command.clone()));
        let hook = self.hooks.lock().unwrap().command.clone();
        match hook {
            Some(hook) => hook(command).await,
            None => Ok(crate::helpers::default_command_result(&command)),
        }
    }

    async fn stop(&self, session_id: &str) -> Result<PortOutcome, CoreError> {
        self.stops.lock().unwrap().push(session_id.to_owned());
        let hook = self.hooks.lock().unwrap().stop.clone();
        match hook {
            Some(hook) => hook(session_id).await,
            None => crate::helpers::confirmed(),
        }
    }

    async fn reply(
        &self,
        session_id: &str,
        reply: QuestionReply,
    ) -> Result<ReplyOutcome, CoreError> {
        let hook = self.hooks.lock().unwrap().reply.clone();
        match hook {
            Some(hook) => hook(session_id, reply).await,
            None => Ok(ReplyOutcome::Rejected),
        }
    }
}
