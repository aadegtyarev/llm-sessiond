use llm_sessiond_api::{ConfigError, DaemonConfig, LaunchOptions, daemon_config};
use serde_json::json;

// 43 characters of [A-Za-z0-9_-]: the shape of base64url(randomBytes(32)) from the TS test.
const TOKEN: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJ_KL-MNO";

#[test]
fn daemon_config_allows_only_trusted_launch_settings_and_bounded_token_port() {
    let default_config = || DaemonConfig {
        token: TOKEN.into(),
        port: 3000,
        launch: LaunchOptions::default(),
        harnesses: None,
    };
    assert_eq!(
        daemon_config(&json!({ "token": TOKEN })).unwrap(),
        default_config()
    );
    // Parent review fix: `port: null` is documented as "absent", not as a schema error.
    assert_eq!(
        daemon_config(&json!({ "token": TOKEN, "port": null })).unwrap(),
        default_config()
    );
    assert_eq!(
        daemon_config(&json!({ "token": TOKEN, "port": 0 }))
            .unwrap()
            .port,
        0
    );
    for config in [
        json!(null),
        json!([]),
        json!({}),
        json!({ "token": "short" }),
        json!({ "token": TOKEN, "port": -1 }),
        json!({ "token": TOKEN, "port": 1.5 }),
        json!({ "token": TOKEN, "port": 65536 }),
        json!({ "token": TOKEN, "host": "0.0.0.0" }),
        json!({ "token": TOKEN, "launch": { "rawRpc": {} } }),
        json!({ "token": TOKEN, "launch": { "executable": "" } }),
        json!({ "token": TOKEN, "launch": { "prefixArgs": [1] } }),
        json!({ "token": TOKEN, "launch": { "cwd": 1 } }),
        json!({ "token": TOKEN, "launch": { "stopDeadlineMs": 0 } }),
        // { launch: { commandDeadlineMs: Infinity } } from the TS list is not JSON and never reaches the parser.
        json!({ "token": TOKEN, "stateDir": "/private/state" }),
        json!({ "token": TOKEN, "nativeSessionDir": "/private/native" }),
        json!({ "token": TOKEN, "stateDir": "", "nativeSessionDir": "/private/native" }),
        json!({ "token": TOKEN, "stateDir": "/private/state", "nativeSessionDir": 1 }),
        json!({ "token": TOKEN, "native": {} }),
    ] {
        assert_eq!(daemon_config(&config), Err(ConfigError), "{config}");
    }
}

#[test]
fn daemon_config_has_no_history_registry_or_response_wait_deadline_settings() {
    assert_eq!(
        daemon_config(
            &json!({ "token": TOKEN, "stateDir": "/private/state", "nativeSessionDir": "/private/native" })
        ),
        Err(ConfigError)
    );
    assert_eq!(
        daemon_config(&json!({ "token": TOKEN, "launch": { "commandDeadlineMs": 10_000 } })),
        Err(ConfigError)
    );
    assert_eq!(
        daemon_config(&json!({ "token": TOKEN, "launch": {
            "executable": "/usr/bin/node", "prefixArgs": ["fake.ts"], "cwd": "/private/work", "stopDeadlineMs": 500,
        } }))
        .unwrap(),
        DaemonConfig {
            token: TOKEN.into(),
            port: 3000,
            launch: LaunchOptions {
                executable: Some("/usr/bin/node".into()),
                prefix_args: Some(vec!["fake.ts".into()]),
                cwd: Some("/private/work".into()),
                stop_deadline_ms: Some(500.0),
            },
            harnesses: None,
        }
    );
}

// The daemon CLI cases of this file moved to `crates/llm-sessiond/tests/daemon_cli.rs` with the
// binary of Stage 4b: `CARGO_BIN_EXE_*` is only visible inside the crate that builds it.
