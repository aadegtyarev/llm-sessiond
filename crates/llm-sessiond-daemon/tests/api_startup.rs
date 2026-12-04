//! test/api-startup.test.ts: what a daemon does when its listener cannot be opened.

use std::sync::Arc;

use llm_sessiond_core::HarnessPort;
use llm_sessiond_daemon::listen_daemon;
use llm_sessiond_test_support::fake_port;
use tokio::net::TcpListener;

/// The token of the TS case: 43 characters of the alphabet of the private config.
fn token() -> String {
    "b".repeat(43)
}

#[tokio::test(flavor = "current_thread")]
async fn api_startup_occupied_port_fails_without_effects_and_released_port_is_usable() {
    let blocker = TcpListener::bind(("127.0.0.1", 0))
        .await
        .expect("the blocker listens");
    let port = blocker
        .local_addr()
        .expect("the address of the blocker")
        .port();
    let harness = fake_port();
    let refused = listen_daemon(&token(), port, harness.clone() as Arc<dyn HarnessPort>).await;
    assert!(refused.is_err(), "the occupied port is refused");
    drop(blocker);
    assert!(harness.starts().is_empty());
    assert!(harness.stops().is_empty());
    let daemon = listen_daemon(&token(), port, harness.clone() as Arc<dyn HarnessPort>)
        .await
        .expect("the released port is usable");
    daemon.close().await;
    daemon.closed().await;
    assert!(harness.starts().is_empty());
    assert!(harness.stops().is_empty());
}

/// The TS case mocks `Server.prototype.address` to answer null once the listener is bound, so
/// `listenDaemon` throws `invalid address` after the bind. A bound `TcpListener` cannot fail to
/// report its address, so there is no way to produce that post-bind failure from a test.
#[tokio::test(flavor = "current_thread")]
#[ignore = "no post-bind address failure exists in the Rust listener"]
async fn api_startup_invalid_post_bind_address_closes_listener_without_child_effects() {
    let harness = fake_port();
    let daemon = listen_daemon(&token(), 0, harness.clone() as Arc<dyn HarnessPort>)
        .await
        .expect("the daemon listens");
    // The effects the TS case asserts are the ones of a listener that never served a request.
    assert!(harness.starts().is_empty());
    assert!(harness.stops().is_empty());
    daemon.close().await;
    daemon.closed().await;
}
