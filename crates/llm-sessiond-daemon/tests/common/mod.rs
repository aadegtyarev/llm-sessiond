//! The fixture of the daemon tests: `test/api-support.ts`.
//!
//! A daemon over a fake port, a client that speaks to it and the health of the fixture.
#![allow(dead_code)]

use std::sync::Arc;

use llm_sessiond_core::HarnessPort;
use llm_sessiond_daemon::{Daemon, listen_daemon};
use llm_sessiond_test_support::{ApiClient, ClientError, FixtureHealth, fixture_health};
use serde_json::{Value, json};

/// The token of the fixture: 43 characters of the alphabet of the private config.
pub const TOKEN: &str = "daemon-fixture-token-aaaaaaaaaaaaaaaaaaaaaaa";

/// The daemon, its client and the health of the fake port behind it.
pub struct ApiFixture {
    pub client: ApiClient,
    pub token: String,
    pub daemon: Daemon,
    pub health: Arc<FixtureHealth>,
}

impl ApiFixture {
    /// `apiFixture`: a daemon over the given port, on an ephemeral port of its own.
    pub async fn start(port: Arc<dyn HarnessPort>) -> Self {
        let health = fixture_health();
        let daemon = listen_daemon(TOKEN, 0, health.wrap(port))
            .await
            .expect("the daemon listens");
        let client = ApiClient::new(daemon.port(), TOKEN);
        ApiFixture {
            client,
            token: TOKEN.to_owned(),
            daemon,
            health,
        }
    }

    /// `running(id)`: the created and the started session.
    pub async fn running(&self, id: &str) -> Result<Value, ClientError> {
        self.client
            .request("/sessions", Some(&json!({ "sessionId": id })))
            .await?;
        self.client
            .request(&format!("/sessions/{id}/start"), Some(&json!({})))
            .await
    }

    /// The end of the fixture: the daemon is closed and the fake port is healthy.
    pub async fn close(&self) {
        self.daemon.close().await;
        self.daemon.closed().await;
        self.health.assert_healthy();
    }
}
