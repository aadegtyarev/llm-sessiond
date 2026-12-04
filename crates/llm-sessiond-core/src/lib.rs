pub mod core;
pub mod events;
pub mod harness_registry;
mod harness_session;
mod lock;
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
