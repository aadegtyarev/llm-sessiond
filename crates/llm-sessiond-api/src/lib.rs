//! Pure data types and validators of the HTTP contract; no runtime modules.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

pub mod config;
pub mod schema;

pub use config::{ConfigError, DaemonConfig, LaunchOptions, daemon_config};
pub use schema::{
    ApiError, BODY_LIMIT, NativeCommand, QuestionMethod, QuestionReply, command_body, compact_body,
    fields, lexical_id, record, reply_body, session_id,
};
