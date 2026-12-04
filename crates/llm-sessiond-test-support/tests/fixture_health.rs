use std::panic::{AssertUnwindSafe, catch_unwind};

use llm_sessiond_core::{CoreErrorCode, SessionCore};
use llm_sessiond_test_support::{fake_port, fixture_health, rejects_code};

#[test]
fn healthy_operations_return_their_value_and_pass() {
    let health = fixture_health();
    assert_eq!(health.run("start", || 7), 7);
    health.assert_healthy();
}

#[test]
fn failures_are_recorded_per_phase_reraised_and_reported_by_assert_healthy() {
    let health = fixture_health();
    let first = catch_unwind(AssertUnwindSafe(|| {
        health.run("start", || panic!("private diagnostics"))
    }));
    assert!(first.is_err());
    let second = catch_unwind(AssertUnwindSafe(|| {
        health.run("command", || panic!("private diagnostics"))
    }));
    assert!(second.is_err());
    assert_eq!(health.run("stop", || ()), ());
    let report = catch_unwind(AssertUnwindSafe(|| health.assert_healthy()));
    let message = report
        .expect_err("unhealthy fixture")
        .downcast_ref::<String>()
        .cloned()
        .unwrap();
    assert_eq!(
        message,
        "fixture health failure: start: private diagnostics; command: private diagnostics"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn wrapped_port_failures_are_attributed_while_core_still_sees_unknown() {
    let health = fixture_health();
    let port = fake_port();
    // The panic happens at the first suspension point of the scripted stop, not at the call.
    port.set_stop(|_: &str| {
        Box::pin(async {
            tokio::task::yield_now().await;
            panic!("private diagnostics")
        })
    });
    let core = SessionCore::with_port(health.wrap(port.clone() as _));
    core.create("s", None).unwrap();
    core.start("s").await.unwrap();
    rejects_code(core.stop("s"), CoreErrorCode::HarnessUnknown).await;
    let report = catch_unwind(AssertUnwindSafe(|| health.assert_healthy()));
    let message = report
        .expect_err("unhealthy fixture")
        .downcast_ref::<String>()
        .cloned()
        .unwrap();
    assert_eq!(message, "fixture health failure: stop: private diagnostics");
}
