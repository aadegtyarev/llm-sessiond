use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use llm_sessiond_api::NativeCommand;
use llm_sessiond_core::{
    CoreError, CoreErrorCode, CoreEvent, HarnessPort, PortOutcome, SessionCore, SessionStatus,
    SessionView, Subscriber,
};
use serde_json::{Value, json};

use crate::fake_port::{FakePort, fake_port};

/// A `SessionView` literal with the TS field order.
pub fn view(session_id: &str, status: SessionStatus, harness: Option<&str>) -> SessionView {
    SessionView {
        session_id: session_id.to_owned(),
        status,
        harness: harness.map(str::to_owned),
    }
}

/// A native command fixture: any JSON object.
pub fn command(value: Value) -> NativeCommand {
    NativeCommand(
        value
            .as_object()
            .expect("fixture command must be an object")
            .clone(),
    )
}

pub fn event_recorder(events: Arc<Mutex<Vec<CoreEvent>>>) -> Subscriber {
    Arc::new(move |event: &CoreEvent| events.lock().unwrap().push(event.clone()))
}

/// `rejectsCode`: the operation must reject with exactly `code`.
pub async fn rejects_code<T: Debug>(
    operation: impl IntoFuture<Output = Result<T, CoreError>>,
    code: CoreErrorCode,
) {
    let error = operation
        .into_future()
        .await
        .expect_err("expected a rejection");
    assert_eq!(error.code, code, "expected {code}, got {error}");
}

pub struct Running {
    pub core: Arc<SessionCore>,
    pub port: Arc<FakePort>,
}

/// `running()`: a started session `s1` over a fresh FakePort.
pub async fn running() -> Running {
    running_with(fake_port(), "s1").await
}

pub async fn running_with(port: Arc<FakePort>, session_id: &str) -> Running {
    let core = Arc::new(SessionCore::with_port(port.clone() as Arc<dyn HarnessPort>));
    core.create(session_id, None).unwrap();
    assert_eq!(
        core.start(session_id).await.unwrap().status,
        SessionStatus::Running
    );
    Running { core, port }
}

/// The default FakePort command answer: a Pi-shaped response echoing the command type.
pub(crate) fn default_command_result(command: &NativeCommand) -> Option<Value> {
    Some(
        json!({ "type": "response", "id": "fake-id", "command": command.0.get("type"), "success": true }),
    )
}

pub(crate) fn confirmed() -> Result<PortOutcome, CoreError> {
    Ok(PortOutcome::Confirmed)
}
