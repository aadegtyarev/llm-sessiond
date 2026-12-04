//! Claude Code harness: a trusted Native Claude Code stream-json child per session, owned by one
//! `HarnessPort`.
//!
//! [process] launches and stops the child, [wire] frames and correlates its JSONL stream,
//! [events] maps the native stream to display, and [harness] binds them into the port. Claude
//! owns the model, the tools and the permissions; nothing here mirrors them.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

pub mod events;
pub mod harness;
pub mod process;
pub mod wire;

pub use events::{ClaudeEvents, create_claude_events};
pub use harness::{ClaudeHarness, create_claude_harness};
pub use process::{ClaudeExit, ClaudeLaunch, ClaudeProcess, launch_claude};
pub use wire::{ClaudeWire, RecordValue, claude_object, create_claude_wire};
