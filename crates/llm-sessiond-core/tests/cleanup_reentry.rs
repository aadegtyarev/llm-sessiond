use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use llm_sessiond_core::{
    CoreError, CoreErrorCode, CoreEvent, Pending, PortOutcome, SessionStatus, SessionView,
    ShutdownResult,
};
use llm_sessiond_test_support::{Running, command, deferred, rejects_code, running};
use serde_json::json;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cleanup {
    Stop,
    Shutdown,
}

/// The handle a subscriber keeps for its reentrant cleanup (`Promise<unknown>` in TS).
enum CleanupTask {
    Stop(Pending<Result<SessionView, CoreError>>),
    Shutdown(Pending<ShutdownResult>),
}

/// The port-reentrant stop check the test awaits later (`Promise<void>` in TS).
type Reentry = Pin<Box<dyn Future<Output = ()> + Send>>;

async fn settled_unknown_notification_permits_reentrant(cleanup: Cleanup) {
    let Running { core, port } = running().await;
    let cleanup_task: Arc<Mutex<Option<CleanupTask>>> = Arc::default();
    let subscription = core
        .subscribe({
            let (core, cleanup_task) = (core.clone(), cleanup_task.clone());
            Arc::new(move |event: &CoreEvent| {
                if let CoreEvent::Session { session } = event
                    && session.status == SessionStatus::Unknown
                {
                    let task = match cleanup {
                        Cleanup::Stop => CleanupTask::Stop(core.stop("s1")),
                        Cleanup::Shutdown => CleanupTask::Shutdown(core.shutdown()),
                    };
                    *cleanup_task.lock().unwrap() = Some(task);
                }
            })
        })
        .unwrap();
    port.set_stop({
        let port = port.clone();
        move |_| {
            let port = port.clone();
            Box::pin(async move {
                Ok(if port.stops().len() == 1 {
                    PortOutcome::Unknown
                } else {
                    PortOutcome::Confirmed
                })
            })
        }
    });
    rejects_code(core.stop("s1"), CoreErrorCode::HarnessUnknown).await;
    let task = cleanup_task
        .lock()
        .unwrap()
        .take()
        .expect("reentrant cleanup");
    match task {
        CleanupTask::Stop(handle) => {
            assert_eq!(handle.await.unwrap().status, SessionStatus::Stopped)
        }
        CleanupTask::Shutdown(handle) => assert_eq!(
            handle.await,
            ShutdownResult {
                stopped_session_ids: vec!["s1".into()],
                uncertain_session_ids: Vec::new(),
                failed_session_ids: Vec::new(),
            }
        ),
    }
    assert_eq!(port.stops(), ["s1", "s1"]);
    drop(subscription);
}

async fn pending_explicit_cleanup_guards_concurrent_and_port_reentrant(cleanup: Cleanup) {
    let Running { core, port } = running().await;
    port.set_stop(|_| Box::pin(async { Ok(PortOutcome::Unknown) }));
    rejects_code(core.stop("s1"), CoreErrorCode::HarnessUnknown).await;
    let result = deferred::<PortOutcome>();
    let reentry: Arc<Mutex<Option<Reentry>>> = Arc::default();
    port.set_stop({
        let (core, reentry, result) = (core.clone(), reentry.clone(), result.clone());
        move |_| {
            *reentry.lock().unwrap() = Some(Box::pin(rejects_code(
                core.stop("s1"),
                CoreErrorCode::HarnessUnknown,
            )));
            let result = result.clone();
            Box::pin(async move { Ok(result.wait().await) })
        }
    });
    let cleanup_task = core.stop("s1");
    let reentry = reentry.lock().unwrap().take().expect("port-reentrant stop");
    reentry.await;
    rejects_code(
        core.command(
            "s1",
            command(json!({ "type": "prompt", "message": "private" })),
        ),
        CoreErrorCode::InvalidState,
    )
    .await;
    match cleanup {
        Cleanup::Stop => rejects_code(core.stop("s1"), CoreErrorCode::HarnessUnknown).await,
        Cleanup::Shutdown => assert_eq!(
            core.shutdown().await,
            ShutdownResult {
                stopped_session_ids: Vec::new(),
                uncertain_session_ids: vec!["s1".into()],
                failed_session_ids: Vec::new(),
            }
        ),
    }
    assert_eq!(port.stops(), ["s1", "s1"]);
    result.resolve(PortOutcome::Confirmed);
    assert_eq!(cleanup_task.await.unwrap().status, SessionStatus::Stopped);
    assert_eq!(port.stops(), ["s1", "s1"]);
}

macro_rules! cleanup_cases {
    ($cleanup:ident, $settled:ident, $pending:ident) => {
        #[tokio::test(flavor = "current_thread")]
        async fn $settled() {
            settled_unknown_notification_permits_reentrant(Cleanup::$cleanup).await;
        }

        #[tokio::test(flavor = "current_thread")]
        async fn $pending() {
            pending_explicit_cleanup_guards_concurrent_and_port_reentrant(Cleanup::$cleanup).await;
        }
    };
}
cleanup_cases!(
    Stop,
    settled_unknown_notification_permits_reentrant_stop,
    pending_explicit_cleanup_guards_concurrent_and_port_reentrant_stop
);
cleanup_cases!(
    Shutdown,
    settled_unknown_notification_permits_reentrant_shutdown,
    pending_explicit_cleanup_guards_concurrent_and_port_reentrant_shutdown
);

#[tokio::test(flavor = "current_thread")]
async fn rejected_stop_without_prior_uncertainty_restores_command_admission() {
    let Running { core, port } = running().await;
    port.set_stop(|_| Box::pin(async { Ok(PortOutcome::Rejected) }));
    rejects_code(core.stop("s1"), CoreErrorCode::HarnessRejected).await;
    assert_eq!(core.get("s1").unwrap().status, SessionStatus::Running);
    assert_eq!(
        core.command(
            "s1",
            command(json!({ "type": "prompt", "message": "private" }))
        )
        .await
        .unwrap()["success"],
        true
    );
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_cleanup_after_uncertainty_still_permits_a_later_explicit_confirmation() {
    let Running { core, port } = running().await;
    for kind in [
        PortOutcome::Unknown,
        PortOutcome::Rejected,
        PortOutcome::Confirmed,
    ] {
        port.set_stop(move |_| Box::pin(async move { Ok(kind) }));
        if kind == PortOutcome::Confirmed {
            assert_eq!(
                core.stop("s1").await.unwrap().status,
                SessionStatus::Stopped
            );
        } else {
            rejects_code(
                core.stop("s1"),
                if kind == PortOutcome::Unknown {
                    CoreErrorCode::HarnessUnknown
                } else {
                    CoreErrorCode::HarnessRejected
                },
            )
            .await;
        }
        rejects_code(
            core.command(
                "s1",
                command(json!({ "type": "prompt", "message": "private" })),
            ),
            CoreErrorCode::InvalidState,
        )
        .await;
    }
    assert_eq!(port.stops(), ["s1", "s1", "s1"]);
}
