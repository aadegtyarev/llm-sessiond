//! The session core: `core.ts` and the modules it owns, on tokio.
//!
//! The ordering guarantee of `Shared::with` in [core] is publish-after-unlock: the events a
//! guarded step collected are published right after the state mutex is released, before anything
//! else runs. That guarantee relies on the `current_thread` runtime, where no other task can run
//! between the two; on a multi-thread runtime it would not hold.
//! File comments name the TypeScript v0.3.1 sources this crate was ported from; they are in
//! the `v0.3.1` git tag.

pub mod core;
pub mod events;
pub mod harness_registry;
mod harness_session;
pub mod pending;
pub mod types;

pub use llm_sessiond_api::{NativeCommand, QuestionReply};

pub use core::{CommandResult, HarnessEmitter, HarnessPort, SessionCore};
pub use events::{EventPublisher, Subscriber, Subscription, create_event_publisher};
pub use harness_registry::{HarnessPorts, HarnessRegistry, create_harness_registry};
pub use pending::Pending;
pub use types::{
    CoreError, CoreErrorCode, CoreEvent, DisplayValue, HarnessEvent, InteractionEvent,
    NativeQuestion, NativeRecord, NotificationEvent, NotificationLevel, PortOutcome, ReplyOutcome,
    SessionStatus, SessionView, ShutdownResult, ToolEvent,
};
