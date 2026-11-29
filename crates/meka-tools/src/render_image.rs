//! `image_render` tool: turns base64 image data (provided inline or read from a scratchpad entry)
//! into a multimodal Image content block so the provider can view it.

use async_trait::async_trait;
use base64::Engine;
use meka_base::{
    error::{MekaError, Result},
    image::classify_bytes,
    permission::Permission,
};
use meka_provider::ToolDefinition;
use meka_store::Store;

use super::{Tool, ToolOutput, util::optional_str};
use crate::util::build_image_tool_output;

pub(super) struct RenderImageTool {
    pub(crate) site: crate::session::ToolSite,
    pub(crate) store: Store,
    /// See [`crate::scratchpad::load_visible_entry`]: a sub-agent's parent, whose entries in
    /// `inherited_names` it may render. `None` and empty on the root agent's registry.
    pub(crate) parent_session_id: Option<uuid::Uuid>,
    pub(crate) inherited_names: Vec<String>,
}

#[async_trait]
impl Tool for RenderImageTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition {
            name: "image_render".to_string(),
            description: "View a supported raster image from base64 bytes. Supply exactly one of `from_scratchpad` or `base64`; prefer a scratchpad entry for large payloads. Non-native formats are converted to PNG. Requires image input to be enabled.".to_string(),
            parameters: serde_json::json!({
                "type": "object",
                "properties": {
                    "from_scratchpad": {
                        "type": "string",
                        "description": "Name of a scratchpad entry containing base64-encoded image bytes. Preferred for large images."
                    },
                    "base64": {
                        "type": "string",
                        "description": "Base64-encoded image bytes passed inline. Use only for small images; prefer `from_scratchpad` for larger ones."
                    }
                }
            }),
            ..Default::default()
        }
    }

    fn required_permission(&self) -> Permission {
        Permission::Read
    }

    async fn execute(
        &self,
        input: serde_json::Value,
        _context: crate::ToolContext,
    ) -> Result<ToolOutput> {
        let from_scratchpad = optional_str(&input, "from_scratchpad", "image_render")?;
        let inline = optional_str(&input, "base64", "image_render")?;

        let base64_text = match (from_scratchpad, inline) {
            (Some(_), Some(_)) => {
                return Ok(ToolOutput::text(
                    "Error: provide exactly one of `from_scratchpad` or `base64`, not both."
                        .to_string(),
                    true,
                ));
            }
            (None, None) => {
                return Err(MekaError::ToolExecution {
                    tool_name: "image_render".to_string(),
                    message: "missing `from_scratchpad` or `base64` parameter".to_string(),
                });
            }
            (Some(name), None) => {
                let session_id =
                    self.site
                        .session_id
                        .get()
                        .ok_or_else(|| MekaError::ToolExecution {
                            tool_name: "image_render".to_string(),
                            message: "no active session".to_string(),
                        })?;
                crate::scratchpad::load_visible_entry(
                    &self.store,
                    session_id,
                    self.parent_session_id,
                    &self.inherited_names,
                    name,
                    "image_render",
                )
                .await?
            }
            (None, Some(text)) => text.to_string(),
        };

        // Tools that pipe command output into the scratchpad often include a trailing newline;
        // tolerate whitespace around the base64 payload.
        let trimmed = base64_text.trim();
        let bytes = match base64::engine::general_purpose::STANDARD.decode(trimmed) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok(ToolOutput::text(
                    format!("Error: invalid base64 input: {error}"),
                    true,
                ));
            }
        };

        let handling = classify_bytes(&bytes);
        let marker = match from_scratchpad {
            Some(name) => format!("Image rendered from scratchpad \"{name}\""),
            None => "Image rendered from base64 input".to_string(),
        };

        // Off the runtime; same reason as `file_read` and `web_fetch`.
        tokio::task::spawn_blocking(move || build_image_tool_output(&marker, handling, &bytes))
            .await
            .map_err(|error| MekaError::ToolExecution {
                tool_name: "image_render".to_string(),
                message: format!("image decode task failed: {error}"),
            })
    }
}

#[cfg(test)]
mod tests;
