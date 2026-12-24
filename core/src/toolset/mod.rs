mod auto_parse_args;
mod config;
mod dispatch;
mod error;
mod inspect;
pub mod searchable;
pub mod top_level;
mod traits;
mod tunnel;
pub(crate) mod wrap;

pub use config::*;
pub use error::*;
pub use searchable::*;
pub use top_level::{
    Bash, CallCatalogTool, ComposeTool, ComposeTypes, DecideTool, Delete, DescribeCatalogTool,
    GlobTool, Grep, Ls, MoveFile, NotesTool, ProjectAgent, ProjectLog, ProjectSandbox, Read,
    SearchCatalog, SkillTool, SpacesTool, SubmitOutputTool, TextEditor, ToolOutputFetch,
    UseSkillTool, WhoAmI, WorkflowTool,
};
pub use traits::*;
pub use tunnel::*;

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use drua_tool_caching::ToolCaching;
use rmcp::model::{CallToolResult, JsonObject};

use crate::audit::Audit;
use crate::auth::AuthSubject;

/// Use Draft 7 for tool clients and keep definitions so Compose can resolve
/// recursive references even when other subschemas are inlined.
fn inline_schema_for<T: schemars::JsonSchema>() -> serde_json::Value {
    let settings = schemars::generate::SchemaSettings::draft07().with(|s| {
        s.inline_subschemas = true;
        s.meta_schema = None;
    });
    let mut schema = settings.into_generator().into_root_schema_for::<T>();
    schema.remove("title");
    schema.to_value()
}

/// Only close the top-level tool object. Nested workflow items keep their
/// own additionalProperties policy.
fn schema_for<T: schemars::JsonSchema>() -> serde_json::Value {
    let mut schema = inline_schema_for::<T>();
    if let Some(obj) = schema.as_object_mut() {
        obj.insert("additionalProperties".into(), false.into());
    }
    schema
}

/// Strict MCP clients expect an object for arbitrary JSON, including
/// array items, even though the boolean schema true is equivalent.
pub(crate) fn any_json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({})
}

pub(crate) fn array_of_any_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
    schemars::json_schema!({ "type": "array", "items": {} })
}

// OpenAI strict-mode invariants: every key in `properties` must appear
// in `required`, and every object must set `additionalProperties: false`.
// `submit_output` ships with `strict: true`, so user-supplied output
// schemas — which may reasonably mark fields as optional — must be lifted
// to that shape. Naturally-optional fields stay semantically optional by
// becoming nullable on the wire.
fn normalize_for_strict(mut value: serde_json::Value) -> serde_json::Value {
    normalize_for_strict_in_place(&mut value);
    value
}

fn normalize_for_strict_in_place(value: &mut serde_json::Value) {
    let Some(obj) = value.as_object_mut() else {
        return;
    };

    if obj.get("type").and_then(|t| t.as_str()) != Some("object") {
        if let Some(items) = obj.get_mut("items") {
            normalize_for_strict_in_place(items);
        }
        return;
    }

    let originally_required: std::collections::HashSet<String> = obj
        .get("required")
        .and_then(|r| r.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    if let Some(props) = obj.get_mut("properties").and_then(|v| v.as_object_mut()) {
        let all_keys: Vec<String> = props.keys().cloned().collect();

        for key in &all_keys {
            let Some(prop) = props.get_mut(key) else {
                continue;
            };
            normalize_for_strict_in_place(prop);

            if !originally_required.contains(key) {
                if let Some(prop_obj) = prop.as_object_mut() {
                    if let Some(t) = prop_obj.get("type").cloned() {
                        let new_type = match t {
                            serde_json::Value::String(s) if s != "null" => {
                                serde_json::json!([s, "null"])
                            }
                            serde_json::Value::Array(mut arr) => {
                                if !arr.iter().any(|v| v.as_str() == Some("null")) {
                                    arr.push(serde_json::json!("null"));
                                }
                                serde_json::Value::Array(arr)
                            }
                            other => other,
                        };
                        prop_obj.insert("type".to_string(), new_type);
                    }
                }
            }
        }

        obj.insert("required".to_string(), serde_json::json!(all_keys));
    } else {
        obj.insert("required".to_string(), serde_json::json!([]));
    }

    obj.insert("additionalProperties".to_string(), serde_json::json!(false));
}

/// A tool call the agent loop must not dispatch: its arguments either never
/// arrived intact (`malformed`) or fail the schema/tool's own required-field
/// check. Produced by [`ToolSets::validate_tool_calls`].
#[derive(Debug, Clone)]
pub struct UnusableToolCall {
    pub id: String,
    pub name: String,
    pub reason: String,
}

/// Checks only the JSON-Schema `required` list against `arguments` — no
/// recursion into nested objects, no type checking (serde does that at
/// dispatch, and a type mismatch is a model error, not a transport one).
/// No `required` array, or `arguments: None` with an empty `required`,
/// is `Ok(())`.
///
/// A `required` key whose own property schema allows `null`
/// ([`is_nullable_property`]) is skipped: `top_level_tool_defs`'s strict-
/// mode normalization (`normalize_for_strict_in_place`) lists every
/// property as `required` and makes the originally-optional ones
/// nullable instead, so the schema the model was shown is stricter than
/// what dispatch actually validates against (`submit_output`'s real
/// `OutputSchema::validate`, in particular). Treating that wire-format
/// artifact as a hard requirement would flag calls that genuinely omit
/// an optional field — not a provider that stripped bytes.
fn schema_required_check(
    schema: &serde_json::Value,
    arguments: Option<&JsonObject>,
) -> Result<(), String> {
    let Some(required) = schema.get("required").and_then(|r| r.as_array()) else {
        return Ok(());
    };
    let properties = schema.get("properties").and_then(|p| p.as_object());
    for key in required {
        let Some(key) = key.as_str() else { continue };
        if is_nullable_property(properties, key) {
            continue;
        }
        let present = arguments.is_some_and(|a| a.contains_key(key));
        if !present {
            return Err(format!("'{key}' is required"));
        }
    }
    Ok(())
}

fn is_nullable_property(
    properties: Option<&serde_json::Map<String, serde_json::Value>>,
    key: &str,
) -> bool {
    let Some(schema) = properties.and_then(|p| p.get(key)) else {
        return false;
    };
    if type_allows_null(schema.get("type")) {
        return true;
    }
    // schemars emits `Option<T>` for non-primitive `T` (a `$ref`, enum, or
    // other type without a top-level `type` keyword) as `anyOf`/`oneOf` with
    // a `{"type": "null"}` branch rather than folding `null` into `type`.
    ["anyOf", "oneOf"]
        .into_iter()
        .filter_map(|combinator| schema.get(combinator)?.as_array())
        .any(|variants| variants.iter().any(|v| type_allows_null(v.get("type"))))
}

fn type_allows_null(ty: Option<&serde_json::Value>) -> bool {
    match ty {
        Some(serde_json::Value::String(s)) => s == "null",
        Some(serde_json::Value::Array(types)) => types.iter().any(|t| t.as_str() == Some("null")),
        _ => false,
    }
}

pub struct ToolSets {
    compose: RwLock<Option<Arc<ComposeTool>>>,
    sets: Arc<RwLock<Vec<Arc<dyn SearchableToolSet>>>>,
    top_level: Arc<RwLock<HashMap<String, Arc<dyn TopLevelTool>>>>,
    /// `None` only in tests without a DB pool.
    audit: Option<Arc<Audit>>,
    /// `None` only in tests without a DB pool.
    tool_caching: Option<Arc<ToolCaching>>,
    /// See [`ToolSetsConfig::tunnel_log_tools`]. Held here because tunnel
    /// toolsets are built long after `init`, from connector registrations.
    tunnel_log_tools: HashMap<String, Vec<String>>,
    init_errors: Vec<(String, String)>,
}

impl ToolSets {
    pub async fn init(
        config: ToolSetsConfig,
        audit: Option<Arc<Audit>>,
        github_app: Option<Arc<github_app::GitHubAppTokenProvider>>,
        tool_caching: Option<Arc<ToolCaching>>,
    ) -> Result<Self, ToolSetsError> {
        let mut sets: Vec<Arc<dyn SearchableToolSet>> = Vec::new();
        let mut init_errors: Vec<(String, String)> = Vec::new();

        for upstream in &config.mcp_upstreams {
            match UpstreamToolSet::init(upstream, github_app.as_ref()).await {
                Ok(ts) => {
                    sets.push(Arc::new(ts));
                }
                Err(e) => {
                    init_errors.push((upstream.name.clone(), e.to_string()));
                }
            }
        }

        if config.concourse.enabled
            && !config.concourse.url.is_empty()
            && !config.concourse.username.is_empty()
        {
            let client = concourse_client::ConcourseClient::new(
                &config.concourse.url,
                config.concourse.team.clone(),
                config.concourse.username.clone(),
                config.concourse.password.clone(),
            )?;
            sets.push(Arc::new(ConcourseToolSet::new(client)));
            tracing::info!(url = %config.concourse.url, "Concourse toolset initialized");
        }

        if config.zenduty.enabled && !config.zenduty.api_token.is_empty() {
            match zenduty_client::ZendutyClient::new(&config.zenduty.url, &config.zenduty.api_token)
            {
                Ok(client) => {
                    let default_team = if config.zenduty.default_team.is_empty() {
                        None
                    } else {
                        Some(config.zenduty.default_team.clone())
                    };
                    sets.push(Arc::new(ZendutyToolSet::new(client, default_team)));
                    tracing::info!(
                        url = %config.zenduty.url,
                        "Zenduty toolset initialized"
                    );
                }
                Err(e) => {
                    init_errors.push(("zenduty".to_string(), e.to_string()));
                }
            }
        }

        let sets = Arc::new(RwLock::new(sets));
        let top_level: Arc<RwLock<HashMap<String, Arc<dyn TopLevelTool>>>> =
            Arc::new(RwLock::new(HashMap::new()));

        let search = Arc::new(SearchCatalog::new(Arc::clone(&sets)));
        let describe = Arc::new(DescribeCatalogTool::new(Arc::clone(&sets)));
        let call = Arc::new(CallCatalogTool::new(
            Arc::clone(&sets),
            Arc::clone(&top_level),
            tool_caching.clone(),
        ));
        let compose_types = Arc::new(ComposeTypes::new(Arc::clone(&sets), Arc::clone(&top_level)));
        let whoami = Arc::new(WhoAmI::new());

        {
            let mut map = top_level.write().expect("top_level lock poisoned");
            map.insert(search.name().to_string(), search as Arc<dyn TopLevelTool>);
            map.insert(
                describe.name().to_string(),
                describe as Arc<dyn TopLevelTool>,
            );
            map.insert(call.name().to_string(), call as Arc<dyn TopLevelTool>);
            map.insert(
                compose_types.name().to_string(),
                compose_types as Arc<dyn TopLevelTool>,
            );
            map.insert(whoami.name().to_string(), whoami as Arc<dyn TopLevelTool>);
            if let Some(ref tc) = tool_caching {
                let fetch = Arc::new(ToolOutputFetch::new(Arc::clone(tc)));
                map.insert(fetch.name().to_string(), fetch as Arc<dyn TopLevelTool>);
            }
        }

        Ok(Self {
            compose: RwLock::new(None),
            sets,
            top_level,
            audit,
            tool_caching,
            tunnel_log_tools: config.tunnel_log_tools.clone(),
            init_errors,
        })
    }

    /// Tools that dump raw logs on a tunnel-registered toolset, by the
    /// name the connector registered it under.
    pub fn tunnel_log_tools(&self, toolset_name: &str) -> Vec<String> {
        self.tunnel_log_tools
            .get(toolset_name)
            .cloned()
            .unwrap_or_default()
    }

    /// The whole map, for building a batch of tunnel toolsets at once.
    pub fn all_tunnel_log_tools(&self) -> HashMap<String, Vec<String>> {
        self.tunnel_log_tools.clone()
    }

    /// Log upstream init results. Must be called from OUTSIDE
    /// `ToolSets::init` — rmcp's `serve_inner` captures
    /// `tracing::Span::current()` and instruments a long-lived background
    /// task with it. That task holds the span open for the MCP
    /// connection's lifetime, so `tracing-opentelemetry` never exports it
    /// (spans export only on close, i.e. when all handles are dropped).
    #[tracing::instrument(name = "domain.toolset.init_summary", skip_all)]
    pub fn log_init_summary(&self) {
        let sets = self.sets.read().expect("toolset lock poisoned");
        for set in sets.iter() {
            tracing::info!(
                upstream.name = set.name(),
                upstream.prefix = set.prefix(),
                upstream.tools = set.tools().len(),
                upstream.category = set.category(),
                "MCP upstream initialized"
            );
        }
        for (name, error) in &self.init_errors {
            tracing::error!(
                upstream.name = %name,
                error = %error,
                "Failed to initialize MCP upstream"
            );
        }
    }

    /// Register compose once its space-read dependency is available.
    pub fn register_compose(&self, config: ComposeConfig, space_fs: Arc<crate::space_fs::SpaceFs>) {
        let compose = Arc::new(ComposeTool::new(
            Arc::clone(&self.sets),
            Arc::clone(&self.top_level),
            self.audit.clone(),
            self.tool_caching.clone(),
            config,
            space_fs,
        ));
        self.top_level
            .write()
            .expect("top_level lock poisoned")
            .insert("compose".into(), compose.clone());
        *self.compose.write().expect("compose lock poisoned") = Some(compose);
    }

    /// Dispatch `compose` for a `script_step`, scoped by `for_script`'s
    /// per-call overrides. `max_tool_calls`/`timeout_ms` are `None` when
    /// the step didn't specify one, in which case `for_script` falls
    /// back to the `script_step` config ceiling.
    pub(crate) async fn call_compose_for_workflow(
        &self,
        subject: &AuthSubject,
        script: String,
        max_tool_calls: Option<usize>,
        timeout_ms: Option<u64>,
    ) -> Result<CallToolResult, ToolSetsError> {
        let tool = self
            .compose
            .read()
            .expect("compose lock poisoned")
            .as_ref()
            .map(|tool| Arc::new(tool.for_script(max_tool_calls, timeout_ms)))
            .ok_or_else(|| ToolSetsError::ToolNotFound("compose".into()))?;
        let arguments = JsonObject::from_iter([("script".into(), script.into())]);
        self.call_top_level_instance(subject, tool, Some(arguments))
            .await
    }

    /// Uses interior mutability so tools can be registered after the
    /// `ToolSets` is wrapped in an `Arc`.
    pub fn register_top_level(&self, tool: impl TopLevelTool + 'static) {
        let tool: Arc<dyn TopLevelTool> = Arc::new(tool);
        let name = tool.name().to_string();
        tracing::info!(name = %name, "Registered top-level tool");
        self.top_level
            .write()
            .expect("top_level lock poisoned")
            .insert(name, tool);
    }

    pub fn register_searchable(&self, toolset: impl SearchableToolSet + 'static) {
        let toolset: Arc<dyn SearchableToolSet> = Arc::new(toolset);
        let mut sets = self.sets.write().expect("toolset lock poisoned");
        tracing::info!(
            name = toolset.name(),
            category = toolset.category(),
            tools = toolset.tools().len(),
            "Late-registered toolset"
        );
        sets.push(toolset);
    }

    /// Atomically replace every tunnel toolset currently registered under
    /// `deployment_id` with `new_sets`. Done under a single write lock, which:
    ///
    /// 1. closes the overlap window between a new connector's registration
    ///    and the evicted connector's cleanup — without this, first-match
    ///    routing in the append-only vec would temporarily send calls to
    ///    the dying connector;
    /// 2. prevents duplicate toolset names for a deployment, so
    ///    `describe_tool` / `search_tools` never show two copies of the
    ///    same entry during takeover.
    ///
    /// The evicted loop's later [`Self::unregister_searchable_by_session`]
    /// call will find nothing matching its own session_id and no-op,
    /// leaving the freshly-registered entries intact.
    pub fn replace_tunnel_toolsets(
        &self,
        deployment_id: &str,
        new_sets: Vec<Arc<dyn SearchableToolSet>>,
    ) {
        let mut sets = self.sets.write().expect("toolset lock poisoned");
        let before = sets.len();
        sets.retain(|s| match s.scope() {
            Some(ToolSetScope::Tunnel {
                deployment_id: d, ..
            }) => d != deployment_id,
            _ => true,
        });
        let removed = before - sets.len();
        let added = new_sets.len();
        sets.extend(new_sets);
        tracing::info!(
            deployment_id = %deployment_id,
            removed,
            added,
            "Replaced tunnel toolsets"
        );
    }

    pub fn install_proxy_toolsets(
        &self,
        deployment_id: &str,
        new_sets: Vec<Arc<dyn SearchableToolSet>>,
    ) -> bool {
        let mut sets = self.sets.write().expect("toolset lock poisoned");
        let has_local = sets.iter().any(|s| {
            matches!(
                s.scope(),
                Some(ToolSetScope::Tunnel { deployment_id: d, route: TunnelRoute::Owned, .. })
                    if d == deployment_id
            )
        });
        if has_local {
            tracing::debug!(
                deployment_id = %deployment_id,
                "Skipping proxy install - owned entry present"
            );
            return false;
        }
        let before = sets.len();
        sets.retain(|s| {
            !matches!(
                s.scope(),
                Some(ToolSetScope::Tunnel { deployment_id: d, route: TunnelRoute::Proxy, .. })
                    if d == deployment_id
            )
        });
        let removed = before - sets.len();
        let added = new_sets.len();
        sets.extend(new_sets);
        tracing::info!(
            deployment_id = %deployment_id,
            removed,
            added,
            "Installed proxy tunnel toolsets"
        );
        true
    }

    pub fn proxy_deployment_ids(&self) -> std::collections::HashSet<String> {
        let sets = self.sets.read().expect("toolset lock poisoned");
        let mut ids = std::collections::HashSet::new();
        for s in sets.iter() {
            if let Some(ToolSetScope::Tunnel {
                deployment_id,
                route: TunnelRoute::Proxy,
                ..
            }) = s.scope()
            {
                ids.insert(deployment_id.clone());
            }
        }
        ids
    }

    pub fn remove_proxy_toolsets(&self, deployment_id: &str) {
        let mut sets = self.sets.write().expect("toolset lock poisoned");
        let before = sets.len();
        sets.retain(|s| {
            !matches!(
                s.scope(),
                Some(ToolSetScope::Tunnel { deployment_id: d, route: TunnelRoute::Proxy, .. })
                    if d == deployment_id
            )
        });
        let removed = before - sets.len();
        if removed > 0 {
            tracing::info!(
                deployment_id = %deployment_id,
                removed,
                "Removed proxy tunnel toolsets"
            );
        }
    }

    pub fn unregister_searchable_by_session(&self, session_id: uuid::Uuid) {
        let mut sets = self.sets.write().expect("toolset lock poisoned");
        let before = sets.len();
        sets.retain(|s| match s.scope() {
            Some(ToolSetScope::Tunnel {
                session_id: sid, ..
            }) => *sid != session_id,
            _ => true,
        });
        let removed = before - sets.len();
        if removed > 0 {
            tracing::info!(
                session_id = %session_id,
                removed,
                "Unregistered toolsets for session"
            );
        }
    }

    /// Human-readable summary used as the MCP server's `instructions` payload.
    /// Lists every registered toolset without filtering — the MCP gateway has
    /// no per-client auth context at protocol-init time, and per-call paths
    /// (`list_tools`, `search_tools`, dispatch) enforce visibility.
    pub fn mcp_gateway_info(&self) -> String {
        self.render_gateway_info(|_| true)
    }

    /// Subject-filtered variant of [`Self::mcp_gateway_info`] for callers
    /// that have an `AuthSubject` available (e.g. agent system prompts).
    /// Only toolsets whose `SearchableToolSet::is_visible(subject)` returns
    /// `true` are listed.
    pub fn mcp_gateway_info_for(&self, subject: &AuthSubject) -> String {
        self.render_gateway_info(|set| set.is_visible(subject))
    }

    fn render_gateway_info(&self, include: impl Fn(&dyn SearchableToolSet) -> bool) -> String {
        let sets = self.sets.read().expect("toolset lock poisoned");
        let mut lines = vec![
            "Tools from upstream services are available via progressive disclosure:".to_string(),
            "1. search_tools — discover tools by keyword or category".to_string(),
            "2. describe_tool — get full parameter schema before calling".to_string(),
            "3. call_tool — execute with proper arguments".to_string(),
            String::new(),
            "Available toolsets:".to_string(),
        ];
        for set in sets.iter().filter(|s| include(s.as_ref())) {
            lines.push(format!(
                "  {} ({}, {} tools) — {}",
                set.name(),
                set.category(),
                set.tools().len(),
                set.category_description(),
            ));
        }
        lines.join("\n")
    }

    /// Top-level tools visible to `subject`. Included iff
    /// [`TopLevelTool::is_visible`] returns `true`.
    /// Visible top-level tool *trait objects* for a subject. Used by
    /// the MCP gateway and other consumers that need the raw tool
    /// definitions; the agent layer should use [`Self::top_level_tool_defs`]
    /// which also applies per-agent schema substitutions (e.g.
    /// `submit_output`).
    pub fn top_level_tool_arcs(
        &self,
        subject: &AuthSubject,
    ) -> impl Iterator<Item = Arc<dyn TopLevelTool>> {
        let map = self.top_level.read().expect("top_level lock poisoned");
        map.values()
            .filter(|t| t.is_visible(subject))
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
    }

    /// Resolve a top-level tool that satisfies the workflow
    /// `tool_step` contract: must be registered, `composable:
    /// true`, and declare an `output_schema()`. Both parse-time
    /// validation (`Workflows::validate_steps`) and the runtime
    /// executor (`Executor::execute_tool_step`) call this so the
    /// rules are declared in one place — tool authors changing
    /// `composable()` or dropping `output_schema()` ripple
    /// identically through both layers.
    ///
    /// Bypasses [`TopLevelTool::is_visible`] — visibility is for
    /// catalogue listing, not for workflow dispatch.
    pub fn find_for_workflow(
        &self,
        name: &str,
    ) -> Result<Arc<dyn TopLevelTool>, WorkflowToolLookupError> {
        let tool = {
            let map = self.top_level.read().expect("top_level lock poisoned");
            map.get(name).cloned()
        }
        .ok_or_else(|| WorkflowToolLookupError::NotRegistered(name.to_string()))?;
        if !tool.composable() {
            return Err(WorkflowToolLookupError::NotComposable(name.to_string()));
        }
        if tool.output_schema().is_none() {
            return Err(WorkflowToolLookupError::NoOutputSchema(name.to_string()));
        }
        Ok(tool)
    }

    /// Visible top-level tools converted to wire `ToolDefinition`s
    /// for the session layer. When `output_schema` is `Some` the
    /// `submit_output` entry's `input_schema` is replaced with the
    /// agent's per-step schema (overriding the global tool's
    /// permissive placeholder); strict mode is also enabled.
    pub fn top_level_tool_defs(
        &self,
        subject: &AuthSubject,
        output_schema: Option<&crate::workflow::OutputSchema>,
    ) -> Vec<crate::agent::session::message::ToolDefinition> {
        use crate::agent::session::message::{ToolDefinition, SUBMIT_OUTPUT_TOOL_NAME};

        let mut defs: Vec<ToolDefinition> = self
            .top_level_tool_arcs(subject)
            .map(|t| ToolDefinition::from(llm::prompt::Tool::from(t.as_ref())))
            .collect();

        if let Some(schema) = output_schema {
            let real_input_schema = normalize_for_strict(
                serde_json::to_value(schema.root_schema())
                    .expect("OutputSchema serialises to JSON"),
            );
            let real_def = ToolDefinition {
                name: SUBMIT_OUTPUT_TOOL_NAME.to_string(),
                description: Some(
                    "Call this exactly once to record this step's structured \
                     result and finish the step."
                        .to_string(),
                ),
                input_schema: real_input_schema,
                strict: true,
            };
            match defs.iter().position(|t| t.name == SUBMIT_OUTPUT_TOOL_NAME) {
                Some(idx) => defs[idx] = real_def,
                None => defs.push(real_def),
            }
        }

        defs
    }

    /// Pre-dispatch structural check (D1): flags tool calls whose arguments
    /// could not possibly have succeeded, so the caller can discard the
    /// whole response instead of recording a call it already knows will
    /// fail. Applies the same normalisations dispatch applies (schema-driven
    /// arg coercion, `{arguments: {…}}` envelope recovery) so nothing this
    /// flags would have been recovered by [`Self::call_top_level_instance`].
    /// Judges `required` against `prompt_tools` (the schema the model was
    /// shown) when the tool's name appears there, since some tools (e.g.
    /// `submit_output`) register a permissive placeholder and have their
    /// real schema substituted only into the prompt.
    pub fn validate_tool_calls(
        &self,
        calls: &[llm::RequestToolUse],
        malformed: &[llm::MalformedToolCall],
        prompt_tools: &[llm::prompt::Tool],
    ) -> Vec<UnusableToolCall> {
        let mut out: Vec<UnusableToolCall> = malformed
            .iter()
            .map(|m| UnusableToolCall {
                id: m.id.clone(),
                name: m.name.clone(),
                reason: format!(
                    "arguments were not valid JSON ({} bytes: {})",
                    m.buffer_bytes, m.error
                ),
            })
            .collect();

        let map = self.top_level.read().expect("top_level lock poisoned");
        for call in calls {
            if malformed.iter().any(|m| m.id == call.id) {
                continue;
            }
            let Some(tool) = map.get(&call.name) else {
                continue; // unknown tool: model error, dispatch reports it
            };
            let Some(mut args) = call.input.as_object().cloned() else {
                continue;
            };
            let shown_schema = prompt_tools
                .iter()
                .find(|t| t.name == call.name)
                .map(|t| &t.input_schema);
            let schema = shown_schema.unwrap_or_else(|| tool.input_schema());
            auto_parse_args::coerce_args_to_schema(&mut args, tool.input_schema());

            let judge = |a: &JsonObject| -> Result<(), String> {
                schema_required_check(schema, Some(a))?;
                tool.validate_arguments(Some(a))
            };
            if judge(&args).is_ok() {
                continue;
            }
            if let Some(inner) =
                crate::arguments_envelope::strip_for_dispatch(&args, tool.input_schema())
            {
                if judge(&inner).is_ok() {
                    continue;
                }
            }
            out.push(UnusableToolCall {
                id: call.id.clone(),
                name: call.name.clone(),
                reason: judge(&args).expect_err("just failed above"),
            });
        }
        out
    }

    /// Records an audit entry when an [`Audit`] has been wired via [`set_audit`].
    pub async fn call_top_level_tool(
        &self,
        subject: &AuthSubject,
        name: &str,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        let tool = {
            let map = self.top_level.read().expect("top_level lock poisoned");
            dispatch::candidate_tool_names(name)
                .iter()
                .find_map(|c| map.get(c))
                .map(Arc::clone)
                .ok_or_else(|| ToolSetsError::ToolNotFound(name.to_string()))?
        };

        self.call_top_level_instance(subject, tool, arguments).await
    }

    async fn call_top_level_instance(
        &self,
        subject: &AuthSubject,
        tool: Arc<dyn TopLevelTool>,
        arguments: Option<JsonObject>,
    ) -> Result<CallToolResult, ToolSetsError> {
        use es_entity::context::{EventContext, WithEventContext};
        let name = tool.name().to_owned();
        let name = name.as_str();
        let seed = {
            let ctx = EventContext::current();
            ctx.data()
        };

        let audit = self.audit.clone();
        let tool_caching = self.tool_caching.clone();

        async move {
            Audit::record_subject(subject);
            Audit::record_entrypoint(format!("mcp: {}", name));
            Audit::record_action(name);
            Audit::record_interaction_type(crate::audit::primitives::InteractionType::McpCall);

            // Some MCP clients JSON-encode complex nested args as strings.
            // Auto-parse them in place against the tool's input schema before
            // dispatch, so per-tool deserialization sees the intended shape.
            let arguments = arguments.map(|mut args| {
                auto_parse_args::coerce_args_to_schema(&mut args, tool.input_schema());
                args
            });

            let args_value = arguments
                .as_ref()
                .map(|a| serde_json::Value::Object(a.clone()));
            Audit::record_metadata(serde_json::json!({
                "tool_name": name,
                "arguments": args_value,
            }));

            let default_cache = tool.default_tool_caching();
            let output_shape = tool.output_shape();
            // Cheap to compute upfront (fast `None` unless the args are
            // exactly a lone `{arguments: {…}}` wrapper), so `arguments` can
            // move into the first call without a clone.
            let recovery_inner = arguments.as_ref().and_then(|a| {
                crate::arguments_envelope::strip_for_dispatch(a, tool.input_schema())
            });
            let start = std::time::Instant::now();
            let mut raw_result = tool.call(subject, arguments).await;

            // Recover the `{arguments: {…}}` envelope some models emit: if the
            // call failed and the args were that wrapper, retry once with the
            // inner object — the shape the model meant.
            if call_failed(&raw_result) {
                if let Some(inner) = recovery_inner {
                    let retry = tool.call(subject, Some(inner)).await;
                    if !call_failed(&retry) {
                        tracing::warn!(
                            tool = name,
                            "recovered from `arguments` envelope; retried with unwrapped args",
                        );
                        raw_result = retry;
                    }
                }
            }
            Audit::record_duration(start);

            let final_result = match raw_result {
                Ok(raw) => {
                    record_result_outcome(&raw);
                    let raw = fill_empty_result(name, raw);
                    let cached = match (default_cache, tool_caching.as_ref()) {
                        (true, Some(tc)) => {
                            let args_for_cache = args_value
                                .clone()
                                .unwrap_or_else(|| serde_json::Value::Object(Default::default()));
                            tc.cache(subject, name, &args_for_cache, raw, output_shape)
                                .await?
                                .result
                        }
                        _ => raw,
                    };
                    Audit::record_tokens(estimate_tokens(&cached));
                    Ok(cached)
                }
                Err(e) => {
                    Audit::record_error(e.to_string());
                    Err(e)
                }
            };

            if let Some(audit) = &audit {
                audit.record_from_context();
            }

            final_result
        }
        .with_event_context(seed)
        .await
    }
}

/// Gives a model-facing success with no output a fixed placeholder so it
/// never reads an empty result as "nothing happened". Never echoes payloads.
fn fill_empty_result(name: &str, raw: CallToolResult) -> CallToolResult {
    let empty = raw.is_error != Some(true)
        && raw.structured_content.is_none()
        && raw.content.iter().all(|c| match c {
            rmcp::model::ContentBlock::Text(t) => t.text.is_empty(),
            _ => false,
        });
    if !empty {
        return raw;
    }
    tracing::debug!(
        tool = name,
        "tool returned an empty result; substituting placeholder"
    );
    CallToolResult::success(vec![rmcp::model::ContentBlock::text(format!(
        "(tool {name} returned no output)"
    ))])
}

/// An upstream `is_error` result travels as `Ok` on the wire but must be an
/// audit error.
fn record_result_outcome(result: &CallToolResult) {
    if result.is_error == Some(true) {
        Audit::record_error(drua_tool_caching::extract_text(result));
    } else {
        Audit::record_success();
    }
}

/// A dispatch is "failed" for envelope-recovery purposes when it errored
/// outright or returned an error result (`is_error: true`). Used to decide
/// whether to retry with an unwrapped `arguments` envelope.
pub(crate) fn call_failed(result: &Result<CallToolResult, ToolSetsError>) -> bool {
    match result {
        Err(_) => true,
        Ok(r) => r.is_error.unwrap_or(false),
    }
}

/// Estimate tokens from text content (~4 chars per token).
pub fn estimate_tokens(result: &CallToolResult) -> u64 {
    let total_chars = drua_tool_caching::tool_result_value(result)
        .to_string()
        .len();
    (total_chars / 4).max(1) as u64
}

/// Test-only constructors / introspection. Public so integration
/// tests in sibling crates (e.g. tunnel HA tests in `core/tests/`) can
/// build a bare `ToolSets` without standing up an `App`.
impl ToolSets {
    /// Standalone audit/dispatch tests do not construct the library services.
    pub fn register_inline_compose_for_test(&self) {
        self.register_top_level(ComposeTool::without_space_fs_for_test(
            Arc::clone(&self.sets),
            Arc::clone(&self.top_level),
            self.audit.clone(),
            self.tool_caching.clone(),
            ComposeConfig::default(),
        ));
    }

    pub fn empty_for_test() -> Self {
        Self {
            compose: RwLock::new(None),
            sets: Arc::new(RwLock::new(Vec::new())),
            top_level: Arc::new(RwLock::new(HashMap::new())),
            audit: None,
            tool_caching: None,
            tunnel_log_tools: HashMap::new(),
            init_errors: Vec::new(),
        }
    }

    pub fn proxy_deployment_ids_for_test(&self) -> std::collections::HashSet<String> {
        self.proxy_deployment_ids()
    }

    pub fn toolset_names_for_test(&self) -> Vec<String> {
        self.sets
            .read()
            .expect("toolset lock poisoned")
            .iter()
            .map(|s| s.name().to_string())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::CallToolResult;

    #[test]
    fn tool_schemas_keep_recursive_references_resolvable() {
        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Tree {
            root: Node,
        }

        #[derive(serde::Serialize, schemars::JsonSchema)]
        struct Node {
            children: Vec<Node>,
        }

        let schema = schema_for::<Tree>();
        assert_eq!(schema["additionalProperties"], false);
        assert!(schema.get("$schema").is_none());
        assert!(schema.get("title").is_none());
        let reference = schema["properties"]["root"]["properties"]["children"]["items"]["$ref"]
            .as_str()
            .expect("recursive node reference");
        let path = reference
            .strip_prefix("#/definitions/")
            .expect("Draft 7 reference");
        assert_eq!(schema["definitions"][path]["type"], "object");
    }

    struct StubToolSet {
        name: String,
        scope: Option<ToolSetScope>,
        tools: Vec<ToolSetEntry>,
        admin_only: bool,
    }

    impl StubToolSet {
        fn tunnel(name: &str, deployment_id: &str, session_id: uuid::Uuid) -> Self {
            Self::tunnel_route(name, deployment_id, session_id, TunnelRoute::Owned)
        }

        fn tunnel_route(
            name: &str,
            deployment_id: &str,
            session_id: uuid::Uuid,
            route: TunnelRoute,
        ) -> Self {
            Self {
                name: name.to_string(),
                scope: Some(ToolSetScope::Tunnel {
                    deployment_id: deployment_id.to_string(),
                    session_id,
                    route,
                }),
                tools: Vec::new(),
                admin_only: false,
            }
        }

        fn static_(name: &str) -> Self {
            Self {
                name: name.to_string(),
                scope: None,
                tools: Vec::new(),
                admin_only: false,
            }
        }

        fn admin_only(name: &str) -> Self {
            Self {
                name: name.to_string(),
                scope: None,
                tools: Vec::new(),
                admin_only: true,
            }
        }
    }

    #[async_trait::async_trait]
    impl SearchableToolSet for StubToolSet {
        fn name(&self) -> &str {
            &self.name
        }
        fn category(&self) -> &str {
            "stub"
        }
        fn category_description(&self) -> &str {
            "stub"
        }
        fn tools(&self) -> &[ToolSetEntry] {
            &self.tools
        }
        fn scope(&self) -> Option<&ToolSetScope> {
            self.scope.as_ref()
        }
        fn is_visible(&self, subject: &AuthSubject) -> bool {
            !self.admin_only || subject.is_admin()
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            _tool_name: &str,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            unreachable!("stub: call should not be invoked by these tests")
        }
    }

    #[test]
    fn replace_tunnel_toolsets_swaps_by_deployment() {
        let toolsets = ToolSets::empty_for_test();
        let old_session = uuid::Uuid::new_v4();
        toolsets.register_searchable(StubToolSet::tunnel("stg-k8s", "staging", old_session));
        toolsets.register_searchable(StubToolSet::tunnel("stg-pg", "staging", old_session));
        toolsets.register_searchable(StubToolSet::static_("concourse"));
        assert_eq!(
            toolsets.toolset_names_for_test(),
            vec!["stg-k8s", "stg-pg", "concourse"]
        );

        let new_session = uuid::Uuid::new_v4();
        let new_sets: Vec<Arc<dyn SearchableToolSet>> = vec![Arc::new(StubToolSet::tunnel(
            "stg-k8s",
            "staging",
            new_session,
        ))];
        toolsets.replace_tunnel_toolsets("staging", new_sets);

        assert_eq!(
            toolsets.toolset_names_for_test(),
            vec!["concourse", "stg-k8s"]
        );
    }

    #[test]
    fn replace_tunnel_toolsets_spares_other_deployments() {
        let toolsets = ToolSets::empty_for_test();
        let staging_session = uuid::Uuid::new_v4();
        let prod_session = uuid::Uuid::new_v4();
        toolsets.register_searchable(StubToolSet::tunnel("stg-k8s", "staging", staging_session));
        toolsets.register_searchable(StubToolSet::tunnel("prd-k8s", "production", prod_session));

        toolsets.replace_tunnel_toolsets("staging", Vec::new());

        assert_eq!(toolsets.toolset_names_for_test(), vec!["prd-k8s"]);
    }

    #[test]
    fn unregister_by_session_is_noop_for_evicted_session() {
        let toolsets = ToolSets::empty_for_test();
        let old_session = uuid::Uuid::new_v4();
        let new_session = uuid::Uuid::new_v4();

        toolsets.register_searchable(StubToolSet::tunnel("stg-k8s", "staging", old_session));
        toolsets.replace_tunnel_toolsets(
            "staging",
            vec![Arc::new(StubToolSet::tunnel(
                "stg-k8s",
                "staging",
                new_session,
            ))],
        );

        toolsets.unregister_searchable_by_session(old_session);
        assert_eq!(toolsets.toolset_names_for_test(), vec!["stg-k8s"]);

        toolsets.unregister_searchable_by_session(new_session);
        assert!(toolsets.toolset_names_for_test().is_empty());
    }

    #[test]
    fn unregister_by_session_clean_disconnect() {
        let toolsets = ToolSets::empty_for_test();
        let session = uuid::Uuid::new_v4();
        toolsets.register_searchable(StubToolSet::tunnel("stg-k8s", "staging", session));
        toolsets.register_searchable(StubToolSet::static_("concourse"));

        toolsets.unregister_searchable_by_session(session);
        assert_eq!(toolsets.toolset_names_for_test(), vec!["concourse"]);
    }

    #[test]
    fn install_proxy_no_op_when_local_present() {
        let toolsets = ToolSets::empty_for_test();
        let local_session = uuid::Uuid::new_v4();
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "stg-k8s",
            "staging",
            local_session,
            TunnelRoute::Owned,
        ));

        let proxy_session = uuid::Uuid::new_v4();
        let proxy_set: Arc<dyn SearchableToolSet> = Arc::new(StubToolSet::tunnel_route(
            "stg-k8s-proxy",
            "staging",
            proxy_session,
            TunnelRoute::Proxy,
        ));
        let installed = toolsets.install_proxy_toolsets("staging", vec![proxy_set]);
        assert!(
            !installed,
            "install_proxy must skip while owned route exists"
        );
        assert_eq!(toolsets.toolset_names_for_test(), vec!["stg-k8s"]);
    }

    #[test]
    fn install_proxy_replaces_stale_proxies() {
        let toolsets = ToolSets::empty_for_test();
        let stale_session = uuid::Uuid::new_v4();
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "stale",
            "staging",
            stale_session,
            TunnelRoute::Proxy,
        ));

        let fresh_session = uuid::Uuid::new_v4();
        let fresh: Arc<dyn SearchableToolSet> = Arc::new(StubToolSet::tunnel_route(
            "fresh",
            "staging",
            fresh_session,
            TunnelRoute::Proxy,
        ));
        let installed = toolsets.install_proxy_toolsets("staging", vec![fresh]);
        assert!(installed);
        assert_eq!(toolsets.toolset_names_for_test(), vec!["fresh"]);
    }

    #[test]
    fn proxy_deployment_ids_skips_local() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "local",
            "deployment-a",
            uuid::Uuid::new_v4(),
            TunnelRoute::Owned,
        ));
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "proxy-b",
            "deployment-b",
            uuid::Uuid::new_v4(),
            TunnelRoute::Proxy,
        ));
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "proxy-b-2",
            "deployment-b",
            uuid::Uuid::new_v4(),
            TunnelRoute::Proxy,
        ));
        toolsets.register_searchable(StubToolSet::static_("static"));

        let ids = toolsets.proxy_deployment_ids();
        assert_eq!(ids.len(), 1, "only proxy deployments are listed");
        assert!(ids.contains("deployment-b"));
    }

    #[test]
    fn remove_proxy_leaves_local_alone() {
        let toolsets = ToolSets::empty_for_test();
        let local_session = uuid::Uuid::new_v4();
        let proxy_session = uuid::Uuid::new_v4();
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "local",
            "staging",
            local_session,
            TunnelRoute::Owned,
        ));
        toolsets.register_searchable(StubToolSet::tunnel_route(
            "proxy",
            "production",
            proxy_session,
            TunnelRoute::Proxy,
        ));

        toolsets.remove_proxy_toolsets("staging");
        toolsets.remove_proxy_toolsets("production");
        assert_eq!(toolsets.toolset_names_for_test(), vec!["local"]);
    }

    #[test]
    fn normalize_for_strict_promotes_all_properties_to_required() {
        let input = serde_json::json!({
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": { "type": "string" },
                "b": { "type": "string" }
            }
        });
        let out = normalize_for_strict(input);
        let mut required: Vec<String> = out["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        required.sort();
        assert_eq!(required, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn normalize_for_strict_makes_optional_fields_nullable() {
        let input = serde_json::json!({
            "type": "object",
            "required": [],
            "properties": {
                "a": { "type": "string" }
            }
        });
        let out = normalize_for_strict(input);
        assert_eq!(
            out["properties"]["a"]["type"],
            serde_json::json!(["string", "null"])
        );
    }

    #[test]
    fn normalize_for_strict_keeps_originally_required_fields_non_nullable() {
        let input = serde_json::json!({
            "type": "object",
            "required": ["a"],
            "properties": {
                "a": { "type": "string" }
            }
        });
        let out = normalize_for_strict(input);
        assert_eq!(out["properties"]["a"]["type"], serde_json::json!("string"));
    }

    #[test]
    fn normalize_for_strict_sets_additional_properties_false() {
        let input = serde_json::json!({
            "type": "object",
            "properties": {
                "a": { "type": "string" }
            }
        });
        let out = normalize_for_strict(input);
        assert_eq!(out["additionalProperties"], serde_json::json!(false));
    }

    #[test]
    fn normalize_for_strict_idempotent_on_already_strict_schema() {
        let strict = serde_json::json!({
            "type": "object",
            "required": ["a", "b"],
            "additionalProperties": false,
            "properties": {
                "a": { "type": "string" },
                "b": { "type": ["string", "null"] }
            }
        });
        let out = normalize_for_strict(strict.clone());
        assert_eq!(out, strict);
    }

    #[test]
    fn normalize_for_strict_recurses_into_nested_objects() {
        let input = serde_json::json!({
            "type": "object",
            "required": ["nested"],
            "properties": {
                "nested": {
                    "type": "object",
                    "required": [],
                    "properties": {
                        "inner": { "type": "string" }
                    }
                }
            }
        });
        let out = normalize_for_strict(input);
        assert_eq!(
            out["properties"]["nested"]["additionalProperties"],
            serde_json::json!(false)
        );
        assert_eq!(
            out["properties"]["nested"]["required"],
            serde_json::json!(["inner"])
        );
        assert_eq!(
            out["properties"]["nested"]["properties"]["inner"]["type"],
            serde_json::json!(["string", "null"])
        );
    }

    #[test]
    fn normalize_for_strict_default_output_schema() {
        let schema = crate::workflow::default_output_schema();
        let value = serde_json::to_value(schema.root_schema()).expect("serialises");
        let out = normalize_for_strict(value);
        assert_eq!(out["additionalProperties"], serde_json::json!(false));
        let mut required: Vec<String> = out["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect();
        required.sort();
        assert_eq!(
            required,
            vec![
                "output".to_string(),
                "reason".to_string(),
                "success".to_string()
            ]
        );
        assert_eq!(
            out["properties"]["reason"]["type"],
            serde_json::json!(["string", "null"])
        );
        assert_eq!(
            out["properties"]["output"]["type"],
            serde_json::json!("string")
        );
        assert_eq!(
            out["properties"]["success"]["type"],
            serde_json::json!("boolean")
        );
    }

    #[test]
    fn top_level_tool_defs_emits_strict_compatible_submit_output() {
        use crate::agent::session::message::SUBMIT_OUTPUT_TOOL_NAME;

        let toolsets = ToolSets::empty_for_test();
        let schema = crate::workflow::default_output_schema();
        let defs = toolsets.top_level_tool_defs(&AuthSubject::Anonymous, Some(&schema));
        let submit = defs
            .into_iter()
            .find(|d| d.name == SUBMIT_OUTPUT_TOOL_NAME)
            .expect("submit_output emitted when output_schema is Some");

        assert!(submit.strict, "submit_output must be strict");
        assert_eq!(
            submit.input_schema["additionalProperties"],
            serde_json::json!(false)
        );

        let required: std::collections::HashSet<String> = submit.input_schema["required"]
            .as_array()
            .expect("required is an array")
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        let props: std::collections::HashSet<String> = submit.input_schema["properties"]
            .as_object()
            .expect("properties is an object")
            .keys()
            .cloned()
            .collect();
        assert_eq!(
            required, props,
            "every key in properties must appear in required for strict mode"
        );
    }

    /// Stub TopLevelTool used to exercise `find_for_workflow`'s
    /// gates without standing up a real tool. The `composable` and
    /// `output_schema` flags are pulled into individual fields so
    /// each test case can flip exactly the bit under test.
    struct StubTopLevelTool {
        name: String,
        composable: bool,
        output_schema: Option<serde_json::Value>,
    }

    impl StubTopLevelTool {
        fn new(name: &str, composable: bool, has_output_schema: bool) -> Self {
            Self {
                name: name.to_string(),
                composable,
                output_schema: has_output_schema.then(|| serde_json::json!({ "type": "object" })),
            }
        }
    }

    #[async_trait::async_trait]
    impl TopLevelTool for StubTopLevelTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static EMPTY: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            EMPTY.get_or_init(|| serde_json::json!({ "type": "object" }))
        }
        fn inner_output_schema(&self) -> Option<&serde_json::Value> {
            self.output_schema.as_ref()
        }
        fn composable(&self) -> bool {
            self.composable
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            unreachable!("stub tool not invoked in find_for_workflow tests")
        }
    }

    #[test]
    fn find_for_workflow_accepts_composable_tool_with_output_schema() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(StubTopLevelTool::new("ok", true, true));
        let resolved = toolsets.find_for_workflow("ok").expect("accepted");
        assert_eq!(resolved.name(), "ok");
    }

    /// Fails unless its args carry a top-level `success` key — models the
    /// class of tool (including `submit_output`) whose real schema requires
    /// a field the model buried inside an `{"arguments": {…}}` envelope.
    struct RequiresSuccessTool;

    #[async_trait::async_trait]
    impl TopLevelTool for RequiresSuccessTool {
        fn name(&self) -> &str {
            "requires_success"
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static S: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            S.get_or_init(|| serde_json::json!({ "type": "object" }))
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            if arguments
                .as_ref()
                .is_some_and(|a| a.contains_key("success"))
            {
                Ok(CallToolResult::success(vec![
                    rmcp::model::ContentBlock::text("ok"),
                ]))
            } else {
                Ok(CallToolResult::error(vec![
                    rmcp::model::ContentBlock::text("missing required field `success`"),
                ]))
            }
        }
    }

    fn obj(v: serde_json::Value) -> JsonObject {
        v.as_object().expect("object").clone()
    }

    /// Registered under a configurable name/schema; models tools (e.g.
    /// `submit_output`) whose real `required` list is only visible in the
    /// prompt's `Tool` entry, not the registered placeholder.
    struct RequiredFieldTool {
        name: String,
        schema: serde_json::Value,
    }

    impl RequiredFieldTool {
        fn new(name: &str, schema: serde_json::Value) -> Self {
            Self {
                name: name.to_string(),
                schema,
            }
        }
    }

    #[async_trait::async_trait]
    impl TopLevelTool for RequiredFieldTool {
        fn name(&self) -> &str {
            &self.name
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> &serde_json::Value {
            &self.schema
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            unreachable!("stub: call should not be invoked by validate_tool_calls tests")
        }
    }

    fn tool_use(id: &str, name: &str, input: serde_json::Value) -> llm::RequestToolUse {
        llm::RequestToolUse {
            id: id.to_string(),
            name: name.to_string(),
            input,
        }
    }

    #[test]
    fn validate_tool_calls_uses_schema_required_for_default_tools() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiredFieldTool::new(
            "needs_q",
            serde_json::json!({ "type": "object", "required": ["q"] }),
        ));

        let missing = toolsets.validate_tool_calls(
            &[tool_use("1", "needs_q", serde_json::json!({}))],
            &[],
            &[],
        );
        assert_eq!(missing.len(), 1);
        assert!(missing[0].reason.contains("'q' is required"));

        let complete = toolsets.validate_tool_calls(
            &[tool_use("2", "needs_q", serde_json::json!({ "q": 1 }))],
            &[],
            &[],
        );
        assert!(complete.is_empty());
    }

    #[test]
    fn validate_tool_calls_uses_prompt_schema_for_submit_output() {
        let toolsets = ToolSets::empty_for_test();
        // Registered placeholder: no `required`, so the registered schema
        // alone would never flag a bare `{}` call — the real check has to
        // come from `prompt_tools`.
        toolsets.register_top_level(RequiredFieldTool::new(
            "submit_output",
            serde_json::json!({ "type": "object", "additionalProperties": true }),
        ));
        let real_schema = llm::prompt::Tool {
            name: "submit_output".to_string(),
            description: None,
            input_schema: serde_json::json!({ "type": "object", "required": ["success"] }),
            strict: true,
        };

        let missing = toolsets.validate_tool_calls(
            &[tool_use("1", "submit_output", serde_json::json!({}))],
            &[],
            std::slice::from_ref(&real_schema),
        );
        assert_eq!(missing.len(), 1);
        assert!(missing[0].reason.contains("'success' is required"));

        let complete = toolsets.validate_tool_calls(
            &[tool_use(
                "2",
                "submit_output",
                serde_json::json!({ "success": true }),
            )],
            &[],
            &[real_schema],
        );
        assert!(complete.is_empty());

        // No prompt entry at all: falls back to the permissive placeholder.
        let no_prompt_tools = toolsets.validate_tool_calls(
            &[tool_use("3", "submit_output", serde_json::json!({}))],
            &[],
            &[],
        );
        assert!(no_prompt_tools.is_empty());
    }

    /// Regression: `top_level_tool_defs` runs every custom `output_schema`
    /// through `normalize_for_strict`, which lists ALL properties as
    /// `required` and makes the originally-optional ones nullable instead
    /// of dropping them — OpenAI strict mode has no other way to express
    /// "optional". Judging the model-shown schema's `required` array
    /// literally (ignoring nullability) flags a call that omitted a
    /// genuinely optional field, even though dispatch (`SubmitOutputTool`
    /// validates against the pre-normalization `OutputSchema`) would
    /// accept it.
    #[test]
    fn validate_tool_calls_treats_strict_mode_nullable_required_as_optional() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiredFieldTool::new(
            "submit_output",
            serde_json::json!({ "type": "object", "additionalProperties": true }),
        ));
        let strict_schema = normalize_for_strict(serde_json::json!({
            "type": "object",
            "required": ["success", "output"],
            "properties": {
                "success": { "type": "boolean" },
                "reason": { "type": "string" },
                "output": { "type": "string" },
            },
        }));
        assert_eq!(
            strict_schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<std::collections::HashSet<_>>(),
            ["success", "reason", "output"].into_iter().collect(),
            "sanity: strict mode lists the originally-optional field too"
        );
        let real_schema = llm::prompt::Tool {
            name: "submit_output".to_string(),
            description: None,
            input_schema: strict_schema,
            strict: true,
        };

        let omits_optional_field = toolsets.validate_tool_calls(
            &[tool_use(
                "1",
                "submit_output",
                serde_json::json!({"success": true, "output": "hi"}),
            )],
            &[],
            std::slice::from_ref(&real_schema),
        );
        assert!(
            omits_optional_field.is_empty(),
            "omitting a strict-mode-nullable field must not be flagged: {omits_optional_field:?}"
        );

        let omits_real_field = toolsets.validate_tool_calls(
            &[tool_use(
                "2",
                "submit_output",
                serde_json::json!({"success": true}),
            )],
            &[],
            &[real_schema],
        );
        assert_eq!(omits_real_field.len(), 1);
        assert!(omits_real_field[0].reason.contains("'output' is required"));
    }

    /// `schemars` represents an optional non-primitive field (a `$ref`,
    /// enum, or anything without a top-level `type`) as `anyOf`/`oneOf` with
    /// a `{"type": "null"}` branch rather than folding `null` into `type`.
    /// `is_nullable_property` must recognize that form too, or a strict-mode
    /// `required` entry for such a field gets judged as hard-required.
    #[test]
    fn validate_tool_calls_treats_any_of_null_required_as_optional() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiredFieldTool::new(
            "submit_output",
            serde_json::json!({ "type": "object", "additionalProperties": true }),
        ));
        let real_schema = llm::prompt::Tool {
            name: "submit_output".to_string(),
            description: None,
            input_schema: serde_json::json!({
                "type": "object",
                "required": ["success", "detail"],
                "properties": {
                    "success": { "type": "boolean" },
                    "detail": {
                        "anyOf": [
                            { "$ref": "#/definitions/Detail" },
                            { "type": "null" },
                        ],
                    },
                },
            }),
            strict: true,
        };

        let omits_optional_field = toolsets.validate_tool_calls(
            &[tool_use(
                "1",
                "submit_output",
                serde_json::json!({"success": true}),
            )],
            &[],
            std::slice::from_ref(&real_schema),
        );
        assert!(
            omits_optional_field.is_empty(),
            "omitting an anyOf-nullable field must not be flagged: {omits_optional_field:?}"
        );
    }

    #[test]
    fn validate_tool_calls_unwraps_arguments_envelope_before_judging() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiredFieldTool::new(
            "needs_q",
            serde_json::json!({ "type": "object", "required": ["q"] }),
        ));
        let wrapped = toolsets.validate_tool_calls(
            &[tool_use(
                "1",
                "needs_q",
                serde_json::json!({ "arguments": { "q": 1 } }),
            )],
            &[],
            &[],
        );
        assert!(
            wrapped.is_empty(),
            "envelope should be unwrapped before judging"
        );
    }

    #[test]
    fn validate_tool_calls_reports_malformed_entries() {
        let toolsets = ToolSets::empty_for_test();
        let malformed = vec![llm::MalformedToolCall {
            id: "1".to_string(),
            name: "Edit".to_string(),
            buffer_bytes: 151,
            error: "EOF while parsing a string".to_string(),
        }];
        let out = toolsets.validate_tool_calls(&[], &malformed, &[]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "1");
        assert_eq!(out[0].name, "Edit");
        assert!(out[0].reason.contains("not valid JSON"));
    }

    #[test]
    fn validate_tool_calls_ignores_unknown_tool_and_non_object_input() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiredFieldTool::new(
            "needs_q",
            serde_json::json!({ "type": "object", "required": ["q"] }),
        ));
        let out = toolsets.validate_tool_calls(
            &[
                tool_use("1", "ghost", serde_json::json!({})),
                tool_use("2", "needs_q", serde_json::json!(null)),
            ],
            &[],
            &[],
        );
        assert!(
            out.is_empty(),
            "unknown tool names and non-object input are today's dispatch errors, not discards"
        );
    }

    /// A call already covered by a `malformed_tool_calls` entry is not
    /// double-judged against its (necessarily empty, `{}`) recorded input.
    #[test]
    fn validate_tool_calls_skips_schema_check_for_already_malformed_calls() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiredFieldTool::new(
            "needs_q",
            serde_json::json!({ "type": "object", "required": ["q"] }),
        ));
        let malformed = vec![llm::MalformedToolCall {
            id: "1".to_string(),
            name: "needs_q".to_string(),
            buffer_bytes: 10,
            error: "EOF".to_string(),
        }];
        let out = toolsets.validate_tool_calls(
            &[tool_use("1", "needs_q", serde_json::json!({}))],
            &malformed,
            &[],
        );
        assert_eq!(out.len(), 1, "one entry, not two, for the same call id");
    }

    /// Models `TextEditor`: schema has no `required` (per-command fields
    /// can't be expressed there), so the real check lives in the
    /// `validate_arguments` override hook.
    struct CommandAwareTool;

    #[async_trait::async_trait]
    impl TopLevelTool for CommandAwareTool {
        fn name(&self) -> &str {
            "command_aware"
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static S: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            S.get_or_init(|| serde_json::json!({ "type": "object" }))
        }
        fn validate_arguments(&self, arguments: Option<&JsonObject>) -> Result<(), String> {
            let args = arguments.ok_or("arguments are required")?;
            if args.get("command").and_then(|v| v.as_str()) == Some("create")
                && !args.contains_key("file_text")
            {
                return Err("'file_text' is required for command 'create'".to_string());
            }
            Ok(())
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            unreachable!("stub: call should not be invoked by validate_tool_calls tests")
        }
    }

    #[test]
    fn validate_tool_calls_runs_the_tools_validate_arguments_override() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(CommandAwareTool);

        let missing = toolsets.validate_tool_calls(
            &[tool_use(
                "1",
                "command_aware",
                serde_json::json!({ "command": "create", "path": "/x" }),
            )],
            &[],
            &[],
        );
        assert_eq!(missing.len(), 1);
        assert!(missing[0].reason.contains("file_text"));

        let complete = toolsets.validate_tool_calls(
            &[tool_use(
                "2",
                "command_aware",
                serde_json::json!({ "command": "create", "path": "/x", "file_text": "hi" }),
            )],
            &[],
            &[],
        );
        assert!(complete.is_empty());
    }

    #[tokio::test]
    async fn call_top_level_tool_recovers_from_arguments_envelope() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiresSuccessTool);
        let wrapped = obj(serde_json::json!({ "arguments": { "success": true } }));
        let result = toolsets
            .call_top_level_tool(&AuthSubject::Anonymous, "requires_success", Some(wrapped))
            .await
            .expect("dispatch ok");
        assert_ne!(
            result.is_error,
            Some(true),
            "wrapped args are unwrapped and the retry succeeds"
        );
    }

    struct ActionProbeTool(Arc<std::sync::Mutex<Option<String>>>);

    #[async_trait::async_trait]
    impl TopLevelTool for ActionProbeTool {
        fn name(&self) -> &str {
            "action_probe"
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static S: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            S.get_or_init(|| serde_json::json!({ "type": "object" }))
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            *self.0.lock().unwrap() = Audit::collect_context().and_then(|c| c.action);
            Err(ToolSetsError::InvalidArgument("bad".into()))
        }
    }

    struct EmptyTool;

    #[async_trait::async_trait]
    impl TopLevelTool for EmptyTool {
        fn name(&self) -> &str {
            "empty_tool"
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn input_schema(&self) -> &serde_json::Value {
            static S: std::sync::OnceLock<serde_json::Value> = std::sync::OnceLock::new();
            S.get_or_init(|| serde_json::json!({ "type": "object" }))
        }
        async fn call(
            &self,
            _subject: &AuthSubject,
            _arguments: Option<JsonObject>,
        ) -> Result<CallToolResult, ToolSetsError> {
            Ok(CallToolResult::success(vec![
                rmcp::model::ContentBlock::text(""),
            ]))
        }
    }

    #[tokio::test]
    async fn call_top_level_tool_replaces_empty_success_content() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(EmptyTool);
        let result = toolsets
            .call_top_level_tool(&AuthSubject::Anonymous, "empty_tool", None)
            .await
            .expect("dispatch ok");
        assert_eq!(
            drua_tool_caching::extract_text(&result),
            "(tool empty_tool returned no output)"
        );
    }

    #[tokio::test]
    async fn call_top_level_tool_resolves_drua_prefixed_alias() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(EmptyTool);
        let result = toolsets
            .call_top_level_tool(&AuthSubject::Anonymous, "drua_empty_tool", None)
            .await
            .expect("alias resolves");
        assert!(drua_tool_caching::extract_text(&result).contains("empty_tool"));
        assert!(matches!(
            toolsets
                .call_top_level_tool(&AuthSubject::Anonymous, "drua_ghost", None)
                .await,
            Err(ToolSetsError::ToolNotFound(n)) if n == "drua_ghost"
        ));
    }

    #[tokio::test]
    async fn call_top_level_tool_records_action_before_parse_failure() {
        let seen = Arc::new(std::sync::Mutex::new(None));
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(ActionProbeTool(Arc::clone(&seen)));
        let result = toolsets
            .call_top_level_tool(&AuthSubject::Anonymous, "action_probe", None)
            .await;
        assert!(result.is_err());
        assert_eq!(seen.lock().unwrap().as_deref(), Some("action_probe"));
    }

    #[test]
    fn fill_empty_result_replaces_empty_success_content() {
        for empty in [
            CallToolResult::success(vec![rmcp::model::ContentBlock::text("")]),
            CallToolResult::success(vec![]),
        ] {
            let filled = fill_empty_result("probe", empty);
            assert_eq!(
                drua_tool_caching::extract_text(&filled),
                "(tool probe returned no output)"
            );
            assert_ne!(filled.is_error, Some(true));
        }
    }

    #[test]
    fn fill_empty_result_leaves_real_output_and_errors_alone() {
        let ok = CallToolResult::success(vec![rmcp::model::ContentBlock::text("x")]);
        assert_eq!(
            drua_tool_caching::extract_text(&fill_empty_result("p", ok)),
            "x"
        );

        let err = CallToolResult::error(vec![rmcp::model::ContentBlock::text("")]);
        let kept = fill_empty_result("p", err);
        assert_eq!(kept.is_error, Some(true));
        assert_eq!(drua_tool_caching::extract_text(&kept), "");

        let mut structured = CallToolResult::success(vec![]);
        structured.structured_content = Some(serde_json::json!({ "files": [] }));
        let kept = fill_empty_result("p", structured);
        assert!(kept.content.is_empty());
    }

    #[tokio::test]
    async fn record_result_outcome_marks_is_error_result_as_audit_error() {
        use crate::audit::primitives::InteractionOutcome;
        use es_entity::context::{EventContext, WithEventContext};

        let seed = EventContext::current().data();
        let outcome = async {
            let err = CallToolResult::error(vec![rmcp::model::ContentBlock::text("boom")]);
            record_result_outcome(&err);
            Audit::collect_context().and_then(|c| c.outcome)
        }
        .with_event_context(seed.clone())
        .await;
        match outcome {
            Some(InteractionOutcome::Error { message }) => assert_eq!(message, "boom"),
            other => panic!("expected error outcome, got {other:?}"),
        }

        let outcome = async {
            let ok = CallToolResult::success(vec![rmcp::model::ContentBlock::text("fine")]);
            record_result_outcome(&ok);
            Audit::collect_context().and_then(|c| c.outcome)
        }
        .with_event_context(seed)
        .await;
        assert!(matches!(outcome, Some(InteractionOutcome::Success)));
    }

    #[tokio::test]
    async fn call_top_level_tool_surfaces_genuine_failure_unchanged() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(RequiresSuccessTool);
        // Not an `arguments` wrapper — a real bad payload must still fail.
        let bad = obj(serde_json::json!({ "verdict": "x" }));
        let result = toolsets
            .call_top_level_tool(&AuthSubject::Anonymous, "requires_success", Some(bad))
            .await
            .expect("dispatch ok");
        assert_eq!(
            result.is_error,
            Some(true),
            "a non-wrapped failure is not masked by the recovery"
        );
    }

    #[test]
    fn find_for_workflow_rejects_unregistered_tool() {
        let toolsets = ToolSets::empty_for_test();
        match toolsets.find_for_workflow("ghost") {
            Err(WorkflowToolLookupError::NotRegistered(name)) => assert_eq!(name, "ghost"),
            _ => panic!("expected NotRegistered"),
        }
    }

    #[test]
    fn find_for_workflow_rejects_non_composable_tool() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(StubTopLevelTool::new("non_composable", false, true));
        match toolsets.find_for_workflow("non_composable") {
            Err(WorkflowToolLookupError::NotComposable(name)) => {
                assert_eq!(name, "non_composable")
            }
            _ => panic!("expected NotComposable"),
        }
    }

    #[test]
    fn find_for_workflow_rejects_tool_without_output_schema() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_top_level(StubTopLevelTool::new("no_schema", true, false));
        match toolsets.find_for_workflow("no_schema") {
            Err(WorkflowToolLookupError::NoOutputSchema(name)) => assert_eq!(name, "no_schema"),
            _ => panic!("expected NoOutputSchema"),
        }
    }

    #[test]
    fn mcp_gateway_info_for_hides_admin_only_toolsets_from_non_admin() {
        use crate::auth::AuthScope;
        use crate::primitives::{AgentId, ProjectId};

        let toolsets = ToolSets::empty_for_test();
        toolsets.register_searchable(StubToolSet::static_("concourse"));
        toolsets.register_searchable(StubToolSet::admin_only("drua_admin"));

        let project_id = ProjectId::new();
        let project_lead = AuthSubject::Agent(
            project_id,
            AgentId::new(),
            vec![AuthScope::ProjectAdmin(project_id)],
        );

        let info = toolsets.mcp_gateway_info_for(&project_lead);
        assert!(
            !info.contains("drua_admin"),
            "project lead must not see admin-only toolsets in progressive-disclosure note:\n{info}"
        );
        assert!(
            info.contains("concourse"),
            "non-admin toolsets must still be listed:\n{info}"
        );
    }

    #[test]
    fn mcp_gateway_info_for_shows_admin_only_toolsets_to_admin() {
        use crate::primitives::UserId;

        let toolsets = ToolSets::empty_for_test();
        toolsets.register_searchable(StubToolSet::admin_only("drua_admin"));

        let admin = AuthSubject::User(UserId::new());
        let info = toolsets.mcp_gateway_info_for(&admin);
        assert!(
            info.contains("drua_admin"),
            "admin must see admin-only toolsets:\n{info}"
        );
    }

    #[test]
    fn mcp_gateway_info_unfiltered_lists_admin_only_toolsets() {
        let toolsets = ToolSets::empty_for_test();
        toolsets.register_searchable(StubToolSet::admin_only("drua_admin"));

        let info = toolsets.mcp_gateway_info();
        assert!(
            info.contains("drua_admin"),
            "unfiltered gateway info lists every toolset:\n{info}"
        );
    }
}
