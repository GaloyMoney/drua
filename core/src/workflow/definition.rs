//! Pure-data shapes for a workflow definition. Persisted verbatim
//! inside `WorkflowDefinitionEvent` and snapshotted on every
//! `WorkflowRunEvent::Initialized` — wire-format changes here must
//! stay backward-compatible.

use std::collections::BTreeSet;
use std::str::FromStr;

use chrono::{DateTime, Utc};
use llm::ModelChain;
use schemars::Schema;
use serde::{Deserialize, Deserializer, Serialize};

use crate::agent::session::CompactionOverride;
use crate::sandbox::{SandboxAgentMode, SandboxMode, SandboxSpecs};

/// JSON Schema for an AgentStep's structured output, validated at
/// construction time. The MCP / Anthropic + OpenAI tool-use APIs
/// require `type: "object"` at the root; tagged-union (`oneOf`/`anyOf`)
/// roots are silently rejected (memo `019dfc8c`). This wrapper makes
/// invalid roots unrepresentable.
#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(transparent)]
pub struct OutputSchema(Schema);

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OutputSchemaError {
    #[error(
        "output_schema root must be `type: \"object\"`; tagged-union (oneOf/anyOf) \
         roots are rejected by MCP — wrap the union under a struct field instead"
    )]
    NotObjectRoot,
    #[error("output_schema properties must be a map of JSON schemas")]
    InvalidProperties,
    #[error("output_schema required must be an array of field names")]
    InvalidRequired,
    #[error("output_schema is not a valid Draft 7 schema at `{0}`")]
    InvalidSchema(String),
}

/// Defence-in-depth check on top of provider-side `strict: true`.
/// Type/enum/nested validation is the model's job (strict mode); this
/// catches degraded providers that ignore strict, and non-model
/// producers (`script_step`) that have no strict-mode guarantee at all.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum OutputValidationError {
    #[error("expected JSON object")]
    NotObject,
    #[error("missing required field `{0}`")]
    MissingRequired(String),
}

impl OutputSchema {
    pub fn new(schema: Schema) -> Result<Self, OutputSchemaError> {
        let schema = Self::normalize(schema)?;
        // Validate the schema itself without resolving user-provided references.
        jsonschema::draft7::meta::validate(schema.0.as_value())
            .map_err(|error| OutputSchemaError::InvalidSchema(error.instance_path().to_string()))?;
        Ok(schema)
    }

    // Replay must still accept schemas saved by older versions. New MCP and
    // YAML inputs go through Self::new, including nested schema validation.
    fn deserialize_stored<'de, D: Deserializer<'de>>(de: D) -> Result<Box<Self>, D::Error> {
        Self::normalize(Schema::deserialize(de)?)
            .map(Box::new)
            .map_err(serde::de::Error::custom)
    }

    pub(crate) fn deserialize_stored_optional<'de, D: Deserializer<'de>>(
        de: D,
    ) -> Result<Option<Box<Self>>, D::Error> {
        Option::<Schema>::deserialize(de)?
            .map(Self::normalize)
            .transpose()
            .map(|schema| schema.map(Box::new))
            .map_err(serde::de::Error::custom)
    }

    fn normalize(mut schema: Schema) -> Result<Self, OutputSchemaError> {
        let root = schema
            .as_object_mut()
            .ok_or(OutputSchemaError::NotObjectRoot)?;
        match root.get("type") {
            Some(serde_json::Value::Array(types)) if types == &["object"] => {}
            Some(t) if t == "object" => {}
            _ => return Err(OutputSchemaError::NotObjectRoot),
        }

        // Schemars 1 stores raw JSON. Validate the fields Drua reads before
        // adding the control fields, keeping user definitions and references.
        let properties = root
            .entry("properties")
            .or_insert_with(|| serde_json::json!({}))
            .as_object_mut()
            .ok_or(OutputSchemaError::InvalidProperties)?;
        if properties
            .values()
            .any(|v| !v.is_object() && !v.is_boolean())
        {
            return Err(OutputSchemaError::InvalidProperties);
        }
        properties.entry("success").or_insert_with(|| {
            serde_json::json!({
                "type": "boolean",
                "description": "Did the step achieve its goal?"
            })
        });
        properties.entry("reason").or_insert_with(|| serde_json::json!({
            "type": "string",
            "description": "Optional one-paragraph meta-explanation of the outcome — typically used on failure to cite evidence."
        }));

        // Keep the sorted, deduplicated required list used by saved workflows.
        let mut required: BTreeSet<String> = match root.remove("required") {
            Some(value) => {
                serde_json::from_value(value).map_err(|_| OutputSchemaError::InvalidRequired)?
            }
            None => BTreeSet::new(),
        };
        required.insert("success".into());
        root.insert("required".into(), serde_json::json!(required));
        Ok(Self(schema))
    }

    pub fn into_root_schema(self) -> Schema {
        self.0
    }

    pub fn root_schema(&self) -> &Schema {
        &self.0
    }

    /// Confirms `value` is a JSON object and has every key listed in
    /// `schema.required`.
    pub fn validate(&self, value: &serde_json::Value) -> Result<(), OutputValidationError> {
        let obj = value.as_object().ok_or(OutputValidationError::NotObject)?;
        let required = self
            .0
            .get("required")
            .and_then(|v| v.as_array())
            .expect("OutputSchema::normalize always sets required");
        for field in required {
            let name = field.as_str().expect("validated field name");
            if !obj.contains_key(name) {
                return Err(OutputValidationError::MissingRequired(name.to_string()));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod output_schema_validation_tests {
    use super::*;

    fn schema(json: serde_json::Value) -> OutputSchema {
        let root: Schema = serde_json::from_value(json).unwrap();
        OutputSchema::new(root).unwrap()
    }

    #[test]
    fn validates_object_with_required_fields() {
        let s = schema(serde_json::json!({
            "type": "object",
            "required": ["a", "b"],
            "properties": {
                "a": { "type": "string" },
                "b": { "type": "boolean" }
            }
        }));
        let value = serde_json::json!({ "a": "hi", "b": true, "success": true });
        s.validate(&value).unwrap();
    }

    #[test]
    fn saved_schema_preserves_references_and_control_fields() {
        let stored = serde_json::json!({
            "type": ["object"],
            "properties": {
                "result": { "$ref": "#/definitions/Result" },
                "success": { "type": "boolean", "description": "Job completed" },
                "reason": { "type": "string", "description": "Job outcome" }
            },
            "required": ["result", "success"],
            "definitions": { "Result": { "type": "string" } },
            "additionalProperties": false
        });
        let schema: OutputSchema = serde_json::from_value(stored.clone()).unwrap();
        assert_eq!(serde_json::to_value(&schema).unwrap(), stored);
        assert_eq!(
            schema.validate(&serde_json::json!({"success": true})),
            Err(OutputValidationError::MissingRequired("result".into()))
        );
    }

    #[test]
    fn rejects_malformed_workflow_schema_fields() {
        for invalid in [
            serde_json::json!({"type":"object", "properties":[]}),
            serde_json::json!({"type":"object", "properties":{"field":42}}),
            serde_json::json!({"type":"object", "required":"success"}),
            serde_json::json!({"type":"object", "required":[null]}),
            serde_json::json!({"type":["object","null"]}),
        ] {
            assert!(serde_json::from_value::<OutputSchema>(invalid).is_err());
        }
    }

    #[test]
    fn rejects_invalid_nested_schemas_on_input() {
        for invalid in [
            serde_json::json!({"type":"object","properties":{"quantity":{"type":"int"}}}),
            serde_json::json!({"type":"object","properties":{"data":{"required":"id"}}}),
            serde_json::json!({"type":"object","properties":{"data":{"properties":{"id":5}}}}),
            serde_json::json!({"type":"object","properties":{"values":{"type":"array","items":42}}}),
            serde_json::json!({"type":"object","additionalProperties":"false"}),
        ] {
            assert!(
                serde_json::from_value::<OutputSchema>(invalid.clone()).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn replay_keeps_historical_schemas_that_predate_draft_7_validation() {
        // The old typed parser allowed empty unions, which Draft 7 rejects.
        let legacy = serde_json::json!({"type":"object","properties":{"answer":{"anyOf":[]}}});
        assert!(serde_json::from_value::<OutputSchema>(legacy.clone()).is_err());
        for saved in [
            serde_json::json!({"type":"agent_step","name":"test","skill":"check","output_schema":legacy}),
            serde_json::json!({"type":"script_step","name":"test","script":"check","output_schema":legacy}),
        ] {
            let step: WorkflowStepDef = serde_json::from_value(saved).unwrap();
            let schema = step.output_schema().unwrap().root_schema().as_value();
            assert_eq!(
                schema["properties"]["answer"],
                legacy["properties"]["answer"]
            );
        }
    }

    #[test]
    fn rejects_non_object_value() {
        let s = schema(serde_json::json!({ "type": "object" }));
        let err = s.validate(&serde_json::json!("oops")).unwrap_err();
        assert_eq!(err, OutputValidationError::NotObject);
    }

    #[test]
    fn reports_missing_required_field() {
        let s = schema(serde_json::json!({
            "type": "object",
            "required": ["a", "b"],
        }));
        let err = s.validate(&serde_json::json!({ "a": "only" })).unwrap_err();
        assert_eq!(err, OutputValidationError::MissingRequired("b".to_string()));
    }

    #[test]
    fn minimal_schema_still_requires_success() {
        let s = schema(serde_json::json!({ "type": "object" }));
        let err = s.validate(&serde_json::json!({})).unwrap_err();
        assert_eq!(
            err,
            OutputValidationError::MissingRequired("success".to_string())
        );
        s.validate(&serde_json::json!({ "success": true })).unwrap();
    }
}

impl<'de> Deserialize<'de> for OutputSchema {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let schema = Schema::deserialize(deserializer)?;
        OutputSchema::new(schema).map_err(serde::de::Error::custom)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowTrigger {
    Manual {
        /// Bare CEL boolean evaluated against `trigger` before a run
        /// is created. `None` → fire as today. See `Webhook::condition`
        /// for full semantics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    Webhook {
        /// Optional provider tag (e.g. `"github_app"`, `"zenduty"`,
        /// `"concourse"`); `None` falls back to `Authorization: Bearer`.
        provider: Option<String>,
        secret: String,
        /// Bare CEL boolean evaluated against `trigger` (only —
        /// `steps` is rejected at parse time, no steps have run yet)
        /// before a run is created. `None` → always fire (back-compat).
        /// `Some(expr)` and `expr` evaluates to `false` → no run is
        /// created and a `workflow.trigger_filtered` audit row is
        /// written. Errors → no run + `workflow.trigger_condition_errored`
        /// audit row. Compiled and validated at workflow create/update
        /// time so authors learn syntax issues then, not on the first
        /// webhook.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    /// Time-based scheduled execution. `schedule` is a 6- or 7-field
    /// cron expression as accepted by the `cron` crate (sec min hr dom
    /// mon dow [year]). `timezone` is an IANA tz name; `None` → UTC.
    Cron {
        schedule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        /// See `Webhook::condition`. Degenerate today — the cron
        /// trigger context is empty, so any reference to
        /// `trigger.payload.X` resolves to null. Useful once a
        /// `trigger.now` binding lands; permitted in the grammar
        /// today for uniformity.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
}

impl WorkflowTrigger {
    /// Bare CEL boolean expression gating run creation. `None` →
    /// always fire (back-compat with definitions that predate the
    /// field).
    pub fn condition(&self) -> Option<&str> {
        match self {
            Self::Manual { condition }
            | Self::Webhook { condition, .. }
            | Self::Cron { condition, .. } => condition.as_deref(),
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Manual { .. } => "manual",
            Self::Webhook { .. } => "webhook",
            Self::Cron { .. } => "cron",
        }
    }

    /// `None` when this is not a cron trigger, or when the cron
    /// schedule has no future fire after the supplied instant.
    pub fn next_fire_at(&self, after: DateTime<Utc>) -> Result<Option<DateTime<Utc>>, String> {
        match self {
            Self::Cron {
                schedule, timezone, ..
            } => {
                let sched = parse_cron_schedule(schedule)?;
                let tz = parse_timezone(timezone.as_deref())?;
                Ok(sched
                    .after(&after.with_timezone(&tz))
                    .next()
                    .map(|dt| dt.with_timezone(&Utc)))
            }
            _ => Ok(None),
        }
    }
}

/// IANA name parses through `chrono_tz`; `None` → `UTC`. Surfaces a
/// stable error type so service-layer callers can distinguish it from
/// generic validation failures.
pub fn parse_timezone(tz: Option<&str>) -> Result<chrono_tz::Tz, String> {
    match tz {
        None => Ok(chrono_tz::UTC),
        Some(name) => {
            chrono_tz::Tz::from_str(name).map_err(|e| format!("invalid timezone '{name}': {e}"))
        }
    }
}

pub fn parse_cron_schedule(expr: &str) -> Result<cron::Schedule, String> {
    cron::Schedule::from_str(expr).map_err(|e| format!("invalid cron expression '{expr}': {e}"))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowStepDef {
    AgentStep {
        name: String,
        skill: String,
        sandbox: Option<String>,
        /// Read or Write attach mode for the named sandbox.
        /// `None` → `Write`, preserving the original default.
        #[serde(default)]
        sandbox_mode: Option<SandboxAgentMode>,
        timeout_seconds: Option<u64>,
        /// Highest-precedence chain override; beats workflow + defaults.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_chain: Option<ModelChain>,
        /// Highest-precedence compaction override; beats workflow +
        /// role config (same precedence as `model_chain`). Partial —
        /// unset fields inherit. `{enabled: false}` is the minimal
        /// form for a step where no tool result is ever safe to
        /// prune: it disables *all* pruning, including the
        /// token-budget path (see `CompactionConfig::with_override`),
        /// so a step that outgrows its context window fails loudly
        /// instead of silently losing inputs.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compaction: Option<CompactionOverride>,
        /// JSON Schema describing the structured payload the agent
        /// must submit via the synthesised `submit_output` tool. The
        /// root is guaranteed `type: "object"` (enforced by
        /// [`OutputSchema`] validation on construction/deserialization).
        /// Old workflows / inputs that omit the field hydrate as
        /// [`default_output_schema`] (`{success, reason}`). Boxed
        /// to keep the [`WorkflowStepDef`] enum's `AgentStep` and
        /// `ToolStep` variants close in size (clippy
        /// `large_enum_variant`).
        #[serde(
            default = "default_output_schema_boxed",
            deserialize_with = "OutputSchema::deserialize_stored"
        )]
        output_schema: Box<OutputSchema>,
        /// Bare CEL boolean expression evaluated against the same
        /// `(trigger, steps, run)` context as `${{ … }}` substitution.
        /// `None` → step always runs (back-compat). `Some(expr)` and
        /// `expr` evaluates to `false` → step is skipped: emits
        /// `WorkflowRunEvent::StepSkipped`, the run continues to the
        /// next step. Downstream `${{ steps.<this>.outputs.X }}` refs
        /// resolve to `null` (whole-string splice) or `""` (embedded)
        /// per the existing CEL missing-key semantics. Compiled and
        /// validated at workflow create/update time.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    /// Deterministic single-tool dispatch — no agent loop, no LLM.
    /// `params` is the raw `arguments` object handed to the named
    /// top-level MCP tool after `${{ … }}` substitution against the
    /// run's trigger context and prior step outputs. The tool is
    /// dispatched as `AuthSubject::WorkflowExecutor` with the
    /// workflow's project authority; only `composable: true` tools
    /// can be invoked. The tool's `structured_content` becomes
    /// `StepResult.output`; `is_error: true` fails the step.
    ToolStep {
        name: String,
        /// Top-level tool name, e.g. `"workflow"` for sub-workflow
        /// dispatch via `command: trigger`.
        tool: String,
        /// Pre-substitution params; `${{ … }}` references are resolved
        /// against [`crate::workflow::template::TemplateContext`]
        /// at execution time.
        #[serde(default)]
        params: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        /// See `AgentStep::condition` — same semantics for ToolSteps.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    /// Deterministic dispatch to the `decide` tool: asks a decision model
    /// closed-set questions about `state` and exposes the calibrated
    /// answers to downstream `condition:` expressions. Output shape is
    /// fixed by the tool (`{success, model, answers, usage, confident,
    /// low_confidence}`) — no `output_schema` field. `state` and the
    /// question text fields may reference prior step outputs through
    /// `${{ … }}`-injected JSON values the same way an `agent_step`
    /// prompt does, so the same prompt-injection exposure applies.
    Decide {
        name: String,
        state: serde_json::Value,
        questions: std::collections::BTreeMap<String, decision_client::Question>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_confidence: Option<f64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    /// Runs a library JavaScript export as `(args, run)` without a model turn.
    ScriptStep {
        name: String,
        script: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        entry: Option<String>,
        #[serde(default = "default_script_args")]
        args: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_tool_calls: Option<usize>,
        #[serde(
            default = "default_output_schema_boxed",
            deserialize_with = "OutputSchema::deserialize_stored"
        )]
        output_schema: Box<OutputSchema>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    /// Parks the run until an inbound webhook event matches
    /// `resume_condition`. The webhook infrastructure resumes the
    /// run by evaluating inbound events against parked runs.
    Wait {
        name: String,
        /// Which webhook provider to listen on (e.g. "github_app",
        /// "concourse"). Independent of the workflow's own trigger
        /// provider.
        provider: String,
        /// CEL boolean expression. Context has three roots:
        /// `resume_payload` (inbound webhook payload), `trigger`
        /// (original trigger context of this run), `steps` (prior
        /// step outputs).
        resume_condition: String,
        /// Map of `output_name` → CEL expression. Each expression is
        /// evaluated against the resume context on event match and
        /// the resulting value becomes `steps.<wait>.outputs.<name>`
        /// for downstream steps. Empty map → step produces `{}`.
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        outputs: std::collections::BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
}

impl WorkflowStepDef {
    pub fn name(&self) -> &str {
        match self {
            WorkflowStepDef::AgentStep { name, .. }
            | WorkflowStepDef::ScriptStep { name, .. }
            | WorkflowStepDef::ToolStep { name, .. }
            | WorkflowStepDef::Decide { name, .. }
            | WorkflowStepDef::Wait { name, .. } => name,
        }
    }

    pub fn model_chain(&self) -> Option<&ModelChain> {
        match self {
            WorkflowStepDef::AgentStep { model_chain, .. } => model_chain.as_ref(),
            WorkflowStepDef::ScriptStep { .. }
            | WorkflowStepDef::ToolStep { .. }
            | WorkflowStepDef::Decide { .. }
            | WorkflowStepDef::Wait { .. } => None,
        }
    }

    pub fn compaction(&self) -> Option<&CompactionOverride> {
        match self {
            WorkflowStepDef::AgentStep { compaction, .. } => compaction.as_ref(),
            WorkflowStepDef::ScriptStep { .. }
            | WorkflowStepDef::ToolStep { .. }
            | WorkflowStepDef::Decide { .. }
            | WorkflowStepDef::Wait { .. } => None,
        }
    }

    /// Agent and script outputs share validation; tool steps and decide
    /// steps have a fixed shape owned by the tool, so neither declares one.
    pub fn output_schema(&self) -> Option<&OutputSchema> {
        match self {
            WorkflowStepDef::AgentStep { output_schema, .. }
            | WorkflowStepDef::ScriptStep { output_schema, .. } => Some(output_schema.as_ref()),
            WorkflowStepDef::ToolStep { .. }
            | WorkflowStepDef::Decide { .. }
            | WorkflowStepDef::Wait { .. } => None,
        }
    }

    /// Bare CEL boolean expression that gates step execution. `None`
    /// → step always runs.
    pub fn condition(&self) -> Option<&str> {
        match self {
            WorkflowStepDef::AgentStep { condition, .. }
            | WorkflowStepDef::ScriptStep { condition, .. }
            | WorkflowStepDef::ToolStep { condition, .. }
            | WorkflowStepDef::Decide { condition, .. }
            | WorkflowStepDef::Wait { condition, .. } => condition.as_deref(),
        }
    }
}

pub(crate) fn default_script_args() -> serde_json::Value {
    serde_json::json!({})
}

/// Boxed factory used by `serde(default = …)` on the `AgentStep` variant.
fn default_output_schema_boxed() -> Box<OutputSchema> {
    Box::new(default_output_schema())
}

/// Default `output_schema` injected when an `AgentStep` doesn't declare
/// one. Forces every workflow agent to terminate with at least
/// `{success, output}`; `reason` is optional and used on failure to
/// cite evidence. `output` carries the step's actual deliverable.
pub fn default_output_schema() -> OutputSchema {
    let schema = schemars::json_schema!({
        "type": "object",
        "required": ["success", "output"],
        "properties": {
            "success": {
                "type": "boolean",
                "description": "Did the step achieve its goal?"
            },
            "reason": {
                "type": "string",
                "description": "Optional one-paragraph meta-explanation of the outcome — typically used on failure to cite evidence."
            },
            "output": {
                "type": "string",
                "description": "The step's actual deliverable — the primary artifact, finding, or content the step produced. Distinct from `reason`, which is the meta-explanation."
            }
        }
    });
    OutputSchema::new(schema).expect("default schema has type=object root")
}

/// Top-level sandbox declaration on a workflow.
///
/// `Provisioned` decls are workflow-scoped: the executor brings them
/// up before the first step (fresh per run, modulo the workflow-scope
/// reuse handled by the sandbox repo) and suspends them after.
///
/// `Preexisting` decls reference an existing sandbox in the workflow's
/// project by its name (project-unique via the `(project_id,
/// name)` constraint on `sandboxes`). The executor only attaches and
/// detaches; it never creates, restarts, or suspends. The user owns
/// the sandbox lifecycle.
///
/// `type` is the discriminator on the wire (matching `WorkflowStepDef`
/// and `WorkflowTrigger` conventions in this module).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkflowSandboxDecl {
    Provisioned {
        name: String,
        #[serde(flatten)]
        mode: SandboxMode,
        #[serde(default)]
        specs: Option<SandboxSpecs>,
    },
    Preexisting {
        name: String,
    },
}

impl WorkflowSandboxDecl {
    pub fn name(&self) -> &str {
        match self {
            Self::Provisioned { name, .. } | Self::Preexisting { name } => name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema)]
pub struct SpaceWritesDecl {
    #[serde(default)]
    pub mode: SpaceWritesMode,
    #[serde(default)]
    pub on_failure: SpaceWritesFailure,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<SpaceWritesMessage>,
}

impl SpaceWritesDecl {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn opens_draft(&self) -> bool {
        self.mode != SpaceWritesMode::ReadOnly
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SpaceWritesMode {
    #[default]
    Merge,
    OpenPr,
    ReadOnly,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum SpaceWritesFailure {
    Keep,
    #[default]
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SpaceWritesMessage {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_output_schema_is_object_root() {
        let schema = default_output_schema();
        let value = serde_json::to_value(&schema).unwrap();
        assert_eq!(
            value.get("type").and_then(|t| t.as_str()),
            Some("object"),
            "MCP requires `type: object` at the schema root (memo 019dfc8c)"
        );
        let required = value
            .get("required")
            .and_then(|r| r.as_array())
            .expect("default schema declares required");
        let names: Vec<&str> = required.iter().filter_map(|v| v.as_str()).collect();
        assert!(names.contains(&"success"));
        assert!(names.contains(&"output"));
        // `reason` is optional — present in `properties` but not
        // `required`, since on success it's redundant with `output`.
        assert!(!names.contains(&"reason"));
        let properties = value
            .get("properties")
            .and_then(|p| p.as_object())
            .expect("default schema declares properties");
        assert!(properties.contains_key("reason"));
    }

    #[test]
    fn output_schema_new_accepts_object_root() {
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "type": "object",
            "required": ["x"],
        }))
        .unwrap();
        OutputSchema::new(schema).expect("object root accepted");
    }

    #[test]
    fn output_schema_new_rejects_array_root() {
        let schema: Schema =
            serde_json::from_value(serde_json::json!({ "type": "array" })).unwrap();
        assert_eq!(
            OutputSchema::new(schema),
            Err(OutputSchemaError::NotObjectRoot)
        );
    }

    #[test]
    fn output_schema_new_rejects_one_of_root() {
        let schema: Schema = serde_json::from_value(serde_json::json!({
            "oneOf": [
                { "type": "object" },
                { "type": "object" }
            ]
        }))
        .unwrap();
        assert_eq!(
            OutputSchema::new(schema),
            Err(OutputSchemaError::NotObjectRoot)
        );
    }

    #[test]
    fn output_schema_deserialize_rejects_non_object_root() {
        let res: Result<OutputSchema, _> =
            serde_json::from_value(serde_json::json!({ "type": "array" }));
        assert!(res.is_err(), "non-object roots must fail deserialization");
    }

    #[test]
    fn output_schema_accessor_returns_declared_with_control_flow_fields() {
        let custom_value = serde_json::json!({
            "type": "object",
            "required": ["verdict"],
            "properties": { "verdict": {"type": "string"} }
        });
        let custom: OutputSchema = serde_json::from_value(custom_value).unwrap();
        let step = WorkflowStepDef::AgentStep {
            name: "judge".into(),
            skill: "judge".into(),
            sandbox: None,
            sandbox_mode: None,
            timeout_seconds: None,
            model_chain: None,
            compaction: None,
            output_schema: Box::new(custom),
            condition: None,
        };
        let actual = serde_json::to_value(step.output_schema().expect("AgentStep")).unwrap();
        let props = actual["properties"].as_object().unwrap();
        assert!(props.contains_key("verdict"), "user field preserved");
        assert!(props.contains_key("success"), "success injected");
        assert!(props.contains_key("reason"), "reason injected");
        let required: Vec<&str> = actual["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"verdict"));
        assert!(required.contains(&"success"));
    }

    #[test]
    fn output_schema_defaults_when_yaml_omits_field() {
        // Tagged-enum struct format with discriminator + flat fields.
        let json = serde_json::json!({
            "type": "agent_step",
            "name": "noop",
            "skill": "noop",
            "sandbox": null,
            "sandbox_mode": null,
            "timeout_seconds": null
        });
        let step: WorkflowStepDef = serde_json::from_value(json).unwrap();
        let default = serde_json::to_value(default_output_schema()).unwrap();
        let actual = serde_json::to_value(step.output_schema().expect("AgentStep")).unwrap();
        assert_eq!(actual, default);
    }

    #[test]
    fn tool_step_round_trips_through_serde() {
        let step = WorkflowStepDef::ToolStep {
            name: "dispatch".into(),
            tool: "workflow".into(),
            params: serde_json::json!({
                "command": "trigger",
                "definition_id": "drua-test-failure",
                "payload": "${{ steps.triage.outputs.args }}"
            }),
            timeout_seconds: Some(60),
            condition: None,
        };
        let value = serde_json::to_value(&step).unwrap();
        assert_eq!(
            value.get("type").and_then(|v| v.as_str()),
            Some("tool_step")
        );
        assert_eq!(value.get("tool").and_then(|v| v.as_str()), Some("workflow"));
        let back: WorkflowStepDef = serde_json::from_value(value).unwrap();
        assert_eq!(back.name(), "dispatch");
        assert!(back.output_schema().is_none());
        assert!(back.model_chain().is_none());
    }

    #[test]
    fn decide_step_round_trips_through_serde() {
        let mut questions = std::collections::BTreeMap::new();
        questions.insert(
            "destination".to_string(),
            decision_client::Question::Noul {
                instructions: "Is `doc.body` a duplicate?".into(),
                criteria: None,
            },
        );
        let step = WorkflowStepDef::Decide {
            name: "triage".into(),
            state: serde_json::json!("${{ steps.prepare.outputs.result.pack }}"),
            questions,
            model: Some("typesafe/jev-1.13".into()),
            min_confidence: Some(0.8),
            timeout_seconds: Some(60),
            condition: None,
        };
        let value = serde_json::to_value(&step).unwrap();
        assert_eq!(value.get("type").and_then(|v| v.as_str()), Some("decide"));
        assert_eq!(
            value.get("state").and_then(|v| v.as_str()),
            Some("${{ steps.prepare.outputs.result.pack }}"),
            "state template reference must survive serialization unresolved"
        );
        let back: WorkflowStepDef = serde_json::from_value(value).unwrap();
        assert_eq!(back.name(), "triage");
        assert!(back.output_schema().is_none());
        assert!(back.model_chain().is_none());
        assert!(back.compaction().is_none());
        let WorkflowStepDef::Decide { state, .. } = &back else {
            panic!("expected Decide");
        };
        assert_eq!(
            state,
            &serde_json::json!("${{ steps.prepare.outputs.result.pack }}")
        );
    }

    /// `params` deserializes to `Value::Null` when omitted (serde
    /// default for an untagged `serde_json::Value`). The executor
    /// treats that as "no arguments" — see the
    /// `Value::Null => None` arm of the dispatch path in
    /// `executor::execute_tool_step`. The wire null is the
    /// idiomatic absent-marker; we don't rewrite it to `{}`.
    #[test]
    fn tool_step_omitted_params_deserializes_as_null() {
        let json = serde_json::json!({
            "type": "tool_step",
            "name": "noop",
            "tool": "whoami"
        });
        let step: WorkflowStepDef = serde_json::from_value(json).unwrap();
        match step {
            WorkflowStepDef::ToolStep { params, .. } => {
                assert_eq!(params, serde_json::Value::Null);
            }
            _ => panic!("expected ToolStep"),
        }
    }

    #[test]
    fn output_schema_default_round_trips_through_serde() {
        let step = WorkflowStepDef::AgentStep {
            name: "noop".into(),
            skill: "noop".into(),
            sandbox: None,
            sandbox_mode: None,
            timeout_seconds: None,
            model_chain: None,
            compaction: None,
            output_schema: Box::new(default_output_schema()),
            condition: None,
        };
        let value = serde_json::to_value(&step).unwrap();
        assert!(
            value.get("output_schema").is_some(),
            "output_schema is always serialized; never omitted"
        );
        let back: WorkflowStepDef = serde_json::from_value(value).unwrap();
        let back_schema = serde_json::to_value(back.output_schema()).unwrap();
        let default = serde_json::to_value(default_output_schema()).unwrap();
        assert_eq!(back_schema, default);
    }

    #[test]
    fn parse_cron_schedule_accepts_six_fields() {
        // sec min hr dom mon dow — every six hours
        assert!(parse_cron_schedule("0 0 */6 * * *").is_ok());
    }

    #[test]
    fn parse_cron_schedule_rejects_garbage() {
        let err = parse_cron_schedule("not a cron expression").unwrap_err();
        assert!(err.contains("invalid cron expression"));
    }

    #[test]
    fn parse_timezone_defaults_to_utc() {
        assert_eq!(parse_timezone(None).unwrap(), chrono_tz::UTC);
    }

    #[test]
    fn parse_timezone_accepts_iana_name() {
        assert_eq!(
            parse_timezone(Some("America/New_York")).unwrap(),
            chrono_tz::America::New_York
        );
    }

    #[test]
    fn parse_timezone_rejects_garbage() {
        let err = parse_timezone(Some("Mars/Olympus_Mons")).unwrap_err();
        assert!(err.contains("invalid timezone"));
    }

    #[test]
    fn cron_trigger_next_fire_at_returns_future_time() {
        let now = chrono::Utc::now();
        let trigger = WorkflowTrigger::Cron {
            schedule: "0 0 */6 * * *".to_string(),
            timezone: None,
            condition: None,
        };
        let next = trigger
            .next_fire_at(now)
            .unwrap()
            .expect("expression always has a next fire");
        assert!(next > now);
    }

    #[test]
    fn cron_trigger_next_fire_at_propagates_timezone_errors() {
        let trigger = WorkflowTrigger::Cron {
            schedule: "0 0 */6 * * *".to_string(),
            timezone: Some("Not/AZone".to_string()),
            condition: None,
        };
        let err = trigger.next_fire_at(chrono::Utc::now()).unwrap_err();
        assert!(err.contains("invalid timezone"));
    }

    #[test]
    fn cron_trigger_yaml_round_trip_via_serde() {
        let trigger = WorkflowTrigger::Cron {
            schedule: "0 */6 * * * *".to_string(),
            timezone: Some("UTC".to_string()),
            condition: None,
        };
        let s = serde_yaml::to_string(&trigger).unwrap();
        assert!(s.contains("type: cron"));
        assert!(s.contains("schedule: 0 */6 * * * *"));
        assert!(s.contains("timezone: UTC"));

        let back: WorkflowTrigger = serde_yaml::from_str(&s).unwrap();
        match back {
            WorkflowTrigger::Cron {
                schedule,
                timezone,
                condition,
            } => {
                assert_eq!(schedule, "0 */6 * * * *");
                assert_eq!(timezone.as_deref(), Some("UTC"));
                assert!(condition.is_none());
            }
            _ => panic!("expected Cron variant"),
        }
    }

    #[test]
    fn cron_trigger_yaml_omits_default_timezone() {
        let trigger = WorkflowTrigger::Cron {
            schedule: "0 */6 * * * *".to_string(),
            timezone: None,
            condition: None,
        };
        let s = serde_yaml::to_string(&trigger).unwrap();
        assert!(!s.contains("timezone"));
    }

    #[test]
    fn manual_trigger_with_condition_round_trips() {
        let trigger = WorkflowTrigger::Manual {
            condition: Some("trigger.payload.env == 'staging'".to_string()),
        };
        let s = serde_yaml::to_string(&trigger).unwrap();
        let back: WorkflowTrigger = serde_yaml::from_str(&s).unwrap();
        assert_eq!(back.condition(), Some("trigger.payload.env == 'staging'"));
    }

    #[test]
    fn manual_trigger_omits_absent_condition() {
        let trigger = WorkflowTrigger::Manual { condition: None };
        let s = serde_yaml::to_string(&trigger).unwrap();
        assert!(!s.contains("condition"));
    }

    #[test]
    fn custom_schema_gets_control_flow_fields_injected() {
        let schema: OutputSchema = serde_json::from_value(serde_json::json!({
            "type": "object",
            "required": ["verdict"],
            "properties": {
                "verdict": { "type": "string", "enum": ["pass", "fail"] }
            }
        }))
        .unwrap();
        let value = serde_json::to_value(&schema).unwrap();
        let props = value["properties"].as_object().unwrap();
        assert!(props.contains_key("verdict"), "user field kept");
        assert!(props.contains_key("success"), "success injected");
        assert!(props.contains_key("reason"), "reason injected");
        assert_eq!(props["success"]["type"], "boolean");
        assert_eq!(props["reason"]["type"], "string");

        let required: Vec<&str> = value["required"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert!(required.contains(&"success"), "success is required");
        assert!(required.contains(&"verdict"), "user required field kept");
        assert!(
            !required.contains(&"reason"),
            "reason stays optional (not in required)"
        );
    }

    #[test]
    fn schema_already_containing_success_reason_is_unchanged() {
        let input = serde_json::json!({
            "type": "object",
            "required": ["success", "data"],
            "properties": {
                "success": { "type": "boolean", "description": "custom desc" },
                "reason": { "type": "string", "description": "custom reason desc" },
                "data": { "type": "object" }
            }
        });
        let schema: OutputSchema = serde_json::from_value(input.clone()).unwrap();
        let output = serde_json::to_value(&schema).unwrap();
        assert_eq!(
            output["properties"]["success"]["description"], "custom desc",
            "existing success description preserved"
        );
        assert_eq!(
            output["properties"]["reason"]["description"], "custom reason desc",
            "existing reason description preserved"
        );
    }

    /// Old serialized triggers without the `condition` field must
    /// hydrate cleanly (replay-safety on `WorkflowDefinitionEvent::Initialized`).
    #[test]
    fn legacy_trigger_without_condition_deserializes_to_none() {
        let yaml = "type: webhook\nprovider: github_app\nsecret: whsec_x\n";
        let trigger: WorkflowTrigger = serde_yaml::from_str(yaml).unwrap();
        assert!(trigger.condition().is_none());

        let yaml = "type: manual\n";
        let trigger: WorkflowTrigger = serde_yaml::from_str(yaml).unwrap();
        assert!(trigger.condition().is_none());

        let yaml = "type: cron\nschedule: '0 0 * * * *'\n";
        let trigger: WorkflowTrigger = serde_yaml::from_str(yaml).unwrap();
        assert!(trigger.condition().is_none());
    }
}
