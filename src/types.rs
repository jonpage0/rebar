use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Single MCP content block inside a [`ToolResult`].
///
/// Supports standard `text` blocks while preserving any additional MCP content fields.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContentItem {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ContentItem {
    /// Construct a standard MCP text content item (`{ "type": "text", "text": ... }`).
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            kind: "text".to_string(),
            text: Some(text.into()),
            extra: Map::new(),
        }
    }

    /// Borrow the text payload if this item is a `"text"` block.
    pub fn as_text(&self) -> Option<&str> {
        if self.kind == "text" {
            self.text.as_deref()
        } else {
            None
        }
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Standardized result returned by MCP tools (`tools/call`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolResult {
    pub content: Vec<ContentItem>,
    #[serde(rename = "isError", default, skip_serializing_if = "is_false")]
    pub is_error: bool,
    #[serde(
        rename = "structuredContent",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub structured_content: Option<Value>,
}

impl ToolResult {
    /// Successful single-text tool result.
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentItem::text(text)],
            is_error: false,
            structured_content: None,
        }
    }

    /// Error single-text tool result (`isError: true`).
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ContentItem::text(message)],
            is_error: true,
            structured_content: None,
        }
    }

    /// Successful tool result carrying both content blocks and `structuredContent`.
    pub fn with_structured(content: Vec<ContentItem>, structured: Value) -> Self {
        Self {
            content,
            is_error: false,
            structured_content: Some(structured),
        }
    }

    /// Concatenate all text content blocks separated by newlines.
    pub fn plain_text(&self) -> String {
        self.content
            .iter()
            .filter_map(ContentItem::as_text)
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// MCP tool definition returned by `tools/list`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(
        rename = "outputSchema",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub output_schema: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl McpTool {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
    ) -> Self {
        Self {
            name: name.into(),
            description: Some(description.into()),
            input_schema,
            output_schema: None,
            extra: Map::new(),
        }
    }

    /// Attach a JSON Schema describing the tool's guaranteed non-error `structuredContent`.
    pub fn with_output_schema(mut self, output_schema: Value) -> Self {
        self.output_schema = Some(output_schema);
        self
    }
}

/// Unified error type shared across MCP, workspace, CLI, and tool modules.
#[derive(Debug, thiserror::Error)]
pub enum RebarError {
    #[error("{0}")]
    InvalidInput(String),

    #[error("{0}")]
    NotFound(String),

    #[error("{0}")]
    StaleSnapshot(String),

    #[error("{0}")]
    Cancelled(String),

    #[error("{0}")]
    Unavailable(String),

    #[error("{0}")]
    External(String),

    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Internal(String),
}

pub type RebarResult<T> = Result<T, RebarError>;
