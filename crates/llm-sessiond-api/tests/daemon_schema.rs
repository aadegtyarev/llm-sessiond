use std::fmt::Debug;

use llm_sessiond_api::{ApiError, command_body, compact_body, record};
use serde_json::{Value, json};

fn assert_schema_error<T: Debug>(result: Result<T, ApiError>) {
    let error = result.expect_err("expected a schema error");
    assert_eq!(
        error,
        ApiError {
            status: 400,
            code: "schema".into()
        }
    );
}

// `undefined` from the TS list has no JSON form: the daemon only ever sees parsed JSON.
macro_rules! record_case {
    ($name:ident, $value:expr) => {
        #[test]
        fn $name() {
            assert_schema_error(record(&$value));
        }
    };
}
record_case!(record_rejects_null, Value::Null);
record_case!(record_rejects_array, json!([]));
record_case!(record_rejects_false, json!(false));
record_case!(record_rejects_zero, json!(0));
record_case!(record_rejects_text, json!("text"));

macro_rules! command_body_accepts {
    ($name:ident, $body:expr) => {
        #[test]
        fn $name() {
            let body = $body;
            // Accepted without normalization: the command carries the body as is.
            let command = command_body(body.as_object().unwrap()).unwrap();
            assert_eq!(command.0, *body.as_object().unwrap());
        }
    };
}
macro_rules! command_body_rejects {
    ($name:ident, $body:expr) => {
        #[test]
        fn $name() {
            let body = $body;
            assert_schema_error(command_body(body.as_object().unwrap()));
        }
    };
}
command_body_accepts!(
    command_body_accepts_whitespace_type,
    json!({ "type": " \t\n" })
);
command_body_accepts!(
    command_body_accepts_future_native_with_nested_arbitrary,
    json!({ "type": "future_native", "arbitrary": { "nested": [1, null, "🙂"] } })
);
command_body_accepts!(
    command_body_accepts_control_response_with_extra,
    json!({ "type": "control_response", "response": { "request_id": "q", "response": { "behavior": "deny" } }, "extra": true })
);
command_body_rejects!(command_body_rejects_missing_type, json!({}));
command_body_rejects!(command_body_rejects_empty_type, json!({ "type": "" }));
command_body_rejects!(command_body_rejects_null_type, json!({ "type": null }));
command_body_rejects!(command_body_rejects_zero_type, json!({ "type": 0 }));
command_body_rejects!(command_body_rejects_false_type, json!({ "type": false }));
command_body_rejects!(command_body_rejects_array_type, json!({ "type": [] }));
command_body_rejects!(command_body_rejects_object_type, json!({ "type": {} }));

macro_rules! compact_body_accepts {
    ($name:ident, $body:expr) => {
        #[test]
        fn $name() {
            let body = $body;
            // Accepted without normalization: the validated body is returned as is.
            assert_eq!(
                *compact_body(body.as_object().unwrap()).unwrap(),
                *body.as_object().unwrap()
            );
        }
    };
}
macro_rules! compact_body_rejects {
    ($name:ident, $body:expr) => {
        #[test]
        fn $name() {
            let body = $body;
            assert_schema_error(compact_body(body.as_object().unwrap()));
        }
    };
}
compact_body_accepts!(compact_body_accepts_empty, json!({}));
compact_body_accepts!(
    compact_body_accepts_empty_custom_instructions,
    json!({ "customInstructions": "" })
);
compact_body_accepts!(
    compact_body_accepts_custom_instructions,
    json!({ "customInstructions": "preserve 🙂" })
);
compact_body_rejects!(
    compact_body_rejects_null_custom_instructions,
    json!({ "customInstructions": null })
);
compact_body_rejects!(
    compact_body_rejects_zero_custom_instructions,
    json!({ "customInstructions": 0 })
);
compact_body_rejects!(
    compact_body_rejects_false_custom_instructions,
    json!({ "customInstructions": false })
);
compact_body_rejects!(
    compact_body_rejects_array_custom_instructions,
    json!({ "customInstructions": [] })
);
compact_body_rejects!(
    compact_body_rejects_object_custom_instructions,
    json!({ "customInstructions": {} })
);
compact_body_rejects!(
    compact_body_rejects_type_field,
    json!({ "type": "compact" })
);
compact_body_rejects!(compact_body_rejects_extra_field, json!({ "extra": true }));
compact_body_rejects!(
    compact_body_rejects_custom_instructions_with_extra_field,
    json!({ "customInstructions": "", "extra": true })
);
