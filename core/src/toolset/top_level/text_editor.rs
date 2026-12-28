//! `str_replace_based_edit_tool` — Anthropic-compatible text editor.
//! Two backends:
//!
//! - `space:<slug>/...` paths: all four commands route through
//!   `SpaceFs`. Reads (`view`) hit the on-disk library clone; writes
//!   (`create` / `str_replace` / `insert`) enqueue an `UpstreamOp` on
//!   the library lock queue and block until the upstream push lands.
//! - Anything else: forwards verbatim to the agent's attached
//!   sandbox via the `/execute` endpoint.
//!
//! Visibility / authz mirrors [`super::Bash`]:
//! - Visible only to [`AuthSubject::Agent`] / [`AuthSubject::AgentOnBehalfOfUser`].
//! - `view` is read-only → executable with either `SandboxUse` *or*
//!   `SandboxRead`.
//! - `create` / `str_replace` / `insert` mutate state → require
//!   `SandboxUse`. Enforced inside [`TextEditor::edit`] after parsing
//!   the command.
//!
//! `view`'s result is line-numbered for a model (`call`) and exact text
//! for a compose script (`call_from_script`); see [`render_view`]. A
//! `space:` `view` from a script also lifts `SpaceFs`'s
//! `MAX_VIEW_FILE_BYTES` cap — see `SpaceFs::view_file_with_cap`.

use std::sync::{Arc, LazyLock};

use rmcp::model::{CallToolResult, ContentBlock, JsonObject};
use sandbox::{TextEditorAction, TextEditorInput};

use crate::audit::Audit;
use crate::auth::AuthSubject;
use crate::sandbox::Sandboxes;
use crate::space_fs::{FileView, SpaceFs};

use super::super::error::ToolSetsError;
use super::super::traits::TopLevelTool;
use super::{parse_params, schema_for, OutputSchema, TextOutput};

pub struct TextEditor {
    sandboxes: Arc<Sandboxes>,
    space_fs: Arc<SpaceFs>,
}

impl TextEditor {
    pub fn new(sandboxes: Arc<Sandboxes>, space_fs: Arc<SpaceFs>) -> Self {
        Self {
            sandboxes,
            space_fs,
        }
    }

    /// Shared body for `call`/`call_from_script`. `for_model` is one
    /// decision made twice for a `view`: line-numbered + capped at
    /// `MAX_VIEW_FILE_BYTES` for a model, exact text + uncapped for a
    /// script. The mutating commands are unaffected either way.
    async fn edit(
        &self,
        subject: &AuthSubject,
        input: TextEditorInput,
        for_model: bool,
    ) -> Result<CallToolResult, ToolSetsError> {
        Audit::record_action("text_editor");

        let is_mutating = input.is_mutating();

        if SpaceFs::is_space_path(&input.path) {
            let action = input
                .clone()
                .resolve()
                .map_err(|e| ToolSetsError::InvalidArgument(e.to_string()))?;
            let space_result: Option<String> = match action {
                TextEditorAction::View { path, view_range } => {
                    let range = view_range.map(|[s, e]| (s, e));
                    let viewed = if for_model {
                        self.space_fs.view_file(subject, &path, range).await?
                    } else {
                        self.space_fs
                            .view_file_with_cap(subject, &path, range, None)
                            .await?
                    };
                    if let (true, Some((FileView::PastEof { total_lines }, _))) =
                        (for_model, &viewed)
                    {
                        let start = range.map_or(1, |(s, _)| s.max(1));
                        let message = format!(
                            "Edit view: line {start} is past the end of {path} ({total_lines} lines). \
                             Use a view_range starting at or before line {total_lines}, or omit view_range."
                        );
                        let out = TextOutput {
                            output: message.clone(),
                        };
                        return Ok(TEXT_EDITOR_OUTPUT.error(message, &out));
                    }
                    viewed.map(|(view, _stamp)| {
                        let is_dir = matches!(view, FileView::Dir(_));
                        let text = render_view(view, for_model, view_range);
                        if for_model && text.is_empty() {
                            super::read::empty_view_message(&path, is_dir, view_range.is_some())
                        } else {
                            text
                        }
                    })
                }
                TextEditorAction::Create { path, file_text } => self
                    .space_fs
                    .write_file(subject, &path, file_text)
                    .await?
                    .map(|_| format!("Wrote {path}")),
                TextEditorAction::StrReplace {
                    path,
                    old_str,
                    new_str,
                } => self
                    .space_fs
                    .str_replace(subject, &path, old_str, new_str)
                    .await?
                    .map(|_| format!("Replaced text in {path}")),
                TextEditorAction::Insert {
                    path,
                    insert_line,
                    new_str,
                } => self
                    .space_fs
                    .insert_line(subject, &path, insert_line as usize, new_str)
                    .await?
                    .map(|_| format!("Inserted text at line {insert_line} of {path}")),
            };
            if let Some(output) = space_result {
                let out = TextOutput {
                    output: output.clone(),
                };
                return Ok(TEXT_EDITOR_OUTPUT.success(output, &out));
            }
        }

        let sandbox_id = if is_mutating {
            subject
                .writable_sandbox_id()
                .ok_or_else(|| super::sandbox_write_denied(subject, "Edit"))?
        } else {
            subject
                .readable_sandbox_id()
                .ok_or_else(|| super::sandbox_read_denied("Edit"))?
        };
        Audit::record_sandbox_id(sandbox_id);

        let client = if is_mutating {
            self.sandboxes
                .instance_client_for(subject, sandbox_id)
                .await
        } else {
            self.sandboxes
                .instance_client_for_read(subject, sandbox_id)
                .await
        }?;

        let view_range = match input.clone().resolve() {
            Ok(TextEditorAction::View { view_range, .. }) => view_range.map(|[s, e]| {
                let start = s.max(1) as usize;
                let end = if e == -1 { usize::MAX } else { e as usize };
                (start, end)
            }),
            _ => None,
        };
        let is_view = matches!(input.clone().resolve(), Ok(TextEditorAction::View { .. }));

        match client.execute_text_editor(&input).await {
            Ok(resp) => {
                let formatted = if is_view && !resp.is_error && for_model {
                    sandbox::number_lines(&resp.output, view_range)
                } else {
                    resp.output
                };
                let out = TextOutput {
                    output: formatted.clone(),
                };
                Ok(if resp.is_error {
                    TEXT_EDITOR_OUTPUT.error(formatted, &out)
                } else {
                    TEXT_EDITOR_OUTPUT.success(formatted, &out)
                })
            }
            Err(e) => Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "sandbox /execute call failed: {e}"
            ))])),
        }
    }
}

/// A `space:` `view`'s file/dir result, presented for a model
/// (`number: true`, line-numbered) or a compose script (`number: false`,
/// exact text). Directory listings are the same either way.
fn render_view(view: FileView, number: bool, view_range: Option<[i64; 2]>) -> String {
    match view {
        FileView::File(text) if number => {
            let number_range = view_range.map(|[s, e]| {
                let start = s.max(1) as usize;
                let end = if e == -1 { usize::MAX } else { e as usize };
                (start, end)
            });
            sandbox::number_lines(&text, number_range)
        }
        FileView::File(text) => text,
        FileView::Dir(entries) => entries.join("\n"),
        FileView::PastEof { .. } => String::new(),
    }
}

static TEXT_EDITOR_OUTPUT: LazyLock<OutputSchema<TextOutput>> = LazyLock::new(OutputSchema::new);
static TEXT_EDITOR_SCHEMA: LazyLock<serde_json::Value> =
    LazyLock::new(schema_for::<TextEditorInput>);

#[async_trait::async_trait]
impl TopLevelTool for TextEditor {
    fn name(&self) -> &str {
        "Edit"
    }

    fn description(&self) -> &str {
        "Anthropic-compatible text editor. Commands: `view` (read file or list \
         directory), `create` (write a new file), `str_replace` (replace a \
         unique substring), `insert` (insert text at a line). Accepts both \
         in-sandbox absolute paths and `space:<slug>/...` paths from mounted \
         spaces. \
         Notes for `str_replace`: `old_str` must match the file byte-for-byte \
         AND appear exactly once. If you don't already have the file content \
         in context, `view` it first — guessing the surrounding text will \
         fail. Notes for `create`: the path must point at a file, not a \
         directory; to add a folder, create a file inside it (e.g. \
         `<dir>/README.md`)."
    }

    fn input_schema(&self) -> &serde_json::Value {
        &TEXT_EDITOR_SCHEMA
    }

    fn inner_output_schema(&self) -> Option<&serde_json::Value> {
        Some(TEXT_EDITOR_OUTPUT.schema())
    }

    fn is_visible(&self, subject: &AuthSubject) -> bool {
        subject.can_use_agent_file_tools()
    }

    fn validate_arguments(&self, arguments: Option<&JsonObject>) -> Result<(), String> {
        validate_text_editor_arguments(arguments)
    }

    async fn call(
        &self,
        subject: &AuthSubject,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        let input: TextEditorInput = parse_params(arguments)?;
        self.edit(subject, input, true).await
    }

    async fn call_from_script(
        &self,
        subject: &AuthSubject,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        let input: TextEditorInput = parse_params(arguments)?;
        self.edit(subject, input, false).await
    }
}

/// Same deserialize-then-[`TextEditorInput::resolve`] path `call`/
/// `call_from_script` run (via [`parse_params`]), so what pre-dispatch
/// validation flags is exactly what dispatch would have rejected.
fn validate_text_editor_arguments(arguments: Option<&JsonObject>) -> Result<(), String> {
    let args = arguments.ok_or("arguments are required")?;
    let input: TextEditorInput = serde_json::from_value(serde_json::Value::Object(args.clone()))
        .map_err(|e| e.to_string())?;
    input.resolve().map(|_| ()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: serde_json::Value) -> JsonObject {
        v.as_object().expect("object").clone()
    }

    /// The §1.1 production shape: valid JSON, correct top-level fields,
    /// the one large string absent.
    #[test]
    fn validate_text_editor_arguments_rejects_create_missing_file_text() {
        let args = obj(serde_json::json!({
            "command": "create",
            "path": "/tmp/x",
            "view_range": null,
        }));
        let err = validate_text_editor_arguments(Some(&args)).expect_err("missing file_text");
        assert!(err.contains("file_text"), "unexpected error: {err}");
    }

    #[test]
    fn validate_text_editor_arguments_rejects_str_replace_missing_old_str() {
        let args = obj(serde_json::json!({
            "command": "str_replace",
            "path": "/tmp/x",
        }));
        let err = validate_text_editor_arguments(Some(&args)).expect_err("missing old_str");
        assert!(err.contains("old_str"), "unexpected error: {err}");
    }

    #[test]
    fn validate_text_editor_arguments_accepts_complete_create_call() {
        let args = obj(serde_json::json!({
            "command": "create",
            "path": "/tmp/x",
            "file_text": "hello",
        }));
        assert!(validate_text_editor_arguments(Some(&args)).is_ok());
    }

    #[test]
    fn validate_text_editor_arguments_accepts_view_with_no_extra_fields() {
        let args = obj(serde_json::json!({
            "command": "view",
            "path": "/tmp/x",
        }));
        assert!(validate_text_editor_arguments(Some(&args)).is_ok());
    }
}
