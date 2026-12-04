use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use llm_sessiond_core::{
    CoreErrorCode, CoreEvent, Pending, PortOutcome, QuestionReply, ReplyOutcome, SessionCore,
    SessionStatus, ShutdownResult,
};
use llm_sessiond_test_support::{command, deferred, fake_port, rejects_code};
use serde_json::json;

fn summary(stopped: &[&str]) -> ShutdownResult {
    ShutdownResult {
        stopped_session_ids: stopped.iter().map(|id| (*id).to_owned()).collect(),
        uncertain_session_ids: Vec::new(),
        failed_session_ids: Vec::new(),
    }
}

// Shutdown admission must close synchronously, before the deferred cleanup starts.
#[tokio::test(flavor = "current_thread")]
async fn session_core_shutdown_immediately_closes_all_eight_operations_before_its_first_microtask()
{
    let port = fake_port();
    let gate = deferred::<PortOutcome>();
    let entered = deferred::<()>();
    let replies = Arc::new(Mutex::new(0usize));
    port.set_stop({
        let (gate, entered) = (gate.clone(), entered.clone());
        move |_| {
            entered.resolve(());
            let gate = gate.clone();
            Box::pin(async move { Ok(gate.wait().await) })
        }
    });
    port.set_reply({
        let replies = replies.clone();
        move |_, _| {
            *replies.lock().unwrap() += 1;
            Box::pin(async { Ok(ReplyOutcome::Written) })
        }
    });
    let core = SessionCore::with_port(port.clone() as _);
    core.create("running", None).unwrap();
    core.start("running").await.unwrap();
    core.create("created", None).unwrap();
    let shutdown = core.shutdown();
    assert_eq!(core.shutdown(), shutdown);
    assert!(port.stops().is_empty());
    for (name, error) in [
        ("create", core.create("late", None).map(|_| ())),
        ("get", core.get("running").map(|_| ())),
        ("list", core.list().map(|_| ())),
        (
            "subscribe",
            core.subscribe(Arc::new(|_: &CoreEvent| {})).map(|_| ()),
        ),
    ] {
        assert_eq!(error.unwrap_err().code, CoreErrorCode::Closed, "{name}");
    }
    let rejected: [Pin<Box<dyn Future<Output = ()>>>; 4] = [
        Box::pin(rejects_code(core.start("created"), CoreErrorCode::Closed)),
        Box::pin(rejects_code(
            core.command(
                "running",
                command(json!({ "type": "future", "extra": true })),
            ),
            CoreErrorCode::Closed,
        )),
        Box::pin(rejects_code(
            core.reply(
                "running",
                QuestionReply::Input {
                    request_id: "q".into(),
                    value: "".into(),
                },
            ),
            CoreErrorCode::Closed,
        )),
        Box::pin(rejects_code(core.stop("running"), CoreErrorCode::Closed)),
    ];
    // All admissions above ran before any await, with no port cleanup or operation effects.
    assert!(port.stops().is_empty());
    assert_eq!(port.starts().len(), 1);
    assert!(port.commands().is_empty());
    assert_eq!(*replies.lock().unwrap(), 0);
    for rejection in rejected {
        rejection.await;
    }
    entered.wait().await;
    assert_eq!(port.stops(), ["running"]);
    assert_eq!(core.shutdown(), shutdown);
    gate.resolve(PortOutcome::Confirmed);
    // `wait` consumes its handle: the memoized result is awaited through an equal fresh call.
    assert_eq!(core.shutdown().await, summary(&["running", "created"]));
    assert_eq!(core.shutdown(), shutdown);
    assert_eq!(port.stops(), ["running"]);
}

#[tokio::test(flavor = "current_thread")]
async fn session_core_shutdown_stores_one_promise_across_deferred_cleanup_port_and_subscriber_reentry()
 {
    let port = fake_port();
    let core = Arc::new(SessionCore::with_port(port.clone() as _));
    core.create("running", None).unwrap();
    core.start("running").await.unwrap();
    let gate = deferred::<PortOutcome>();
    let entered = deferred::<()>();
    let port_reentry: Arc<Mutex<Vec<Pending<ShutdownResult>>>> = Arc::default();
    let subscriber_reentry: Arc<Mutex<Vec<Pending<ShutdownResult>>>> = Arc::default();
    let subscription = core
        .subscribe({
            let (core, subscriber_reentry) = (core.clone(), subscriber_reentry.clone());
            Arc::new(move |event: &CoreEvent| {
                if let CoreEvent::Session { session } = event
                    && session.status == SessionStatus::Stopped
                {
                    subscriber_reentry.lock().unwrap().push(core.shutdown());
                }
            })
        })
        .unwrap();
    port.set_stop({
        let (core, port_reentry, gate, entered) = (
            core.clone(),
            port_reentry.clone(),
            gate.clone(),
            entered.clone(),
        );
        move |_| {
            port_reentry.lock().unwrap().push(core.shutdown());
            entered.resolve(());
            let gate = gate.clone();
            Box::pin(async move { Ok(gate.wait().await) })
        }
    });
    let shutdown = core.shutdown();
    assert_eq!(core.shutdown(), shutdown);
    assert!(port.stops().is_empty());
    assert!(port_reentry.lock().unwrap().is_empty());
    entered.wait().await;
    assert_eq!(port.stops(), ["running"]);
    {
        let reentry = port_reentry.lock().unwrap();
        assert_eq!(reentry.len(), 1);
        assert_eq!(reentry[0], shutdown);
    }
    assert_eq!(core.shutdown(), shutdown);
    assert!(subscriber_reentry.lock().unwrap().is_empty());
    gate.resolve(PortOutcome::Confirmed);
    // `wait` consumes its handle: the memoized result is awaited through an equal fresh call.
    let result = core.shutdown().await;
    assert_eq!(result, summary(&["running"]));
    {
        let reentry = subscriber_reentry.lock().unwrap();
        assert_eq!(reentry.len(), 1);
        assert_eq!(reentry[0], shutdown);
    }
    assert_eq!(core.shutdown(), shutdown);
    assert_eq!(core.shutdown().await, result);
    assert_eq!(port.stops(), ["running"]);
    drop(subscription);
}
