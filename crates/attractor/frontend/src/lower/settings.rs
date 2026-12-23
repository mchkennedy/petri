//! What a run's settings ask of the lowering, as resolved values.
//!
//! Attractor lowers a DOT file; it reads no settings file of its own. A
//! host frontend that has one (Fabro's `workflow.toml`, `.fabro/project.toml`
//! and the user settings layer) resolves it into a [`RunSettings`] and hands
//! that to [`crate::lower`]. The default is a bare run: no model default, no
//! environment, no hooks, no MCP servers, the reference
//! compaction values, and a checkout of the bound repository.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::compaction::CompactionSettings;
use super::skills::SkillSettings;
use crate::hooks::HookDefinition;
use crate::mcps::McpServer;

/// What the run's settings ask of the lowering. Field names follow the
/// `workflow.toml` sections they come from in Fabro; every value is
/// resolved (rendered, merged across layers) before it arrives here.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunSettings {
    /// Default agent tool permissions (`[run.agent] permissions`).
    pub permissions:    crate::AgentPermissions,
    /// The run goal the settings state, rendered (`[run] goal`, or the
    /// launch's goal above it). It replaces the graph's own `goal`
    /// attribute; `None` leaves the graph's in charge.
    pub goal:           Option<String>,
    /// Model defaults for LLM nodes (`[run.model]`, every layer applied).
    pub model:          ModelDefaults,
    /// The model the launch asks for, over [`Self::model`] and the graph's
    /// defaults, below a model a node names itself.
    pub model_override: ModelOverride,
    /// The resolved execution environment, when the run names one
    /// (`[run.environment]`).
    pub environment:    Option<Environment>,
    /// Agent context compaction (`lower::compaction`).
    pub compaction:     CompactionSettings,
    /// The workflow's own skill directories (`[run.agent] skills`).
    pub skills:         SkillSettings,
    /// Whether the run starts from a checkout of the repository and how
    /// much history it carries (`[run.clone]`).
    pub clone:          CloneSettings,
    /// The run's merged hooks, carried on the stage steps (`[[run.hooks]]`).
    pub hooks:          Vec<HookDefinition>,
    /// The run's merged MCP servers, carried on every agent node
    /// (`[run.agent.mcps]`).
    pub mcps:           Vec<McpServer>,
    /// The run's default agent backend (`[run.agent] backend` and
    /// `[run.agent.acp]`), below every graph and node choice.
    pub agent:          AgentDefault,
}

/// The run's default backend for every LLM use (agent nodes, prompt nodes,
/// prompted fan-ins and hooks), the lowest precedence: a graph `backend`,
/// a stylesheet rule and a node attribute each override it. `acp` is the
/// ACP agent in a step's `acp` shape (`{"command": [...]}` or `{"config":
/// {...}}`), the lowest-precedence agent for any LLM use on ACP. `model`
/// and `reasoning_effort` are that agent's defaults: they apply to a stage
/// that runs on this agent and names neither itself, never to a stage whose
/// node or graph names its own agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentDefault {
    /// `"api"` or `"acp"`, validated by the host frontend; `None` leaves the
    /// API.
    pub backend:          Option<String>,
    pub acp:              Option<Value>,
    /// The agent's default model, below a node's `model`, a stylesheet rule
    /// and the graph's `default_model`.
    pub model:            Option<String>,
    /// The agent's default reasoning effort, below a node's
    /// `reasoning_effort` and a stylesheet rule.
    pub reasoning_effort: Option<String>,
}

/// `[run.clone]`, with Fabro's defaults: enabled, 100 commits of history.
/// `depth = 0` is the full history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CloneSettings {
    pub enabled: bool,
    pub depth:   i64,
}

impl Default for CloneSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            depth:   100,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelDefaults {
    pub provider:         Option<String>,
    pub name:             Option<String>,
    pub reasoning_effort: Option<String>,
    /// `controls.speed`: `standard` or `fast`, the default an LLM node gets
    /// when it names none.
    pub speed:            Option<String>,
    /// `fallbacks`: the model-keyed chains as written, references in their
    /// canonical spelling ([`super::fallbacks`]).
    pub fallbacks:        BTreeMap<String, Vec<String>>,
}

/// The model a launch asks for. Each field applies on its own, to an LLM node
/// that names no model of its own: a node that names one keeps its provider
/// to the node and the defaults, so the launch's provider never pairs with a
/// model the node chose.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ModelOverride {
    pub provider: Option<String>,
    pub name:     Option<String>,
}

/// One environment value: a literal, or a secret name to resolve at spawn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EnvValue {
    Literal(String),
    Secret(String),
}

impl EnvValue {
    /// The JSON form a step config carries: the string, or a `$secret`
    /// reference.
    pub fn to_json(&self) -> Value {
        match self {
            Self::Literal(text) => Value::String(text.clone()),
            Self::Secret(name) => json!({ "$secret": name }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Environment {
    pub id:        String,
    /// `local`, `docker`, `daytona`, or a provider kind the host linked in,
    /// as written.
    pub provider:  String,
    /// `image.docker`, when set.
    pub image:     Option<String>,
    pub env:       BTreeMap<String, EnvValue>,
    /// `resources`, as Daytona runner sizing or a linked provider's.
    pub cpu_cores: Option<u32>,
    pub memory_mb: Option<u64>,
    pub disk_mb:   Option<u64>,
}

impl Environment {
    /// The sandbox backend this provider maps to, in the host's spelling.
    /// Any kind but the three Petri knows is one the host linked in.
    pub fn sandbox_backend(&self) -> &'static str {
        match self.provider.as_str() {
            "local" => "host",
            "docker" => "docker",
            "daytona" => "daytona",
            _ => "linked",
        }
    }
}

/// The merged hooks as the `Graph.params` value and the stage config value.
pub(super) fn hooks_param(hooks: &[HookDefinition]) -> Value {
    serde_json::to_value(hooks).unwrap_or(Value::Array(Vec::new()))
}

/// The merged MCP servers as an agent node's `mcps` config value.
pub(super) fn mcps_param(servers: &[McpServer]) -> Value {
    serde_json::to_value(servers).unwrap_or(Value::Array(Vec::new()))
}
