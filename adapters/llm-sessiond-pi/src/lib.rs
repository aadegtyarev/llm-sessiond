//! Pi text harness: a trusted Native Pi 1.5 RPC child per session, owned by one `HarnessPort`.
//!
//! [process] launches and stops the child, [wire] frames and correlates its JSONL RPC,
//! [interaction_events] and [questions] whitelist what becomes display, and [harness] binds them
//! into the port. Pi owns the history, settings and agent loop; nothing here mirrors them.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

pub mod harness;
pub mod interaction_events;
pub mod process;
pub mod questions;
pub mod wire;

pub use harness::{PiHarness, create_pi_harness};
pub use process::PiLaunch;
