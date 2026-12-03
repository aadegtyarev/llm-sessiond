use std::panic::{AssertUnwindSafe, catch_unwind};

use llm_sessiond_test_support::fixture_health;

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
