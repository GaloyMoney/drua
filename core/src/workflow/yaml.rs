//! YAML wire-format for `WorkflowDefinition`. Lives here (not in
//! `library/`) because the schema is workflow-specific; the library
//! only owns transport (`WriteOp`).

use llm::ModelChain;

use crate::agent::session::CompactionOverride;
use crate::primitives::WorkflowDefinitionId;
use crate::sandbox::{SandboxAgentMode, SandboxMode, SandboxSpecs};

use super::definition::default_script_args;
use super::definition::{default_output_schema, OutputSchema};

fn default_output_schema_boxed() -> Box<OutputSchema> {
    Box::new(default_output_schema())
}
use crate::skill::file::slugify;
use crate::skill::name_from_filename;

use super::definition::{SpaceWritesDecl, WorkflowSandboxDecl, WorkflowStepDef, WorkflowTrigger};

#[derive(Debug, serde::Serialize, serde::Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct WorkflowYaml {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<uuid::Uuid>,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    trigger: WorkflowTriggerYaml,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_chain: Option<ModelChain>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compaction: Option<CompactionOverride>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    sandboxes: Vec<WorkflowSandboxYaml>,
    #[serde(default, skip_serializing_if = "SpaceWritesDecl::is_default")]
    space_writes: SpaceWritesDecl,
    steps: Vec<WorkflowStepYaml>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    created: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    updated: String,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WorkflowSandboxYaml {
    Scratch {
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config: Option<ScratchYamlConfig>,
    },
    Repo {
        name: String,
        config: RepoYamlConfig,
    },
    /// References an existing sandbox in the workflow's project by
    /// name (project-unique). The workflow executor only attaches —
    /// no provisioning, no lifecycle management. No `config` block:
    /// the sandbox already has its own.
    Preexisting { name: String },
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ScratchYamlConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_size: Option<String>,
}

impl ScratchYamlConfig {
    fn into_specs(self) -> Option<SandboxSpecs> {
        match (self.cpu, self.memory, self.disk_size) {
            (Some(cpu), Some(memory), Some(disk_size)) => Some(SandboxSpecs {
                cpu,
                memory,
                disk_size,
            }),
            _ => None,
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct RepoYamlConfig {
    repo_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cpu: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disk_size: Option<String>,
}

impl RepoYamlConfig {
    fn split(self) -> (SandboxMode, Option<SandboxSpecs>) {
        let mode = SandboxMode::Repo {
            repo_url: self.repo_url,
            branch: self.branch,
        };
        let specs = match (self.cpu, self.memory, self.disk_size) {
            (Some(cpu), Some(memory), Some(disk_size)) => Some(SandboxSpecs {
                cpu,
                memory,
                disk_size,
            }),
            _ => None,
        };
        (mode, specs)
    }
}

impl WorkflowSandboxYaml {
    fn from_runtime(d: &WorkflowSandboxDecl) -> Self {
        match d {
            WorkflowSandboxDecl::Preexisting { name } => {
                WorkflowSandboxYaml::Preexisting { name: name.clone() }
            }
            WorkflowSandboxDecl::Provisioned { name, mode, specs } => {
                let (cpu, memory, disk_size) = match specs {
                    Some(s) => (
                        Some(s.cpu.clone()),
                        Some(s.memory.clone()),
                        Some(s.disk_size.clone()),
                    ),
                    None => (None, None, None),
                };
                match mode {
                    SandboxMode::Scratch => {
                        let config = if cpu.is_some() || memory.is_some() || disk_size.is_some() {
                            Some(ScratchYamlConfig {
                                cpu,
                                memory,
                                disk_size,
                            })
                        } else {
                            None
                        };
                        WorkflowSandboxYaml::Scratch {
                            name: name.clone(),
                            config,
                        }
                    }
                    SandboxMode::Repo { repo_url, branch } => WorkflowSandboxYaml::Repo {
                        name: name.clone(),
                        config: RepoYamlConfig {
                            repo_url: repo_url.clone(),
                            branch: branch.clone(),
                            cpu,
                            memory,
                            disk_size,
                        },
                    },
                }
            }
        }
    }

    fn into_runtime(self) -> WorkflowSandboxDecl {
        match self {
            WorkflowSandboxYaml::Preexisting { name } => WorkflowSandboxDecl::Preexisting { name },
            WorkflowSandboxYaml::Scratch { name, config } => WorkflowSandboxDecl::Provisioned {
                name,
                mode: SandboxMode::Scratch,
                specs: config.unwrap_or_default().into_specs(),
            },
            WorkflowSandboxYaml::Repo { name, config } => {
                let (mode, specs) = config.split();
                WorkflowSandboxDecl::Provisioned { name, mode, specs }
            }
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WorkflowTriggerYaml {
    Manual {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    Webhook {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    Cron {
        schedule: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timezone: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
}

impl Default for WorkflowTriggerYaml {
    fn default() -> Self {
        Self::Manual { condition: None }
    }
}

impl WorkflowTriggerYaml {
    fn from_runtime(t: &WorkflowTrigger) -> Self {
        match t {
            WorkflowTrigger::Manual { condition } => WorkflowTriggerYaml::Manual {
                condition: condition.clone(),
            },
            WorkflowTrigger::Webhook {
                provider,
                condition,
                ..
            } => WorkflowTriggerYaml::Webhook {
                provider: provider.clone(),
                condition: condition.clone(),
            },
            WorkflowTrigger::Cron {
                schedule,
                timezone,
                condition,
            } => WorkflowTriggerYaml::Cron {
                schedule: schedule.clone(),
                timezone: timezone.clone(),
                condition: condition.clone(),
            },
        }
    }
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum WorkflowStepYaml {
    AgentStep {
        name: String,
        skill: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sandbox_mode: Option<SandboxAgentMode>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model_chain: Option<ModelChain>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        compaction: Option<CompactionOverride>,
        #[serde(default = "default_output_schema_boxed")]
        output_schema: Box<OutputSchema>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    ToolStep {
        name: String,
        tool: String,
        #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
        params: serde_json::Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_seconds: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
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
        #[serde(default = "default_output_schema_boxed")]
        output_schema: Box<OutputSchema>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
    Wait {
        name: String,
        provider: String,
        resume_condition: String,
        #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
        outputs: std::collections::BTreeMap<String, String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        condition: Option<String>,
    },
}

impl WorkflowStepYaml {
    fn from_runtime(s: &WorkflowStepDef) -> Self {
        match s {
            WorkflowStepDef::AgentStep {
                name,
                skill,
                sandbox,
                sandbox_mode,
                timeout_seconds,
                model_chain,
                compaction,
                output_schema,
                condition,
            } => WorkflowStepYaml::AgentStep {
                name: name.clone(),
                skill: skill.clone(),
                sandbox: sandbox.clone(),
                sandbox_mode: *sandbox_mode,
                timeout_seconds: *timeout_seconds,
                model_chain: model_chain.clone(),
                compaction: compaction.clone(),
                output_schema: output_schema.clone(),
                condition: condition.clone(),
            },
            WorkflowStepDef::ToolStep {
                name,
                tool,
                params,
                timeout_seconds,
                condition,
            } => WorkflowStepYaml::ToolStep {
                name: name.clone(),
                tool: tool.clone(),
                params: params.clone(),
                timeout_seconds: *timeout_seconds,
                condition: condition.clone(),
            },
            WorkflowStepDef::Decide {
                name,
                state,
                questions,
                model,
                min_confidence,
                timeout_seconds,
                condition,
            } => WorkflowStepYaml::Decide {
                name: name.clone(),
                state: state.clone(),
                questions: questions.clone(),
                model: model.clone(),
                min_confidence: *min_confidence,
                timeout_seconds: *timeout_seconds,
                condition: condition.clone(),
            },
            WorkflowStepDef::ScriptStep {
                name,
                script,
                entry,
                args,
                timeout_seconds,
                max_tool_calls,
                output_schema,
                condition,
            } => WorkflowStepYaml::ScriptStep {
                name: name.clone(),
                script: script.clone(),
                entry: entry.clone(),
                args: args.clone(),
                timeout_seconds: *timeout_seconds,
                max_tool_calls: *max_tool_calls,
                output_schema: output_schema.clone(),
                condition: condition.clone(),
            },
            WorkflowStepDef::Wait {
                name,
                provider,
                resume_condition,
                outputs,
                condition,
            } => WorkflowStepYaml::Wait {
                name: name.clone(),
                provider: provider.clone(),
                resume_condition: resume_condition.clone(),
                outputs: outputs.clone(),
                condition: condition.clone(),
            },
        }
    }

    fn into_runtime(self) -> WorkflowStepDef {
        match self {
            WorkflowStepYaml::AgentStep {
                name,
                skill,
                sandbox,
                sandbox_mode,
                timeout_seconds,
                model_chain,
                compaction,
                output_schema,
                condition,
            } => WorkflowStepDef::AgentStep {
                name,
                skill,
                sandbox,
                sandbox_mode,
                timeout_seconds,
                model_chain,
                compaction,
                output_schema,
                condition,
            },
            WorkflowStepYaml::ToolStep {
                name,
                tool,
                params,
                timeout_seconds,
                condition,
            } => WorkflowStepDef::ToolStep {
                name,
                tool,
                params,
                timeout_seconds,
                condition,
            },
            WorkflowStepYaml::Decide {
                name,
                state,
                questions,
                model,
                min_confidence,
                timeout_seconds,
                condition,
            } => WorkflowStepDef::Decide {
                name,
                state,
                questions,
                model,
                min_confidence,
                timeout_seconds,
                condition,
            },
            WorkflowStepYaml::ScriptStep {
                name,
                script,
                entry,
                args,
                timeout_seconds,
                max_tool_calls,
                output_schema,
                condition,
            } => WorkflowStepDef::ScriptStep {
                name,
                script,
                entry,
                args,
                timeout_seconds,
                max_tool_calls,
                output_schema,
                condition,
            },
            WorkflowStepYaml::Wait {
                name,
                provider,
                resume_condition,
                outputs,
                condition,
            } => WorkflowStepDef::Wait {
                name,
                provider,
                resume_condition,
                outputs,
                condition,
            },
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn render_workflow_yaml(
    doc_id: WorkflowDefinitionId,
    name: &str,
    description: Option<&str>,
    trigger: &WorkflowTrigger,
    steps: &[WorkflowStepDef],
    sandboxes: &[WorkflowSandboxDecl],
    model_chain: Option<&ModelChain>,
    compaction: Option<&CompactionOverride>,
    space_writes: &SpaceWritesDecl,
    created_at: &str,
    updated_at: &str,
) -> String {
    let yaml = WorkflowYaml {
        id: Some(doc_id.into()),
        name: name.to_string(),
        description: description.map(|s| s.to_string()),
        trigger: WorkflowTriggerYaml::from_runtime(trigger),
        model_chain: model_chain.cloned(),
        compaction: compaction.cloned(),
        sandboxes: sandboxes
            .iter()
            .map(WorkflowSandboxYaml::from_runtime)
            .collect(),
        space_writes: space_writes.clone(),
        steps: steps.iter().map(WorkflowStepYaml::from_runtime).collect(),
        created: created_at.to_string(),
        updated: updated_at.to_string(),
    };
    serde_yaml::to_string(&yaml).unwrap_or_else(|e| format!("# yaml render error: {e}\n"))
}

/// Flat result of parsing a workflow YAML file from the library.
/// Replaces the old `(SyncedFile, ParsedFile)` pair the entity-import
/// pipeline used.
pub struct ParsedWorkflow {
    pub workflow_id: WorkflowDefinitionId,
    pub project_name: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub trigger: WorkflowTrigger,
    pub steps: Vec<WorkflowStepDef>,
    pub sandboxes: Vec<WorkflowSandboxDecl>,
    pub model_chain: Option<ModelChain>,
    pub compaction: Option<CompactionOverride>,
    pub space_writes: SpaceWritesDecl,
    pub created_at: String,
    pub updated_at: String,
    pub original_path: String,
    pub rendered: String,
    /// True when the on-disk form is non-canonical (no `id:`, stale path, …)
    /// and the importer should re-render to canonical form.
    pub needs_rewrite: bool,
}

/// `None` when the YAML is malformed or no name can be derived.
pub fn parse_workflow_yaml(content: &str, path: &str) -> Option<ParsedWorkflow> {
    let project_name = project_name_from_workflow_path(path);
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    let yaml: WorkflowYaml = match serde_yaml::from_str(trimmed) {
        Ok(yaml) => yaml,
        Err(e) => {
            tracing::warn!(path, error = %e, "workflow yaml did not parse; skipped");
            return None;
        }
    };

    let (workflow_id, has_id) = match yaml.id {
        Some(uuid) => (WorkflowDefinitionId::from(uuid), true),
        None => (WorkflowDefinitionId::new(), false),
    };

    let name = if !yaml.name.is_empty() {
        yaml.name
    } else {
        name_from_filename(path)?
    };

    let trigger = match yaml.trigger {
        WorkflowTriggerYaml::Manual { condition } => WorkflowTrigger::Manual { condition },
        WorkflowTriggerYaml::Webhook {
            provider,
            condition,
        } => WorkflowTrigger::Webhook {
            provider,
            secret: String::new(),
            condition,
        },
        WorkflowTriggerYaml::Cron {
            schedule,
            timezone,
            condition,
        } => WorkflowTrigger::Cron {
            schedule,
            timezone,
            condition,
        },
    };

    let steps: Vec<WorkflowStepDef> = yaml
        .steps
        .into_iter()
        .map(WorkflowStepYaml::into_runtime)
        .collect();
    let sandboxes: Vec<WorkflowSandboxDecl> = yaml
        .sandboxes
        .into_iter()
        .map(WorkflowSandboxYaml::into_runtime)
        .collect();

    let description = yaml.description;
    let model_chain = yaml.model_chain;
    let compaction = yaml.compaction;
    let space_writes = yaml.space_writes;

    let rendered = render_workflow_yaml(
        workflow_id,
        &name,
        description.as_deref(),
        &trigger,
        &steps,
        &sandboxes,
        model_chain.as_ref(),
        compaction.as_ref(),
        &space_writes,
        &yaml.created,
        &yaml.updated,
    );

    let canonical_path = canonical_workflow_path(&name, project_name.as_deref());
    let needs_rewrite = !has_id || canonical_path != path;

    Some(ParsedWorkflow {
        workflow_id,
        project_name,
        name,
        description,
        trigger,
        steps,
        sandboxes,
        model_chain,
        compaction,
        space_writes,
        created_at: yaml.created,
        updated_at: yaml.updated,
        original_path: path.to_string(),
        rendered,
        needs_rewrite,
    })
}

pub fn canonical_workflow_path(name: &str, project_name: Option<&str>) -> String {
    let slug = slugify(name);
    match project_name {
        Some(project) => format!("runtime/projects/{project}/workflows/{slug}.yml"),
        None => format!("runtime/workflows/{slug}.yml"),
    }
}

/// `runtime/projects/{project}/workflows/*.yml` → `Some(project)`;
/// `runtime/workflows/*.yml` → `None` (global).
pub fn project_name_from_workflow_path(relative_path: &str) -> Option<String> {
    let parts: Vec<&str> = relative_path.split('/').collect();
    if parts.len() >= 5
        && parts[0] == "runtime"
        && parts[1] == "projects"
        && parts[3] == "workflows"
    {
        Some(parts[2].to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::super::definition::{SpaceWritesFailure, SpaceWritesMessage, SpaceWritesMode};
    use super::*;

    fn sample_steps() -> Vec<WorkflowStepDef> {
        vec![WorkflowStepDef::AgentStep {
            name: "investigate".to_string(),
            skill: "alert-investigator".to_string(),
            sandbox: Some("investigation".to_string()),
            sandbox_mode: None,
            timeout_seconds: Some(120),
            model_chain: None,
            compaction: None,
            output_schema: Box::new(default_output_schema()),
            condition: None,
        }]
    }

    fn sample_sandboxes() -> Vec<WorkflowSandboxDecl> {
        vec![WorkflowSandboxDecl::Provisioned {
            name: "investigation".to_string(),
            mode: SandboxMode::Scratch,
            specs: None,
        }]
    }

    fn render(
        id: WorkflowDefinitionId,
        name: &str,
        description: Option<&str>,
        trigger: &WorkflowTrigger,
        sandboxes: &[WorkflowSandboxDecl],
    ) -> String {
        render_workflow_yaml(
            id,
            name,
            description,
            trigger,
            &sample_steps(),
            sandboxes,
            None,
            None,
            &SpaceWritesDecl::default(),
            "2026-04-29T00:00:00Z",
            "2026-04-29T00:00:00Z",
        )
    }

    #[test]
    fn workflow_yaml_roundtrip_global() {
        let id = WorkflowDefinitionId::new();
        let trigger = WorkflowTrigger::Webhook {
            provider: Some("zenduty".to_string()),
            secret: "whsec_should-not-be-serialized".to_string(),
            condition: None,
        };
        let content = render(
            id,
            "alert-response",
            Some("Investigate Zenduty alerts"),
            &trigger,
            &sample_sandboxes(),
        );
        assert!(!content.contains("whsec_should-not-be-serialized"));

        let path = canonical_workflow_path("alert-response", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        assert!(!parsed.needs_rewrite);

        assert_eq!(parsed.workflow_id, id);
        assert_eq!(parsed.project_name, None);
        assert_eq!(parsed.name, "alert-response");
        assert_eq!(
            parsed.description.as_deref(),
            Some("Investigate Zenduty alerts")
        );
        match parsed.trigger {
            WorkflowTrigger::Webhook {
                ref provider,
                ref secret,
                ..
            } => {
                assert_eq!(provider.as_deref(), Some("zenduty"));
                assert_eq!(secret, "");
            }
            _ => panic!("expected webhook trigger"),
        }
        assert_eq!(parsed.steps.len(), 1);
    }

    #[test]
    fn workflow_yaml_roundtrip_preserves_sandboxes() {
        let id = WorkflowDefinitionId::new();
        let content = render(
            id,
            "alert-response",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &sample_sandboxes(),
        );
        let path = canonical_workflow_path("alert-response", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        assert_eq!(parsed.sandboxes.len(), 1);
        assert_eq!(parsed.sandboxes[0].name(), "investigation");
        assert!(matches!(
            parsed.sandboxes[0],
            WorkflowSandboxDecl::Provisioned {
                mode: SandboxMode::Scratch,
                ..
            }
        ));
    }

    #[test]
    fn workflow_yaml_roundtrip_preserves_space_writes_block() {
        for decl in [
            SpaceWritesDecl {
                mode: SpaceWritesMode::Merge,
                on_failure: SpaceWritesFailure::Keep,
                message: Some(SpaceWritesMessage {
                    title: "curate: ${{ trigger.date }}".to_string(),
                    body: None,
                }),
            },
            SpaceWritesDecl {
                mode: SpaceWritesMode::OpenPr,
                on_failure: SpaceWritesFailure::Discard,
                message: Some(SpaceWritesMessage {
                    title: "${{ steps.proofread.outputs.pr_title }}".to_string(),
                    body: Some("${{ steps.proofread.outputs.pr_body }}".to_string()),
                }),
            },
            SpaceWritesDecl {
                mode: SpaceWritesMode::ReadOnly,
                on_failure: SpaceWritesFailure::Keep,
                message: None,
            },
        ] {
            let id = WorkflowDefinitionId::new();
            let content = render_workflow_yaml(
                id,
                "curate-dev-spaces",
                None,
                &WorkflowTrigger::Manual { condition: None },
                &sample_steps(),
                &[],
                None,
                None,
                &decl,
                "2026-09-26T00:00:00Z",
                "2026-09-26T00:00:00Z",
            );
            assert!(content.contains("space_writes:"), "got: {content}");

            let path = canonical_workflow_path("curate-dev-spaces", None);
            let parsed = parse_workflow_yaml(&content, &path).expect("parses");
            assert_eq!(parsed.space_writes, decl, "mode {:?}", decl.mode);
        }
    }

    #[test]
    fn workflow_yaml_message_without_body_omits_key() {
        let id = WorkflowDefinitionId::new();
        let decl = SpaceWritesDecl {
            mode: SpaceWritesMode::Merge,
            on_failure: SpaceWritesFailure::Keep,
            message: Some(SpaceWritesMessage {
                title: "curate: ${{ trigger.date }}".to_string(),
                body: None,
            }),
        };
        let content = render_workflow_yaml(
            id,
            "curate-dev-spaces",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &sample_steps(),
            &[],
            None,
            None,
            &decl,
            "2026-09-26T00:00:00Z",
            "2026-09-26T00:00:00Z",
        );
        assert!(!content.contains("body:"), "got: {content}");
    }

    #[test]
    fn workflow_yaml_omits_default_space_writes_block() {
        let id = WorkflowDefinitionId::new();
        let content = render_workflow_yaml(
            id,
            "no-space-writes",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &sample_steps(),
            &[],
            None,
            None,
            &SpaceWritesDecl::default(),
            "2026-09-24T00:00:00Z",
            "2026-09-24T00:00:00Z",
        );
        assert!(!content.contains("space_writes:"));
        let path = canonical_workflow_path("no-space-writes", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        assert!(parsed.space_writes.is_default());
    }

    #[test]
    fn workflow_yaml_project_scoped_path() {
        let path = "runtime/projects/team/workflows/foo.yml";
        assert_eq!(
            project_name_from_workflow_path(path),
            Some("team".to_string())
        );
    }

    #[test]
    fn canonical_workflow_path_omits_id_suffix() {
        assert_eq!(
            canonical_workflow_path("Hello World Workflow", Some("test")),
            "runtime/projects/test/workflows/hello-world-workflow.yml"
        );
        assert_eq!(
            canonical_workflow_path("alert-response", None),
            "runtime/workflows/alert-response.yml"
        );
    }

    #[test]
    fn workflow_yaml_without_id_needs_rewrite() {
        let content = "\
name: simple-flow
trigger:
  type: manual
steps:
  - type: agent_step
    name: step
    skill: my-skill
";
        let path = "runtime/workflows/simple-flow.yml";
        let parsed = parse_workflow_yaml(content, path).expect("parses");
        assert!(parsed.needs_rewrite);
        assert_eq!(parsed.name, "simple-flow");
        assert!(matches!(parsed.trigger, WorkflowTrigger::Manual { .. }));
    }

    #[test]
    fn workflow_yaml_roundtrip_cron_trigger() {
        let id = WorkflowDefinitionId::new();
        let trigger = WorkflowTrigger::Cron {
            schedule: "0 */6 * * * *".to_string(),
            timezone: Some("America/New_York".to_string()),
            condition: None,
        };
        let content = render(id, "scheduled", None, &trigger, &sample_sandboxes());
        assert!(content.contains("type: cron"));
        assert!(content.contains("schedule:"));
        assert!(content.contains("timezone: America/New_York"));

        let path = canonical_workflow_path("scheduled", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        match parsed.trigger {
            WorkflowTrigger::Cron {
                schedule, timezone, ..
            } => {
                assert_eq!(schedule, "0 */6 * * * *");
                assert_eq!(timezone.as_deref(), Some("America/New_York"));
            }
            _ => panic!("expected cron trigger"),
        }
    }

    #[test]
    fn workflow_yaml_roundtrip_cron_trigger_default_timezone() {
        let content = "\
name: scheduled
trigger:
  type: cron
  schedule: \"0 */6 * * * *\"
steps:
  - type: agent_step
    name: step
    skill: my-skill
";
        let path = "runtime/workflows/scheduled.yml";
        let parsed = parse_workflow_yaml(content, path).expect("parses");
        match parsed.trigger {
            WorkflowTrigger::Cron {
                schedule, timezone, ..
            } => {
                assert_eq!(schedule, "0 */6 * * * *");
                assert!(timezone.is_none());
            }
            _ => panic!("expected cron trigger"),
        }
    }

    #[test]
    fn workflow_yaml_returns_none_for_empty() {
        assert!(parse_workflow_yaml("", "runtime/workflows/x.yml").is_none());
    }

    #[test]
    fn workflow_yaml_roundtrip_custom_output_schema() {
        let id = WorkflowDefinitionId::new();
        let schema_value = serde_json::json!({
            "type": "object",
            "required": ["verdict"],
            "properties": {
                "verdict": { "type": "string", "enum": ["pass", "fail"] }
            }
        });
        let schema: OutputSchema = serde_json::from_value(schema_value).unwrap();
        let steps = vec![WorkflowStepDef::AgentStep {
            name: "judge".to_string(),
            skill: "judge".to_string(),
            sandbox: None,
            sandbox_mode: None,
            timeout_seconds: None,
            model_chain: None,
            compaction: None,
            output_schema: Box::new(schema),
            condition: None,
        }];
        let content = render_workflow_yaml(
            id,
            "judge-flow",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &steps,
            &[],
            None,
            None,
            &SpaceWritesDecl::default(),
            "2026-05-06T00:00:00Z",
            "2026-05-06T00:00:00Z",
        );
        assert!(
            content.contains("output_schema"),
            "custom schema must round-trip into the YAML"
        );
        let path = canonical_workflow_path("judge-flow", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        assert_eq!(parsed.steps.len(), 1);
        match &parsed.steps[0] {
            WorkflowStepDef::AgentStep { output_schema, .. } => {
                let actual = serde_json::to_value(output_schema).unwrap();
                let props = actual["properties"].as_object().unwrap();
                assert!(props.contains_key("verdict"), "user field preserved");
                assert!(props.contains_key("success"), "success injected");
                assert!(props.contains_key("reason"), "reason injected");
            }
            other => panic!("expected AgentStep, got {other:?}"),
        }
    }

    #[test]
    fn workflow_yaml_roundtrip_step_compaction_enabled_false() {
        use crate::agent::session::CompactionOverride;

        let id = WorkflowDefinitionId::new();
        let steps = vec![WorkflowStepDef::AgentStep {
            name: "plan".to_string(),
            skill: "curate".to_string(),
            sandbox: None,
            sandbox_mode: None,
            timeout_seconds: None,
            model_chain: None,
            compaction: Some(CompactionOverride {
                enabled: Some(false),
                ..Default::default()
            }),
            output_schema: Box::new(default_output_schema()),
            condition: None,
        }];
        let content = render_workflow_yaml(
            id,
            "curate-live",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &steps,
            &[],
            None,
            None,
            &SpaceWritesDecl::default(),
            "2026-10-04T00:00:00Z",
            "2026-10-04T00:00:00Z",
        );
        assert!(content.contains("enabled: false"));

        let path = canonical_workflow_path("curate-live", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        match &parsed.steps[0] {
            WorkflowStepDef::AgentStep { compaction, .. } => {
                assert_eq!(compaction.as_ref().unwrap().enabled, Some(false));
            }
            other => panic!("expected AgentStep, got {other:?}"),
        }
    }

    #[test]
    fn workflow_yaml_roundtrip_step_compaction_prune_after_seconds_null() {
        // Pins the double-Option spelling: an explicit `null` on the
        // step's `compaction.prune_after_seconds` must survive the
        // round trip as `Some(None)` (explicit clear), not collapse to
        // `None` (inherit from the role) — the same distinction the
        // chart's `with` -> `hasKey` fix exists to preserve.
        let yaml_with_explicit_null = "\
name: curate-live
trigger:
  type: manual
steps:
  - type: agent_step
    name: plan
    skill: curate
    compaction:
      prune_after_seconds: null
";
        let path = "runtime/workflows/curate-live.yml";
        let parsed = parse_workflow_yaml(yaml_with_explicit_null, path).expect("parses");
        match &parsed.steps[0] {
            WorkflowStepDef::AgentStep { compaction, .. } => {
                assert_eq!(compaction.as_ref().unwrap().prune_after_seconds, Some(None));
            }
            other => panic!("expected AgentStep, got {other:?}"),
        }

        // Re-rendered YAML round-trips the same explicit clear.
        let reparsed = parse_workflow_yaml(&parsed.rendered, path).expect("re-parses");
        match &reparsed.steps[0] {
            WorkflowStepDef::AgentStep { compaction, .. } => {
                assert_eq!(compaction.as_ref().unwrap().prune_after_seconds, Some(None));
            }
            other => panic!("expected AgentStep, got {other:?}"),
        }

        // An override with no `compaction` key at all leaves the step's
        // override absent (inherit), not an explicit clear.
        let yaml_without_compaction = "\
name: other-flow
trigger:
  type: manual
steps:
  - type: agent_step
    name: step
    skill: my-skill
";
        let parsed2 = parse_workflow_yaml(yaml_without_compaction, "runtime/workflows/x.yml")
            .expect("parses");
        match &parsed2.steps[0] {
            WorkflowStepDef::AgentStep { compaction, .. } => assert!(compaction.is_none()),
            other => panic!("expected AgentStep, got {other:?}"),
        }
    }

    #[test]
    fn workflow_yaml_round_trips_default_output_schema_for_old_workflows() {
        // YAML written before the field existed (or with the field
        // explicitly omitted on input) hydrates to the default schema
        // and round-trips cleanly thereafter.
        let yaml_without_field = "\
name: simple-flow
trigger:
  type: manual
steps:
  - type: agent_step
    name: step
    skill: my-skill
";
        let parsed = parse_workflow_yaml(yaml_without_field, "runtime/workflows/simple-flow.yml")
            .expect("parses");
        let step = &parsed.steps[0];
        let actual = serde_json::to_value(step.output_schema().expect("AgentStep")).unwrap();
        let default = serde_json::to_value(default_output_schema()).unwrap();
        assert_eq!(actual, default);
        // Re-rendered YAML now contains the default schema explicitly.
        assert!(parsed.rendered.contains("output_schema"));
    }

    #[test]
    fn workflow_yaml_renders_typed_sandboxes_with_nested_config() {
        let id = WorkflowDefinitionId::new();
        let content = render(
            id,
            "alert-response",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &[
                WorkflowSandboxDecl::Provisioned {
                    name: "investigation".to_string(),
                    mode: SandboxMode::Scratch,
                    specs: None,
                },
                WorkflowSandboxDecl::Provisioned {
                    name: "build".to_string(),
                    mode: SandboxMode::Repo {
                        repo_url: "https://github.com/GaloyMoney/drua".to_string(),
                        branch: Some("main".to_string()),
                    },
                    specs: Some(SandboxSpecs {
                        cpu: "1".to_string(),
                        memory: "2Gi".to_string(),
                        disk_size: "20Gi".to_string(),
                    }),
                },
                WorkflowSandboxDecl::Preexisting {
                    name: "oncall-shell".to_string(),
                },
            ],
        );
        assert!(content.contains("type: scratch"));
        assert!(content.contains("type: repo"));
        assert!(content.contains("type: preexisting"));
        assert!(content.contains("config:"));
        let path = canonical_workflow_path("alert-response", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        assert_eq!(parsed.sandboxes.len(), 3);
    }

    #[test]
    fn workflow_yaml_roundtrip_preserves_preexisting_sandbox() {
        let id = WorkflowDefinitionId::new();
        let content = render(
            id,
            "uses-existing",
            None,
            &WorkflowTrigger::Manual { condition: None },
            &[WorkflowSandboxDecl::Preexisting {
                name: "investigation".to_string(),
            }],
        );
        assert!(content.contains("type: preexisting"));

        let path = canonical_workflow_path("uses-existing", None);
        let parsed = parse_workflow_yaml(&content, &path).expect("parses");
        assert_eq!(parsed.sandboxes.len(), 1);
        assert!(matches!(
            &parsed.sandboxes[0],
            WorkflowSandboxDecl::Preexisting { name } if name == "investigation"
        ));
    }

    // I2-a: `deny_unknown_fields` on the YAML-only mirror types. Each
    // internally-tagged enum gets a pair of tests: the discriminator
    // (`type:`) plus a valid body still parses, and an unknown key
    // inside a variant body is rejected rather than silently dropped.

    #[test]
    fn workflow_yaml_rejects_unknown_top_level_key() {
        let content = "\
name: simple-flow
trigger:
  type: manual
unknown_top_level_key: true
steps:
  - type: agent_step
    name: step
    skill: my-skill
";
        assert!(
            serde_yaml::from_str::<WorkflowYaml>(content).is_err(),
            "unexpected top-level key must be rejected, not silently dropped"
        );
    }

    #[test]
    fn workflow_sandbox_yaml_valid_variants_parse() {
        for yaml in [
            "type: scratch\nname: investigation\n",
            "type: scratch\nname: investigation\nconfig:\n  cpu: \"1\"\n  memory: 1Gi\n  disk_size: 10Gi\n",
            "type: repo\nname: build\nconfig:\n  repo_url: https://github.com/GaloyMoney/drua\n",
            "type: preexisting\nname: oncall-shell\n",
        ] {
            assert!(
                serde_yaml::from_str::<WorkflowSandboxYaml>(yaml).is_ok(),
                "valid sandbox yaml must still parse: {yaml}"
            );
        }
    }

    #[test]
    fn workflow_sandbox_yaml_rejects_unknown_key_in_body() {
        for yaml in [
            "type: scratch\nname: investigation\nbogus: true\n",
            "type: repo\nname: build\nconfig:\n  repo_url: https://x\n  bogus: true\n",
            "type: preexisting\nname: shell\nbogus: true\n",
        ] {
            assert!(
                serde_yaml::from_str::<WorkflowSandboxYaml>(yaml).is_err(),
                "unknown key must be rejected: {yaml}"
            );
        }
    }

    #[test]
    fn workflow_trigger_yaml_valid_variants_parse() {
        for yaml in [
            "type: manual\n",
            "type: manual\ncondition: \"trigger.x == 1\"\n",
            "type: webhook\nprovider: zenduty\n",
            "type: cron\nschedule: \"0 */6 * * * *\"\ntimezone: UTC\n",
        ] {
            assert!(
                serde_yaml::from_str::<WorkflowTriggerYaml>(yaml).is_ok(),
                "valid trigger yaml must still parse: {yaml}"
            );
        }
    }

    #[test]
    fn workflow_trigger_yaml_rejects_unknown_key_in_body() {
        for yaml in [
            "type: manual\nbogus: true\n",
            "type: webhook\nprovider: zenduty\nbogus: true\n",
            "type: cron\nschedule: \"0 */6 * * * *\"\nbogus: true\n",
        ] {
            assert!(
                serde_yaml::from_str::<WorkflowTriggerYaml>(yaml).is_err(),
                "unknown key must be rejected: {yaml}"
            );
        }
    }

    #[test]
    fn workflow_step_yaml_valid_variants_parse() {
        for yaml in [
            "type: agent_step\nname: step\nskill: my-skill\n",
            "type: tool_step\nname: step\ntool: whoami\n",
            "type: script_step\nname: step\nscript: space:docs/x.js\n",
            "type: wait\nname: step\nprovider: concourse\nresume_condition: \"true\"\n",
            "type: decide\nname: step\nstate: x\nquestions:\n  q:\n    type: noul\n    instructions: ok\n",
        ] {
            assert!(
                serde_yaml::from_str::<WorkflowStepYaml>(yaml).is_ok(),
                "valid step yaml must still parse: {yaml}"
            );
        }
    }

    #[test]
    fn workflow_step_yaml_rejects_invalid_nested_output_type() {
        let yaml = r#"
type: script_step
name: check
script: check
output_schema:
  type: object
  properties:
    quantity: {type: int}
"#;
        let error = serde_yaml::from_str::<WorkflowStepYaml>(yaml).unwrap_err();
        assert!(
            error.to_string().contains("/properties/quantity/type"),
            "{error}"
        );
    }

    #[test]
    fn workflow_step_yaml_rejects_unknown_key_in_body() {
        for yaml in [
            "type: agent_step\nname: step\nskill: my-skill\nbogus: true\n",
            "type: tool_step\nname: step\ntool: whoami\nbogus: true\n",
            "type: script_step\nname: step\nscript: space:docs/x.js\nbogus: true\n",
            "type: wait\nname: step\nprovider: concourse\nresume_condition: \"true\"\nbogus: true\n",
            "type: decide\nname: step\nstate: x\nquestions:\n  q:\n    type: noul\n    instructions: ok\nbogus: true\n",
        ] {
            assert!(
                serde_yaml::from_str::<WorkflowStepYaml>(yaml).is_err(),
                "unknown key must be rejected: {yaml}"
            );
        }
    }

    #[test]
    fn scratch_yaml_config_rejects_unknown_key() {
        assert!(serde_yaml::from_str::<ScratchYamlConfig>("cpu: \"1\"\nbogus: true\n").is_err());
    }

    #[test]
    fn repo_yaml_config_rejects_unknown_key() {
        assert!(
            serde_yaml::from_str::<RepoYamlConfig>("repo_url: https://x\nbogus: true\n").is_err()
        );
    }
}

#[cfg(test)]
mod script_step_tests {
    use super::*;

    #[test]
    fn script_step_yaml_round_trip_and_defaults() {
        for yaml in [
            "type: script_step\nname: inventory\nscript: space:docs/tasks.js\n",
            "type: script_step\nname: inventory\nscript: space:docs/tasks.js\nentry: inventory\nargs:\n  plan: '${{ steps.plan.outputs }}'\nmax_tool_calls: 1500\ntimeout_seconds: 900\ncondition: steps.plan.outputs.success\noutput_schema:\n  type: object\n  required: [success, inventory_path]\n",
        ] {
            let step: WorkflowStepYaml = serde_yaml::from_str(yaml).unwrap();
            let runtime = step.into_runtime();
            let rendered = serde_yaml::to_string(&WorkflowStepYaml::from_runtime(&runtime)).unwrap();
            let back: WorkflowStepYaml = serde_yaml::from_str(&rendered).unwrap();
            assert_eq!(serde_json::to_value(&runtime).unwrap(), serde_json::to_value(back.into_runtime()).unwrap());
            if !yaml.contains("entry:") {
                let WorkflowStepDef::ScriptStep { entry, args, output_schema, .. } = runtime else { panic!() };
                assert_eq!(entry.as_deref().unwrap_or("run"), "run");
                assert_eq!(args, serde_json::json!({}));
                assert_eq!(serde_json::to_value(output_schema).unwrap(), serde_json::to_value(default_output_schema()).unwrap());
            }
        }
    }
}
