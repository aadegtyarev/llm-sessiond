use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use llm_sessiond_api::{NativeCommand, QuestionReply};
use llm_sessiond_core::{
    CommandResult, CoreError, CoreEvent, HarnessEmitter, HarnessEvent, HarnessPort, Pending,
    PortOutcome, ReplyOutcome, SessionCore, SessionStatus, ShutdownResult, create_harness_registry,
};
use llm_sessiond_test_support::{
    CommandHook, PortFuture, StartHook, StopHook, command, deferred, event_recorder, fake_port,
    rejects_code, view,
};
use serde_json::{Value, json};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
    Start,
    Command,
    Reply,
    Stop,
}

#[derive(Clone, Debug, PartialEq)]
enum Call {
    Start(String),
    Command {
        session_id: String,
        value: NativeCommand,
    },
    Reply {
        session_id: String,
        value: QuestionReply,
    },
    Stop(String),
}

fn ops(calls: &[Call]) -> Vec<(Op, String)> {
    calls
        .iter()
        .map(|call| match call {
            Call::Start(id) => (Op::Start, id.clone()),
            Call::Command { session_id, .. } => (Op::Command, session_id.clone()),
            Call::Reply { session_id, .. } => (Op::Reply, session_id.clone()),
            Call::Stop(id) => (Op::Stop, id.clone()),
        })
        .collect()
}

/// core-modules.test.ts `modulePort()`: records every call and answers with a fixed result.
struct ModulePort {
    calls: Mutex<Vec<Call>>,
    emitters: Mutex<HashMap<String, HarnessEmitter>>,
    result: Value,
    start: Mutex<Option<StartHook>>,
    command: Mutex<Option<CommandHook>>,
    stop: Mutex<Option<StopHook>>,
}

impl ModulePort {
    fn new(result: Value) -> Arc<Self> {
        Arc::new(ModulePort {
            calls: Mutex::new(Vec::new()),
            emitters: Mutex::new(HashMap::new()),
            result,
            start: Mutex::new(None),
            command: Mutex::new(None),
            stop: Mutex::new(None),
        })
    }

    fn set_start(
        &self,
        hook: impl Fn(&str, HarnessEmitter) -> PortFuture<Result<PortOutcome, CoreError>>
        + Send
        + Sync
        + 'static,
    ) {
        *self.start.lock().unwrap() = Some(Arc::new(hook));
    }

    fn set_command(
        &self,
        hook: impl Fn(NativeCommand) -> PortFuture<Result<Option<CommandResult>, CoreError>>
        + Send
        + Sync
        + 'static,
    ) {
        *self.command.lock().unwrap() = Some(Arc::new(hook));
    }

    fn set_stop(
        &self,
        hook: impl Fn(&str) -> PortFuture<Result<PortOutcome, CoreError>> + Send + Sync + 'static,
    ) {
        *self.stop.lock().unwrap() = Some(Arc::new(hook));
    }

    fn emit(&self, session_id: &str, event: HarnessEvent) {
        let emit = self.emitters.lock().unwrap().get(session_id).cloned();
        if let Some(emit) = emit {
            emit(event);
        }
    }

    fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl HarnessPort for ModulePort {
    async fn start(
        &self,
        session_id: String,
        emit: HarnessEmitter,
    ) -> Result<PortOutcome, CoreError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Start(session_id.clone()));
        self.emitters
            .lock()
            .unwrap()
            .insert(session_id.clone(), emit.clone());
        let hook = self.start.lock().unwrap().clone();
        match hook {
            Some(hook) => hook(&session_id, emit).await,
            None => Ok(PortOutcome::Confirmed),
        }
    }

    async fn command(
        &self,
        session_id: &str,
        command: NativeCommand,
    ) -> Result<Option<CommandResult>, CoreError> {
        self.calls.lock().unwrap().push(Call::Command {
            session_id: session_id.to_owned(),
            value: command.clone(),
        });
        let hook = self.command.lock().unwrap().clone();
        match hook {
            Some(hook) => hook(command).await,
            None => Ok(Some(self.result.clone())),
        }
    }

    async fn reply(
        &self,
        session_id: &str,
        reply: QuestionReply,
    ) -> Result<ReplyOutcome, CoreError> {
        self.calls.lock().unwrap().push(Call::Reply {
            session_id: session_id.to_owned(),
            value: reply,
        });
        Ok(ReplyOutcome::Written)
    }

    async fn stop(&self, session_id: &str) -> Result<PortOutcome, CoreError> {
        self.calls
            .lock()
            .unwrap()
            .push(Call::Stop(session_id.to_owned()));
        let hook = self.stop.lock().unwrap().clone();
        match hook {
            Some(hook) => hook(session_id).await,
            None => Ok(PortOutcome::Confirmed),
        }
    }
}

type Ports = Arc<Mutex<BTreeMap<String, Arc<dyn HarnessPort>>>>;

fn ports(entries: Vec<(&str, Arc<dyn HarnessPort>)>) -> Ports {
    Arc::new(Mutex::new(BTreeMap::from_iter(
        entries.into_iter().map(|(id, port)| (id.to_owned(), port)),
    )))
}

fn registry_core(ports: Ports, default: &str) -> Arc<SessionCore> {
    Arc::new(SessionCore::with_registry(create_harness_registry(
        ports, default,
    )))
}

type StartHandle = Pending<Result<llm_sessiond_core::SessionView, CoreError>>;

fn summary(stopped: &[&str]) -> ShutdownResult {
    ShutdownResult {
        stopped_session_ids: stopped.iter().map(|id| (*id).to_owned()).collect(),
        uncertain_session_ids: Vec::new(),
        failed_session_ids: Vec::new(),
    }
}

fn text(text: &str) -> HarnessEvent {
    HarnessEvent::Text {
        text: text.to_owned(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_legacy_single_port_default_keeps_two_field_projections_and_native_pi_result()
{
    let port = fake_port();
    let core = SessionCore::with_port(port.clone() as _);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    assert_eq!(
        core.create("default", None).unwrap(),
        view("default", SessionStatus::Created, None)
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [CoreEvent::Session {
            session: view("default", SessionStatus::Created, None)
        }]
    );
    assert_eq!(
        core.list().unwrap(),
        [view("default", SessionStatus::Created, None)]
    );
    core.start("default").await.unwrap();
    let response = core
        .command("default", command(json!({ "type": "prompt" })))
        .await
        .unwrap();
    assert_eq!(
        response,
        json!({ "type": "response", "id": "fake-id", "command": "prompt", "success": true })
    );
    port.emit("default", text("unchanged"));
    assert_eq!(
        seen.lock().unwrap().last(),
        Some(&CoreEvent::Text {
            session_id: "default".into(),
            text: "unchanged".into()
        })
    );
    assert_eq!(
        core.create("not-registered", Some("anything"))
            .unwrap_err()
            .code,
        llm_sessiond_core::CoreErrorCode::HarnessRejected
    );
    assert_eq!(core.list().unwrap().len(), 1);
    drop(subscription);
    core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_registry_default_is_a_composition_choice_explicit_selection_alone_adds_harness()
 {
    let owned = ModulePort::new(json!({ "jsonrpc": "2.0", "result": {} }));
    let core = registry_core(
        ports(vec![("chosen-default", owned.clone())]),
        "chosen-default",
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    core.create("implicit", None).unwrap();
    core.create("explicit", Some("chosen-default")).unwrap();
    let listed = [
        view("implicit", SessionStatus::Created, None),
        view("explicit", SessionStatus::Created, Some("chosen-default")),
    ];
    assert_eq!(core.list().unwrap(), listed);
    let published: Vec<CoreEvent> = listed
        .iter()
        .cloned()
        .map(|session| CoreEvent::Session { session })
        .collect();
    assert_eq!(*seen.lock().unwrap(), published);
    drop(subscription);
    core.shutdown().await;
    let missing_default = registry_core(ports(vec![("present", owned.clone())]), "absent");
    let missing_events = Arc::new(Mutex::new(Vec::new()));
    let subscription = missing_default
        .subscribe(event_recorder(missing_events.clone()))
        .unwrap();
    assert_eq!(
        missing_default.create("s", None).unwrap_err().code,
        llm_sessiond_core::CoreErrorCode::HarnessRejected
    );
    assert!(missing_default.list().unwrap().is_empty());
    assert!(missing_events.lock().unwrap().is_empty());
    assert!(owned.calls().is_empty());
    drop(subscription);
    missing_default.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_opaque_third_id_and_native_result_without_pi_keys_are_detached() {
    let native = json!({ "jsonrpc": "2.0", "result": { "values": [1, { "future": true }] }, "extra": { "usage": 42 } });
    let third = ModulePort::new(native.clone());
    let core = registry_core(
        ports(vec![
            ("one", fake_port()),
            ("two", ModulePort::new(json!({}))),
            ("opaque/third:λ", third.clone()),
        ]),
        "one",
    );
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    let created = core.create("third", Some("opaque/third:λ")).unwrap();
    assert_eq!(
        created,
        view("third", SessionStatus::Created, Some("opaque/third:λ"))
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [CoreEvent::Session { session: created }]
    );
    core.start("third").await.unwrap();
    let command = command(json!({ "type": "native-input", "params": { "values": [2] } }));
    let result = core.command("third", command.clone()).await.unwrap();
    assert_eq!(result, native);
    // Mutating the port's source after the call cannot change the detached result.
    let mut changed = native;
    changed["result"]["values"]
        .as_array_mut()
        .unwrap()
        .push(json!(9));
    assert_ne!(result, changed);
    let calls = third.calls();
    let [Call::Command { session_id, value }] = &calls[1..] else {
        panic!("second call is the command: {calls:?}")
    };
    assert_eq!((session_id.as_str(), value), ("third", &command));
    assert_eq!(
        core.get("third").unwrap(),
        view("third", SessionStatus::Running, Some("opaque/third:λ"))
    );
    assert_eq!(core.list().unwrap(), [core.get("third").unwrap()]);
    drop(subscription);
    core.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_create_pins_each_port_before_publish_and_registry_mutation_cannot_rebind_it()
{
    let default_result = json!({ "jsonrpc": "2.0", "result": {} });
    let first = ModulePort::new(default_result.clone());
    let second = ModulePort::new(json!({ "kind": "written" }));
    let replacement = ModulePort::new(default_result);
    let ports = ports(vec![("first", first.clone()), ("second", second.clone())]);
    let core = registry_core(ports.clone(), "first");
    let starting: Arc<Mutex<Option<StartHandle>>> = Arc::default();
    let subscription = core
        .subscribe({
            let (core, ports, replacement, starting) = (
                core.clone(),
                ports.clone(),
                replacement.clone(),
                starting.clone(),
            );
            Arc::new(move |event: &CoreEvent| {
                let CoreEvent::Session { session } = event else {
                    return;
                };
                if session.session_id == "explicit" && session.status == SessionStatus::Created {
                    ports
                        .lock()
                        .unwrap()
                        .insert("second".into(), replacement.clone());
                    *starting.lock().unwrap() = Some(core.start("explicit"));
                }
            })
        })
        .unwrap();
    assert_eq!(
        core.create("default", None).unwrap(),
        view("default", SessionStatus::Created, None)
    );
    core.create("explicit", Some("second")).unwrap();
    let explicit_start = starting.lock().unwrap().take().expect("reentrant start");
    explicit_start.await.unwrap();
    ports
        .lock()
        .unwrap()
        .insert("first".into(), replacement.clone());
    ports.lock().unwrap().remove("second");
    core.start("default").await.unwrap();
    core.command("default", command(json!({ "type": "custom" })))
        .await
        .unwrap();
    assert_eq!(
        core.command("explicit", command(json!({ "type": "user" })))
            .await
            .unwrap(),
        json!({ "kind": "written" })
    );
    let reply = QuestionReply::Input {
        request_id: "q".into(),
        value: "explicit".into(),
    };
    core.reply("explicit", reply.clone()).await.unwrap();
    core.reply("default", reply).await.unwrap();
    core.stop("explicit").await.unwrap();
    core.create("future", None).unwrap();
    core.start("future").await.unwrap();
    assert_eq!(core.shutdown().await, summary(&["default", "future"]));
    let expected = |id: &str| {
        [
            (Op::Start, id),
            (Op::Command, id),
            (Op::Reply, id),
            (Op::Stop, id),
        ]
        .map(|(op, id)| (op, id.to_owned()))
        .to_vec()
    };
    assert_eq!(ops(&first.calls()), expected("default"));
    assert_eq!(ops(&second.calls()), expected("explicit"));
    assert_eq!(
        ops(&replacement.calls()),
        [
            (Op::Start, "future".to_owned()),
            (Op::Stop, "future".to_owned())
        ]
    );
    drop(subscription);
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_unknown_ids_including_inherited_names_have_no_create_event_or_backend_effects()
 {
    let owned = ModulePort::new(json!({}));
    let ports = ports(vec![("default", owned.clone())]);
    let core = registry_core(ports.clone(), "default");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    for id in [
        "absent",
        "constructor",
        "__proto__",
        "toString",
        "hasOwnProperty",
        "",
    ] {
        assert_eq!(
            core.create("attempt", Some(id)).unwrap_err().code,
            llm_sessiond_core::CoreErrorCode::HarnessRejected
        );
        assert!(core.list().unwrap().is_empty());
        assert_eq!(
            core.get("attempt").unwrap_err().code,
            llm_sessiond_core::CoreErrorCode::SessionNotFound
        );
        assert!(seen.lock().unwrap().is_empty());
        assert!(owned.calls().is_empty());
    }
    core.create("attempt", None).unwrap();
    assert_eq!(
        core.create("attempt", Some("absent")).unwrap_err().code,
        llm_sessiond_core::CoreErrorCode::DuplicateSession
    );
    assert_eq!(seen.lock().unwrap().len(), 1);
    // Opaque names may also be explicitly registered; no inherited-property allowlist.
    ports
        .lock()
        .unwrap()
        .insert("__proto__".into(), owned.clone());
    assert_eq!(
        core.create("registered-name", Some("__proto__"))
            .unwrap()
            .harness
            .as_deref(),
        Some("__proto__")
    );
    assert_eq!(
        core.shutdown().await,
        summary(&["attempt", "registered-name"])
    );
    assert!(owned.calls().is_empty()); // Never-started sessions stop locally.
    drop(subscription);
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_failed_and_unknown_starts_retain_their_original_cleanup_port() {
    let failed = fake_port();
    let unknown = fake_port();
    let unrelated = fake_port();
    failed.set_start_outcome(PortOutcome::Rejected);
    unknown.set_start_outcome(PortOutcome::Unknown);
    let ports = ports(vec![("a", failed.clone()), ("b", unknown.clone())]);
    let core = registry_core(ports.clone(), "a");
    core.create("failed", None).unwrap();
    core.create("unknown", Some("b")).unwrap();
    rejects_code(
        core.start("failed"),
        llm_sessiond_core::CoreErrorCode::HarnessRejected,
    )
    .await;
    rejects_code(
        core.start("unknown"),
        llm_sessiond_core::CoreErrorCode::HarnessUnknown,
    )
    .await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    failed.emit(
        "failed",
        HarnessEvent::NativeRecord {
            record: json!({ "late": ["failed"] }),
        },
    );
    unknown.emit(
        "unknown",
        HarnessEvent::NativeRecord {
            record: json!({ "late": ["unknown"] }),
        },
    );
    assert!(seen.lock().unwrap().is_empty());
    {
        let mut registry = ports.lock().unwrap();
        registry.insert("a".into(), unrelated.clone());
        registry.insert("b".into(), unrelated.clone());
    }
    core.stop("failed").await.unwrap();
    assert_eq!(core.shutdown().await, summary(&["unknown"]));
    assert_eq!(failed.stops(), ["failed"]);
    assert_eq!(unknown.stops(), ["unknown"]);
    assert!(unrelated.stops().is_empty());
    drop(subscription);
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_local_written_and_full_native_errors_remain_native_without_a_response_envelope()
 {
    let written = ModulePort::new(json!({ "kind": "written" }));
    let error_record = json!({
        "type": "control_response", "response": { "subtype": "error", "request_id": "r", "error": "native refusal", "extra": [1] },
        "metadata": { "usage": { "tokens": 12 } }, "is_error": true,
    });
    let error = ModulePort::new(error_record.clone());
    let core = registry_core(
        ports(vec![("writer", written), ("responder", error)]),
        "writer",
    );
    core.create("written", None).unwrap();
    core.create("error", Some("responder")).unwrap();
    let (written_start, error_start) = (core.start("written"), core.start("error"));
    let (written_start, error_start) = tokio::join!(written_start, error_start);
    assert_eq!(written_start.unwrap().status, SessionStatus::Running);
    assert_eq!(error_start.unwrap().status, SessionStatus::Running);
    assert_eq!(
        core.command(
            "written",
            command(json!({ "type": "user", "message": { "content": "input" } }))
        )
        .await
        .unwrap(),
        json!({ "kind": "written" })
    );
    assert_eq!(
        core.command("error", command(json!({ "type": "control_request" })))
            .await
            .unwrap(),
        error_record
    );
    assert_eq!(core.shutdown().await, summary(&["written", "error"]));
}

#[tokio::test(flavor = "current_thread")]
async fn core_modules_waiting_for_a_native_result_does_not_serialize_commands_or_replies_or_invent_acks()
 {
    let owned = ModulePort::new(json!({}));
    let waiting = deferred::<Option<Value>>();
    let commands: Arc<Mutex<Vec<Value>>> = Arc::default();
    owned.set_command({
        let (waiting, commands) = (waiting.clone(), commands.clone());
        move |command| {
            commands.lock().unwrap().push(command.0["type"].clone());
            let waiting = waiting.clone();
            let held = command.0["type"] == "waiting";
            Box::pin(async move {
                Ok(if held {
                    waiting.wait().await
                } else {
                    Some(json!({ "kind": "written" }))
                })
            })
        }
    });
    let core = registry_core(ports(vec![("opaque", owned)]), "opaque");
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    let pending = core.command("s", command(json!({ "type": "waiting" })));
    let lost = rejects_code(pending, llm_sessiond_core::CoreErrorCode::HarnessUnknown);
    assert_eq!(
        core.command("s", command(json!({ "type": "interrupt" })))
            .await
            .unwrap(),
        json!({ "kind": "written" })
    );
    assert_eq!(
        core.reply(
            "s",
            QuestionReply::Confirm {
                request_id: "q".into(),
                confirmed: true
            }
        )
        .await
        .unwrap(),
        ReplyOutcome::Written
    );
    assert_eq!(
        *commands.lock().unwrap(),
        [json!("waiting"), json!("interrupt")]
    );
    waiting.resolve(None);
    lost.await;
    assert_eq!(
        *commands.lock().unwrap(),
        [json!("waiting"), json!("interrupt")]
    );
    core.shutdown().await;
}

async fn selected_port_stop_cannot_be_resurrected_by_late_start_or_native_record(
    outcome: PortOutcome,
) {
    let owned = ModulePort::new(json!({}));
    let other = ModulePort::new(json!({}));
    let starting = deferred::<PortOutcome>();
    let stopping = deferred::<PortOutcome>();
    let emit: Arc<Mutex<Option<HarnessEmitter>>> = Arc::default();
    owned.set_start({
        let (emit, starting) = (emit.clone(), starting.clone());
        move |_, publish| {
            *emit.lock().unwrap() = Some(publish);
            let starting = starting.clone();
            Box::pin(async move { Ok(starting.wait().await) })
        }
    });
    owned.set_stop({
        let stopping = stopping.clone();
        move |_| {
            let stopping = stopping.clone();
            Box::pin(async move { Ok(stopping.wait().await) })
        }
    });
    let core = registry_core(
        ports(vec![("selected", owned.clone()), ("other", other.clone())]),
        "other",
    );
    core.create("s", Some("selected")).unwrap();
    let start = core.start("s");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subscription = core.subscribe(event_recorder(seen.clone())).unwrap();
    let record = || HarnessEvent::NativeRecord {
        record: json!({ "future": [1] }),
    };
    let emit = emit
        .lock()
        .unwrap()
        .clone()
        .expect("start registered its emitter");
    emit(record());
    assert_eq!(seen.lock().unwrap().len(), 1); // Starting source is valid.
    let stop = core.stop("s");
    let checked = async {
        match outcome {
            PortOutcome::Confirmed => {
                stop.await.unwrap();
            }
            PortOutcome::Unknown => {
                rejects_code(stop, llm_sessiond_core::CoreErrorCode::HarnessUnknown).await
            }
            PortOutcome::Rejected => unreachable!("the scenario covers confirmed and unknown only"),
        }
    };
    emit(record());
    assert_eq!(seen.lock().unwrap().len(), 1); // Stop gate is synchronous.
    stopping.resolve(outcome);
    checked.await;
    let length = seen.lock().unwrap().len();
    starting.resolve(PortOutcome::Confirmed);
    start.await.unwrap();
    emit(record());
    assert_eq!(seen.lock().unwrap().len(), length);
    assert_eq!(
        core.get("s").unwrap().status,
        if outcome == PortOutcome::Confirmed {
            SessionStatus::Stopped
        } else {
            SessionStatus::Unknown
        }
    );
    assert!(other.calls().is_empty());
    drop(subscription);
    owned.set_stop(|_| Box::pin(async { Ok(PortOutcome::Confirmed) }));
    core.shutdown().await;
}

macro_rules! selected_stop_case {
    ($name:ident, $outcome:expr) => {
        #[tokio::test(flavor = "current_thread")]
        async fn $name() {
            selected_port_stop_cannot_be_resurrected_by_late_start_or_native_record($outcome).await;
        }
    };
}
selected_stop_case!(
    core_modules_selected_port_stop_confirmed_cannot_be_resurrected,
    PortOutcome::Confirmed
);
selected_stop_case!(
    core_modules_selected_port_stop_unknown_cannot_be_resurrected,
    PortOutcome::Unknown
);

#[tokio::test(flavor = "current_thread")]
async fn core_modules_native_record_payloads_are_full_immutable_snapshots_with_fifo_session_routing()
 {
    let a = ModulePort::new(json!({}));
    let b = ModulePort::new(json!({}));
    let core = registry_core(ports(vec![("a", a.clone()), ("b", b.clone())]), "a");
    core.create("a", None).unwrap();
    core.create("b", Some("b")).unwrap();
    let (started_a, started_b) = (core.start("a"), core.start("b"));
    let (started_a, started_b) = tokio::join!(started_a, started_b);
    assert_eq!(started_a.unwrap().status, SessionStatus::Running);
    assert_eq!(started_b.unwrap().status, SessionStatus::Running);
    let native = json!({
        "jsonrpc": "2.0", "result": { "arbitrary": ["whole"] }, "extra": { "cost": 12 },
        "session_id": "native-identity-is-not-routing", "request_id": "native-id", "usage": { "tokens": 7 },
    });
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let events: Arc<Mutex<Vec<CoreEvent>>> = Arc::default();
    let subscription_a = core
        .subscribe({
            let (b, seen, events) = (b.clone(), seen.clone(), events.clone());
            Arc::new(move |event: &CoreEvent| {
                let CoreEvent::NativeRecord { session_id, record } = event else {
                    return;
                };
                seen.lock().unwrap().push(format!("first:{session_id}"));
                events.lock().unwrap().push(CoreEvent::NativeRecord {
                    session_id: session_id.clone(),
                    record: record.clone(),
                });
                if session_id == "a" {
                    b.emit(
                        "b",
                        HarnessEvent::NativeRecord {
                            record: record.clone(),
                        },
                    );
                }
            })
        })
        .unwrap();
    let subscription_b = core
        .subscribe({
            let seen = seen.clone();
            Arc::new(move |event: &CoreEvent| {
                if let CoreEvent::NativeRecord { session_id, .. } = event {
                    seen.lock().unwrap().push(format!("second:{session_id}"));
                }
            })
        })
        .unwrap();
    a.emit(
        "a",
        HarnessEvent::NativeRecord {
            record: native.clone(),
        },
    );
    assert_eq!(
        *seen.lock().unwrap(),
        ["first:a", "second:a", "first:b", "second:b"]
    );
    let expected: Vec<CoreEvent> = ["a", "b"]
        .iter()
        .map(|session_id| CoreEvent::NativeRecord {
            session_id: (*session_id).to_owned(),
            record: native.clone(),
        })
        .collect();
    assert_eq!(*events.lock().unwrap(), expected);
    // Mutating the source after emit cannot change the published snapshots.
    let mut changed = native.clone();
    changed["result"]["arbitrary"]
        .as_array_mut()
        .unwrap()
        .push(json!("changed after emit"));
    assert_ne!(
        events.lock().unwrap()[0],
        CoreEvent::NativeRecord {
            session_id: "a".into(),
            record: changed
        }
    );
    core.stop("a").await.unwrap();
    a.emit(
        "a",
        HarnessEvent::NativeRecord {
            record: native.clone(),
        },
    );
    assert_eq!(seen.lock().unwrap().len(), 4);
    b.emit("b", HarnessEvent::NativeRecord { record: native });
    {
        let seen = seen.lock().unwrap();
        assert_eq!(&seen[seen.len() - 2..], ["first:b", "second:b"]);
    }
    drop((subscription_a, subscription_b));
    core.shutdown().await;
}
