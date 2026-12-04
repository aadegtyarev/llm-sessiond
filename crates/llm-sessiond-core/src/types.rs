use std::fmt;

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Created,
    Starting,
    Running,
    Stopped,
    Failed,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PortOutcome {
    Confirmed,
    Rejected,
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionView {
    pub session_id: String,
    pub status: SessionStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
}

/// A successful local write is NOT evidence of native receipt or consumption.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReplyOutcome {
    Written,
    Rejected,
    Unknown,
}

/// Display payloads are snapshots, not private RPC records or secret-filtered text.
pub type DisplayValue = Value;

/// Native records need no shared protocol discriminator or mandatory backend fields.
pub type NativeRecord = Value;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "phase",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum ToolEvent {
    Start {
        tool_call_id: String,
        tool_name: String,
        args: DisplayValue,
    },
    Update {
        tool_call_id: String,
        tool_name: String,
        args: DisplayValue,
        partial_result: DisplayValue,
    },
    End {
        tool_call_id: String,
        tool_name: String,
        result: DisplayValue,
        is_error: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        duration_ms: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum NotificationLevel {
    Info,
    Warning,
    Error,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "method",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum NotificationEvent {
    SetStatus {
        status_key: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        status_text: Option<String>,
    },
    Notify {
        message: String,
        level: NotificationLevel,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "method",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum NativeQuestion {
    Confirm {
        request_id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout: Option<f64>,
        message: String,
    },
    Select {
        request_id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout: Option<f64>,
        options: Vec<String>,
    },
    Input {
        request_id: String,
        title: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        timeout: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum InteractionEvent {
    Tool {
        #[serde(flatten)]
        tool: ToolEvent,
    },
    Question {
        question: NativeQuestion,
    },
    Notification {
        #[serde(flatten)]
        notification: NotificationEvent,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum HarnessEvent {
    Tool {
        #[serde(flatten)]
        tool: ToolEvent,
    },
    Question {
        question: NativeQuestion,
    },
    Notification {
        #[serde(flatten)]
        notification: NotificationEvent,
    },
    NativeRecord {
        record: NativeRecord,
    },
    Text {
        text: String,
    },
}

impl From<InteractionEvent> for HarnessEvent {
    fn from(event: InteractionEvent) -> Self {
        match event {
            InteractionEvent::Tool { tool } => HarnessEvent::Tool { tool },
            InteractionEvent::Question { question } => HarnessEvent::Question { question },
            InteractionEvent::Notification { notification } => {
                HarnessEvent::Notification { notification }
            }
        }
    }
}

impl HarnessEvent {
    pub fn with_session_id(self, session_id: String) -> CoreEvent {
        match self {
            HarnessEvent::Tool { tool } => CoreEvent::Tool { tool, session_id },
            HarnessEvent::Question { question } => CoreEvent::Question {
                question,
                session_id,
            },
            HarnessEvent::Notification { notification } => CoreEvent::Notification {
                notification,
                session_id,
            },
            HarnessEvent::NativeRecord { record } => CoreEvent::NativeRecord { record, session_id },
            HarnessEvent::Text { text } => CoreEvent::Text { text, session_id },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "kebab-case",
    rename_all_fields = "camelCase"
)]
pub enum CoreEvent {
    Session {
        session: SessionView,
    },
    Tool {
        #[serde(flatten)]
        tool: ToolEvent,
        session_id: String,
    },
    Question {
        question: NativeQuestion,
        session_id: String,
    },
    Notification {
        #[serde(flatten)]
        notification: NotificationEvent,
        session_id: String,
    },
    NativeRecord {
        record: NativeRecord,
        session_id: String,
    },
    Text {
        text: String,
        session_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoreErrorCode {
    Closed,
    DuplicateSession,
    SessionNotFound,
    InvalidState,
    HarnessRejected,
    HarnessUnknown,
}

impl CoreErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            CoreErrorCode::Closed => "closed",
            CoreErrorCode::DuplicateSession => "duplicate-session",
            CoreErrorCode::SessionNotFound => "session-not-found",
            CoreErrorCode::InvalidState => "invalid-state",
            CoreErrorCode::HarnessRejected => "harness-rejected",
            CoreErrorCode::HarnessUnknown => "harness-unknown",
        }
    }
}

impl fmt::Display for CoreErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoreError {
    pub code: CoreErrorCode,
}

impl CoreError {
    pub fn new(code: CoreErrorCode) -> Self {
        CoreError { code }
    }
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.code, f)
    }
}

impl std::error::Error for CoreError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShutdownResult {
    pub stopped_session_ids: Vec<String>,
    pub uncertain_session_ids: Vec<String>,
    pub failed_session_ids: Vec<String>,
}
