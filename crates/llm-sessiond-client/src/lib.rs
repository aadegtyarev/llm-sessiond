//! The client library of `llm-sessiond`: the HTTP/SSE transport and the CLI of the local API.
//!
//! The modules mirror the TS files: [`transport`] is `api-client.ts` and [`cli`] is `api-cli.ts`.
//! Nothing here launches a process, reconnects, replays or retries.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

pub mod cli;
pub mod transport;

pub use cli::run;
pub use transport::{TransportError, call_api, forward_events, write_output};
