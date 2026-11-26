//! Provider-neutral conversation messages and model request attachments.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// A tool invocation requested by the model.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-supplied identifier used to correlate the result with this call.
    pub id: String,
    /// Name of the tool to invoke.
    pub name: String,
    /// Parsed JSON arguments. A string carries raw arguments that could not be parsed.
    pub arguments: Value,
}

/// A base64-encoded image attached to a tool result for multimodal models.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    /// MIME type, such as `image/jpeg` or `image/png`.
    pub mime_type: String,
    /// Base64-encoded image bytes.
    pub data: String,
}

/// A model-facing tool outcome.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolResult {
    /// Identifier of the assistant's tool call.
    pub call_id: String,
    /// Name of the requested tool.
    pub name: String,
    /// Text returned by the tool or describing a failure.
    pub content: String,
    /// Whether the tool call failed or was denied.
    pub is_error: bool,
    /// Optional images attached for a model call, omitted from serialization when empty.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<Image>,
}

/// A completed assistant reply, optionally requesting tools.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct AssistantMessage {
    /// Visible text in the reply.
    pub content: String,
    /// Tool calls in the order requested by the model.
    pub tool_calls: Vec<ToolCall>,
    /// Opaque data an adapter can use when replaying the reply.
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_data: Option<Value>,
}

fn present_value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// A conversation message, serialized with a `role` tag.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "role", content = "data", rename_all = "snake_case")]
pub enum Message {
    /// System instructions supplied as a message.
    System(String),
    /// A user turn.
    User(String),
    /// A model reply.
    Assistant(AssistantMessage),
    /// A result for a preceding assistant tool call.
    Tool(ToolResult),
}
