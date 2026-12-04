use std::io::Write;
use std::process::{Command, Stdio};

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

// The daemon CLI is the composition-root binary of a later port stage (`CARGO_BIN_EXE_*` is only
// visible inside that crate); until then the path below is where ./dev.sh build puts it.
const DAEMON_CLI: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../target/debug/llm-sessiond"
);

fn assert_daemon_cli_rejects(argv: &[&str], config: &[u8]) {
    let mut child = Command::new(DAEMON_CLI)
        .args(argv)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The child may exit before reading all of its stdin; that EPIPE is not what is under test.
    let _ = child.stdin.take().unwrap().write_all(config);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, b"");
    assert_eq!(output.stderr, b"daemon startup failed\n");
}

#[test]
#[ignore = "spawns the llm-sessiond binary, which a later stage of the port builds"]
fn daemon_cli_rejects_argv_without_logging_config_or_credential() {
    assert_daemon_cli_rejects(&["daemon", "--unsupported"], TOKEN.as_bytes());
}

#[test]
#[ignore = "spawns the llm-sessiond binary, which a later stage of the port builds"]
fn daemon_cli_rejects_bad_json_without_logging_config_or_credential() {
    // The bare token is the non-JSON stdin from the TS test.
    assert_daemon_cli_rejects(&["daemon"], TOKEN.as_bytes());
}

#[test]
#[ignore = "spawns the llm-sessiond binary, which a later stage of the port builds"]
fn daemon_cli_rejects_oversize_without_logging_config_or_credential() {
    let config = format!("{TOKEN}{}", "x".repeat(65_536));
    assert_daemon_cli_rejects(&["daemon"], config.as_bytes());
}

#[test]
#[ignore = "spawns the llm-sessiond binary, which a later stage of the port builds"]
fn daemon_cli_rejects_invalid_utf8_without_logging_config_or_credential() {
    assert_daemon_cli_rejects(&["daemon"], &[0xff]);
}
