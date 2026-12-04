//! The daemon of `llm-sessiond`: the HTTP/JSON and SSE server of the local API.
//!
//! The modules mirror the TS files of the daemon: [`request`] is `daemon-request.ts`, [`routes`]
//! is `daemon-routes.ts`, [`stream`] is `daemon-stream.ts` and [`server`] is `daemon.ts`.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

pub mod request;
pub mod routes;
pub mod server;
pub mod stream;

pub use server::{Daemon, DaemonError, HarnessSource, listen_daemon};
pub use stream::{
    STREAM_BYTES, STREAM_CLIENTS, STREAM_FRAMES, StreamEnd, StreamQueue, StreamState,
};
