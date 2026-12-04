//! The Claude display mapping: `claude-events.ts`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use llm_sessiond_core::{HarnessEvent, NativeRecord, ToolEvent};
use serde_json::Value;

use crate::wire::claude_object;

/// The display of one native stream: the tools in flight, the partial arguments of every native
/// parent stream, and nothing else. No turn completion, no user/result resolver.
pub struct ClaudeEvents {
    state: Mutex<EventsState>,
    emit: Arc<dyn Fn(HarnessEvent) + Send + Sync>,
}

#[derive(Default)]
struct EventsState {
    /// The tools in flight, by their native id.
    tools: HashMap<String, ToolState>,
    /// The partial arguments, by native parent stream and block index. Block indexes are local to
    /// a parent stream, not to the whole channel.
    assemblies: HashMap<Option<String>, HashMap<BlockIndex, BlockState>>,
}

struct ToolState {
    name: String,
    args: Value,
}

#[derive(Clone)]
struct BlockState {
    id: String,
    json: String,
}

/// The block index of a native stream: the JSON number it was parsed from, as the bits of its
/// `f64`. `4` and `4.0` are one key, and `-0.0` and `0.0` share one, like the JS SameValueZero
/// of the `Map<number, …>`.
type BlockIndex = u64;

/// The key of a native block index; `None` where TS `typeof index !== 'number'`.
fn block_index(value: &Value) -> Option<BlockIndex> {
    let number = value.as_f64()?;
    Some(if number == 0.0 {
        0.0f64.to_bits()
    } else {
        number.to_bits()
    })
}

/// `createClaudeEvents(emit)`: the events of one native stream. The emitter runs without the
/// state lock, so a subscriber may publish back into the core.
pub fn create_claude_events(emit: impl Fn(HarnessEvent) + Send + Sync + 'static) -> ClaudeEvents {
    ClaudeEvents {
        state: Mutex::new(EventsState::default()),
        emit: Arc::new(emit),
    }
}

impl ClaudeEvents {
    /// One native record: the full result, control request and cancellation are published as they
    /// are, the stream text deltas become text, and the tool blocks become tool phases.
    pub fn event(&self, record: &NativeRecord) {
        let mut events = Vec::new();
        {
            let mut state = self.locked();
            state.event(record, &mut events);
        }
        for event in events {
            (self.emit)(event);
        }
    }

    /// `clear()`: the loss of the channel drops every tool and every partial argument.
    pub fn clear(&self) {
        let mut state = self.locked();
        state.tools.clear();
        state.assemblies.clear();
    }

    fn locked(&self) -> MutexGuard<'_, EventsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl EventsState {
    fn event(&mut self, record: &NativeRecord, out: &mut Vec<HarnessEvent>) {
        let kind = record.get("type").and_then(Value::as_str);
        if matches!(
            kind,
            Some("result") | Some("control_request") | Some("control_cancel_request")
        ) {
            out.push(HarnessEvent::NativeRecord {
                record: record.clone(),
            });
        }
        let content = record
            .get("message")
            .and_then(claude_object)
            .and_then(|message| message.get("content"))
            .and_then(Value::as_array);
        if let Some(content) = content {
            if kind == Some("assistant") {
                for block in content {
                    self.tool_use(block, out);
                }
            }
            if kind == Some("user") {
                for block in content {
                    self.tool_result(block, out);
                }
            }
        }
        if kind != Some("stream_event") {
            return;
        }
        let stream = record.get("event").and_then(claude_object);
        let delta = stream
            .and_then(|stream| stream.get("delta"))
            .and_then(claude_object);
        let stream_type = stream
            .and_then(|stream| stream.get("type"))
            .and_then(Value::as_str);
        let delta_type = delta
            .and_then(|delta| delta.get("type"))
            .and_then(Value::as_str);
        if stream_type == Some("content_block_delta")
            && delta_type == Some("text_delta")
            && let Some(text) = delta
                .and_then(|delta| delta.get("text"))
                .and_then(Value::as_str)
        {
            out.push(HarnessEvent::Text {
                text: text.to_owned(),
            });
        }
        // A parent that is neither absent nor a string cannot consume the root's arguments.
        let parent = match record.get("parent_tool_use_id") {
            None | Some(Value::Null) => None,
            Some(Value::String(parent)) => Some(parent.clone()),
            Some(_) => return,
        };
        if stream_type == Some("message_start") || stream_type == Some("message_stop") {
            // Message assembly ends, not native tool execution.
            self.assemblies.remove(&parent);
            return;
        }
        let Some(index) = stream
            .and_then(|stream| stream.get("index"))
            .and_then(block_index)
        else {
            return;
        };
        if stream_type == Some("content_block_start") {
            if let Some(blocks) = self.assemblies.get_mut(&parent) {
                blocks.remove(&index);
            }
            let block = stream
                .and_then(|stream| stream.get("content_block"))
                .and_then(claude_object);
            let usable = block.is_some_and(|block| {
                block.get("type").and_then(Value::as_str) == Some("tool_use")
                    && block.get("id").is_some_and(Value::is_string)
                    && block.get("name").is_some_and(Value::is_string)
                    && block.get("input").and_then(claude_object).is_some()
            });
            if let (true, Some(block)) = (usable, block) {
                self.tool_use(&Value::Object(block.clone()), out);
                self.assemblies.entry(parent.clone()).or_default().insert(
                    index,
                    BlockState {
                        id: block["id"].as_str().unwrap_or_default().to_owned(),
                        json: String::new(),
                    },
                );
            }
        }
        if stream_type == Some("content_block_delta") && delta_type == Some("input_json_delta") {
            let Some(partial_json) = delta
                .and_then(|delta| delta.get("partial_json"))
                .and_then(Value::as_str)
            else {
                return;
            };
            let block = self
                .assemblies
                .get(&parent)
                .and_then(|blocks| blocks.get(&index))
                .cloned();
            let Some(block) = block else {
                return;
            };
            let Some(tool) = self.tools.get(&block.id) else {
                return;
            };
            let tool_name = tool.name.clone();
            let mut args = tool.args.clone();
            let json = format!("{}{partial_json}", block.json);
            if let Some(blocks) = self.assemblies.get_mut(&parent)
                && let Some(block) = blocks.get_mut(&index)
            {
                block.json = json.clone();
            }
            // A native partial JSON fragment is not a malformed wire frame.
            if let Ok(parsed) = serde_json::from_str::<Value>(&json)
                && parsed.is_object()
            {
                args = parsed;
                if let Some(tool) = self.tools.get_mut(&block.id) {
                    tool.args = args.clone();
                }
            }
            out.push(HarnessEvent::Tool {
                tool: ToolEvent::Update {
                    tool_call_id: block.id,
                    tool_name,
                    args,
                    partial_result: Value::String(json),
                },
            });
        }
        // A content block ending is not the execution ending. Only tool_result is.
        if stream_type == Some("content_block_stop") {
            let empty = match self.assemblies.get_mut(&parent) {
                Some(blocks) => {
                    blocks.remove(&index);
                    blocks.is_empty()
                }
                None => false,
            };
            if empty {
                self.assemblies.remove(&parent);
            }
        }
    }

    /// `toolUse(block)`: the first sighting of a native tool id starts it, a later one updates it.
    fn tool_use(&mut self, value: &Value, out: &mut Vec<HarnessEvent>) {
        let Some(block) = claude_object(value) else {
            return;
        };
        if block.get("type").and_then(Value::as_str) != Some("tool_use") {
            return;
        }
        let Some(id) = block.get("id").and_then(Value::as_str) else {
            return;
        };
        let Some(name) = block.get("name").and_then(Value::as_str) else {
            return;
        };
        let Some(input) = block.get("input").and_then(claude_object) else {
            return;
        };
        let args = Value::Object(input.clone());
        let started = !self.tools.contains_key(id);
        self.tools.insert(
            id.to_owned(),
            ToolState {
                name: name.to_owned(),
                args: args.clone(),
            },
        );
        if started {
            out.push(HarnessEvent::Tool {
                tool: ToolEvent::Start {
                    tool_call_id: id.to_owned(),
                    tool_name: name.to_owned(),
                    args,
                },
            });
        } else {
            out.push(HarnessEvent::Tool {
                tool: ToolEvent::Update {
                    tool_call_id: id.to_owned(),
                    tool_name: name.to_owned(),
                    args: args.clone(),
                    partial_result: args,
                },
            });
        }
    }

    /// `toolResult(block)`: only a tool_result of a known tool ends it; a native id alone cannot
    /// invent the missing name and start.
    fn tool_result(&mut self, value: &Value, out: &mut Vec<HarnessEvent>) {
        let Some(block) = claude_object(value) else {
            return;
        };
        if block.get("type").and_then(Value::as_str) != Some("tool_result") {
            return;
        }
        let Some(tool_use_id) = block.get("tool_use_id").and_then(Value::as_str) else {
            return;
        };
        let Some(content) = block.get("content") else {
            return;
        };
        if let Some(is_error) = block.get("is_error")
            && !is_error.is_boolean()
        {
            return;
        }
        let Some(tool) = self.tools.remove(tool_use_id) else {
            return;
        };
        out.push(HarnessEvent::Tool {
            tool: ToolEvent::End {
                tool_call_id: tool_use_id.to_owned(),
                tool_name: tool.name,
                result: content.clone(),
                is_error: block
                    .get("is_error")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                duration_ms: None,
            },
        });
    }
}
