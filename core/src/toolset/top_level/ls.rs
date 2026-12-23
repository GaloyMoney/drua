//! `LS` — directory listing. Two backends:
//!
//! - `space:<slug>/...` paths route through `SpaceFs` (no sandbox needed).
//! - Anything else translates `{path, ignore}` into the text editor's
//!   `view` command and forwards to the agent's attached sandbox via
//!   the `/execute` handler.
//!
//! Read-only: executable with either `SandboxUse` or `SandboxRead`.

use std::sync::{Arc, LazyLock};

use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use sandbox::instance_client::ExecuteRequest;
use serde::Deserialize;

use crate::audit::Audit;
use crate::auth::AuthSubject;
use crate::sandbox::Sandboxes;
use crate::space_fs::{DetailedEntry, SpaceFs};

use super::super::error::ToolSetsError;
use super::super::traits::TopLevelTool;
use super::{parse_params, render_detailed, schema_for, EntriesOutput, OutputSchema};

#[derive(Deserialize, schemars::JsonSchema)]
struct LsParams {
    path: String,
    #[serde(default)]
    ignore: Vec<String>,
    /// `space:` paths only — append each file's first-commit and
    /// last-commit dates (`created=`, `modified=`, UTC days).
    /// Directories carry no dates.
    #[serde(default)]
    details: bool,
}

pub struct Ls {
    sandboxes: Arc<Sandboxes>,
    space_fs: Arc<SpaceFs>,
}

impl Ls {
    pub fn new(sandboxes: Arc<Sandboxes>, space_fs: Arc<SpaceFs>) -> Self {
        Self {
            sandboxes,
            space_fs,
        }
    }
}

static LS_SCHEMA: LazyLock<serde_json::Value> = LazyLock::new(schema_for::<LsParams>);
static LS_OUTPUT: LazyLock<OutputSchema<EntriesOutput>> = LazyLock::new(OutputSchema::new);

#[async_trait::async_trait]
impl TopLevelTool for Ls {
    fn name(&self) -> &str {
        "LS"
    }

    fn description(&self) -> &str {
        "List directory contents. Accepts either an in-sandbox path, a \
         `space:<slug>/...` path that reads from the project's mounted spaces, \
         or the bare prefix `space:` (no slug) to enumerate the spaces this \
         agent can address. Pass `details: true` on a `space:` path to get \
         each file's first- and last-commit dates."
    }

    fn input_schema(&self) -> &serde_json::Value {
        &LS_SCHEMA
    }

    fn inner_output_schema(&self) -> Option<&serde_json::Value> {
        Some(LS_OUTPUT.schema())
    }

    fn is_visible(&self, subject: &AuthSubject) -> bool {
        subject.can_use_agent_file_tools()
    }

    fn script_memoizable(&self) -> bool {
        true
    }

    async fn call(
        &self,
        subject: &AuthSubject,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        self.run(subject, arguments, true).await
    }

    async fn call_from_script(
        &self,
        subject: &AuthSubject,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        self.run(subject, arguments, false).await
    }
}

fn empty_dir_message(path: &str) -> String {
    format!("{path} is an empty directory")
}

impl Ls {
    async fn run(
        &self,
        subject: &AuthSubject,
        arguments: Option<JsonObject>,
        for_model: bool,
    ) -> Result<CallToolResult, ToolSetsError> {
        let params: LsParams = parse_params(arguments)?;
        Audit::record_action("ls");

        if params.details {
            let space_entries = self
                .space_fs
                .view_dir_detailed(subject, &params.path)
                .await?;
            if let Some((entries, _stamp)) = space_entries {
                let filtered = filter_ignored_detailed(entries, &params.ignore);
                let (entries, mut text, details) = render_detailed(filtered);
                if for_model && text.is_empty() {
                    text = empty_dir_message(&params.path);
                }
                let out = EntriesOutput { entries, details };
                return Ok(LS_OUTPUT.success(text, &out));
            }
            return Err(ToolSetsError::InvalidArgument(
                "details is only supported for space: paths".into(),
            ));
        }

        let space_entries = self.space_fs.view_dir(subject, &params.path).await?;

        if let Some((entries, _stamp)) = space_entries {
            let filtered = filter_ignored(entries, &params.ignore);
            let mut text = filtered.join("\n");
            if for_model && text.is_empty() {
                text = empty_dir_message(&params.path);
            }
            let out = EntriesOutput {
                entries: filtered,
                details: None,
            };
            return Ok(LS_OUTPUT.success(text, &out));
        }

        let sandbox_id = subject
            .readable_sandbox_id()
            .ok_or_else(|| super::sandbox_read_denied("LS"))?;
        Audit::record_sandbox_id(sandbox_id);

        let client = self
            .sandboxes
            .instance_client_for_read(subject, sandbox_id)
            .await?;

        let req = ExecuteRequest {
            tool: "str_replace_based_edit_tool".to_string(),
            input: serde_json::json!({
                "command": "view",
                "path": params.path,
            }),
        };

        match client.execute(&req).await {
            Ok(resp) => {
                let entries: Vec<String> = resp.output.lines().map(String::from).collect();
                let filtered = filter_ignored(entries, &params.ignore);
                let mut text = filtered.join("\n");
                if for_model && !resp.is_error && text.is_empty() {
                    text = empty_dir_message(&params.path);
                }
                let out = EntriesOutput {
                    entries: filtered,
                    details: None,
                };
                Ok(if resp.is_error {
                    LS_OUTPUT.error(text, &out)
                } else {
                    LS_OUTPUT.success(text, &out)
                })
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "sandbox /execute call failed: {e}"
            ))])),
        }
    }
}

/// Drops empty lines, then any entry whose basename matches an
/// `ignore` pattern (trailing slash-stripped to handle directories).
fn filter_ignored(entries: Vec<String>, ignore: &[String]) -> Vec<String> {
    entries
        .into_iter()
        .filter(|l| !l.is_empty())
        .filter(|name| !is_ignored(name, ignore))
        .collect()
}

/// `filter_ignored`, applied to each entry's `entry` field.
fn filter_ignored_detailed(entries: Vec<DetailedEntry>, ignore: &[String]) -> Vec<DetailedEntry> {
    entries
        .into_iter()
        .filter(|e| !e.entry.is_empty())
        .filter(|e| !is_ignored(&e.entry, ignore))
        .collect()
}

fn is_ignored(name: &str, ignore: &[String]) -> bool {
    let trimmed = name.trim_end_matches('/');
    ignore.iter().any(|ig| ig == trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_dir_message_names_path() {
        assert_eq!(
            empty_dir_message("space:s/empty"),
            "space:s/empty is an empty directory"
        );
    }
}
