use llm_sessiond_api::{ApiError, QuestionMethod, QuestionReply, reply_body};
use serde_json::{Value, json};

fn body(value: Value) -> serde_json::Map<String, Value> {
    value.as_object().unwrap().clone()
}

#[test]
fn question_reply_serializes_to_exactly_the_documented_shapes() {
    let request_id = || "q".to_owned();
    let cases = [
        (
            QuestionReply::Confirm {
                request_id: request_id(),
                confirmed: true,
            },
            json!({ "requestId": "q", "method": "confirm", "confirmed": true }),
        ),
        (
            QuestionReply::Select {
                request_id: request_id(),
                value: "blue".into(),
            },
            json!({ "requestId": "q", "method": "select", "value": "blue" }),
        ),
        (
            QuestionReply::Input {
                request_id: request_id(),
                value: "hello".into(),
            },
            json!({ "requestId": "q", "method": "input", "value": "hello" }),
        ),
        (
            QuestionReply::Cancelled {
                request_id: request_id(),
                method: QuestionMethod::Confirm,
            },
            json!({ "requestId": "q", "method": "confirm", "cancelled": true }),
        ),
    ];
    for (reply, expected) in cases {
        assert_eq!(serde_json::to_value(&reply).unwrap(), expected);
    }
}

#[test]
fn reply_body_converts_strictly_from_a_validated_object() {
    let request_id = || "q".to_owned();
    assert_eq!(
        reply_body(&body(
            json!({ "requestId": "q", "method": "confirm", "confirmed": false })
        ))
        .unwrap(),
        QuestionReply::Confirm {
            request_id: request_id(),
            confirmed: false
        }
    );
    assert_eq!(
        reply_body(&body(
            json!({ "requestId": "q", "method": "select", "value": "blue" })
        ))
        .unwrap(),
        QuestionReply::Select {
            request_id: request_id(),
            value: "blue".into()
        }
    );
    assert_eq!(
        reply_body(&body(
            json!({ "requestId": "q", "method": "input", "value": "" })
        ))
        .unwrap(),
        QuestionReply::Input {
            request_id: request_id(),
            value: String::new()
        }
    );
    for method in ["confirm", "select", "input"] {
        let reply = reply_body(&body(
            json!({ "requestId": "q", "method": method, "cancelled": true }),
        ))
        .unwrap();
        let expected_method = match method {
            "confirm" => QuestionMethod::Confirm,
            "select" => QuestionMethod::Select,
            _ => QuestionMethod::Input,
        };
        assert_eq!(
            reply,
            QuestionReply::Cancelled {
                request_id: request_id(),
                method: expected_method
            }
        );
    }
    let schema = || ApiError {
        status: 400,
        code: "schema".into(),
    };
    for invalid in [
        json!({ "requestId": "", "method": "confirm", "confirmed": true }),
        json!({ "requestId": "q", "method": "confirm" }),
        json!({ "requestId": "q", "method": "confirm", "confirmed": "yes" }),
        json!({ "requestId": "q", "method": "select", "value": 1 }),
        json!({ "requestId": "q", "method": "input", "value": "x", "extra": 1 }),
        json!({ "requestId": "q", "method": "cancel", "cancelled": true }),
        json!({ "requestId": "q", "method": "confirm", "cancelled": false, "confirmed": true }),
        json!({ "requestId": "q", "method": "confirm", "cancelled": true, "confirmed": true }),
    ] {
        assert_eq!(
            reply_body(invalid.as_object().unwrap()),
            Err(schema()),
            "{invalid}"
        );
    }
}
