//! The results of an application's own functions, within the cap that every other tool's keep.
//!
//! Text over the cap is stored whole, masked, and the model gets its beginning and its end around
//! a marker that names the file. In a session it is stored with the session's other results, else
//! with the run's. The run has a tool that reads it, which the model is offered once there is
//! something to read.

use async_trait::async_trait;
use ish_caps::mcp::{mcp_output_reader_schema, McpOutputStore};
use ish_data_plane::masking::SecretMasker;
use ish_data_plane::tool_backend::{ToolBackend, ToolCallError, ToolOutput};
use ish_data_plane::types::MessagePart;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Arc;

/// The name of the reader, unless another tool has it.
const READER: &str = "read_tool_output";
/// How the names of the stored files begin.
const STEM: &str = "function-";

/// Where a run keeps the results that were cut.
#[derive(Clone)]
pub struct ToolResults {
    own: Arc<McpOutputStore>,
    reader: String,
}

impl ToolResults {
    /// The place for a run with these tools, and the reader among them. `None`: no tool is the
    /// application's.
    pub(crate) fn mount(tools: &mut HashMap<String, Arc<dyn ToolBackend>>) -> Option<Self> {
        if !tools.values().any(|tool| tool.host_function().is_some()) {
            return None;
        }
        let reader = std::iter::once(READER.to_string())
            .chain((2u32..).map(|n| format!("{READER}_{n}")))
            .find(|name| !tools.contains_key(name))
            .expect("an unused name");
        let results = Self {
            own: Arc::default(),
            reader: reader.clone(),
        };
        tools.insert(reader, Arc::new(ResultReader(results.clone())));
        Some(results)
    }

    /// The session's store in a session's turn, else the run's own.
    fn store(&self) -> Arc<McpOutputStore> {
        crate::session::current_scope()
            .map(|scope| scope.session().stored_results())
            .unwrap_or_else(|| self.own.clone())
    }

    /// What `tool` returned, as the model gets it.
    pub(crate) async fn capped(
        &self,
        tool: &dyn ToolBackend,
        masker: Option<&SecretMasker>,
        result: Result<ToolOutput, ToolCallError>,
    ) -> Result<ToolOutput, ToolCallError> {
        if tool.host_function().is_none() {
            return result;
        }
        let text = |parts: Vec<MessagePart>| ish_caps::mcp::tool_parts_text(&parts);
        match result {
            Ok(mut output) => {
                let parts = std::mem::take(&mut output.parts);
                let (parts, stored) = self.cap(tool.name(), masker, parts).await?;
                output.parts = parts;
                if let Some(stored) = stored {
                    output.truncated = true;
                    output.omitted_chars = stored.omitted_chars as u64;
                    output.raw_bytes = stored.raw_bytes;
                    output.raw_output_path = Some(stored.raw_output_path);
                }
                Ok(output)
            }
            Err(ToolCallError::Recoverable(error)) => {
                let error = vec![MessagePart::text(error)];
                let (parts, _) = self.cap(tool.name(), masker, error).await?;
                Err(ToolCallError::Recoverable(text(parts)))
            }
            Err(ToolCallError::RecoverableObservation(error)) => {
                let error = vec![MessagePart::text(error)];
                let (parts, _) = self.cap(tool.name(), masker, error).await?;
                Err(ToolCallError::RecoverableObservation(text(parts)))
            }
            Err(error) => Err(error),
        }
    }

    async fn cap(
        &self,
        tool: &str,
        masker: Option<&SecretMasker>,
        mut parts: Vec<MessagePart>,
    ) -> Result<(Vec<MessagePart>, Option<ish_caps::ToolOutputRecord>), ToolCallError> {
        let redactor =
            crate::session::current_scope().map(|scope| scope.session().redactor().clone());
        // Before the cut: it could divide a secret.
        for part in &mut parts {
            if let MessagePart::Text { text } = part {
                if let Some(masker) = masker {
                    *text = masker.mask_with_provenance(text, tool);
                }
                if let Some(redactor) = &redactor {
                    *text = redactor.mask(text);
                }
            }
        }
        self.store()
            .cap(STEM, tool, parts, &self.reader)
            .await
            .map_err(ToolCallError::Recoverable)
    }
}

/// Reads the stored results of the application's functions, and nothing else.
struct ResultReader(ToolResults);

#[async_trait]
impl ToolBackend for ResultReader {
    fn name(&self) -> &str {
        &self.0.reader
    }
    fn description(&self) -> &str {
        "Read the full text of a tool result that was cut (the path its omission marker names) with line numbers from 1. Returns up to 2,000 lines or 51,200 bytes; when there is more it ends with `continue with offset=N` (or `offset=N byte_offset=B`)."
    }
    async fn call(&self, arguments: Value) -> Result<String, String> {
        let path = arguments["path"].as_str().unwrap_or_default().to_string();
        let page = self.0.store().read(&self.0.reader, arguments).await;
        page.unwrap_or_else(|| Err(format!("'{path}' is not a stored tool result.")))
    }
    fn schema_json(&self) -> Option<Value> {
        Some(mcp_output_reader_schema())
    }
    fn read_only(&self) -> bool {
        true
    }
    fn available_to_model(&self) -> bool {
        self.0.store().holds(STEM)
    }
}
