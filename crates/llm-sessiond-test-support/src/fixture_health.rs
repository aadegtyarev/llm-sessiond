use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Mutex;

/// Failures belong to the test, independently of Core's exception -> unknown isolation.
#[derive(Debug, Default)]
pub struct FixtureHealth {
    failures: Mutex<Vec<String>>,
}

pub fn fixture_health() -> FixtureHealth {
    FixtureHealth::default()
}

impl FixtureHealth {
    /// Runs one fixture operation; a panic is recorded under `phase` and re-raised as is.
    pub fn run<T>(&self, phase: &str, operation: impl FnOnce() -> T) -> T {
        match catch_unwind(AssertUnwindSafe(operation)) {
            Ok(value) => value,
            Err(payload) => {
                let detail = panic_message(payload.as_ref()).unwrap_or("fixture operation threw");
                self.failures
                    .lock()
                    .unwrap()
                    .push(format!("{phase}: {detail}"));
                resume_unwind(payload)
            }
        }
    }

    pub fn assert_healthy(&self) {
        let failures = self.failures.lock().unwrap();
        assert!(
            failures.is_empty(),
            "fixture health failure: {}",
            failures.join("; ")
        );
    }
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> Option<&str> {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
}
