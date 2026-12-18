//! `[run.agent] backend` and `[run.agent.acp]` across the settings layers, a
//! Petri extension: the run's default backend for every LLM use (agent
//! nodes, prompt nodes, prompted fan-ins, prompt and agent hooks). The
//! bundle's `workflow.toml` wins, then `.fabro/project.toml`, then the host's
//! `settings.toml`, each key on its own, as `[run.agent] permissions`
//! layers. Every layer that sets a key is validated, even one a higher layer
//! overrides. The lowering puts the default below the graph's `backend`, a
//! stylesheet rule and a node attribute.
//!
//! `[run.agent.acp]` names the agent (`command`, `config`, or `id`, a
//! reference to the host's ACP agent catalog, [`crate::acp_agents`]) and may
//! carry the agent's defaults, `model` and `reasoning_effort`. The highest
//! layer that names an agent wins whole, and everything below it is not
//! read; a layer above it that names no agent may still set either default,
//! which is how a workflow picks a model for the agent the host's settings
//! name. The defaults travel with that agent: the lowering applies them to
//! the stages that run on it, never to a node or graph that names its own.

use frontend::{CompileInputs, Diagnostics, FileSource, Span};
use frontend_attractor::AgentDefault;
use frontend_attractor::hooks::{HookDefinition, HookKind};
use serde_json::Value;

use crate::PETRI_EXTENSION;
use crate::acp_agents::{AcpAgentCatalog, AgentRef, AgentTable, ResolvedAgent};
use crate::hooks::{PROJECT_FILE, SETTINGS_HOOKS_VAR};

/// The `unsupported.*` feature of a `backend` that is not `api` or `acp`.
pub(crate) const UNSUPPORTED_BACKEND: &str = "workflow_toml.run.agent.backend";
/// The `unsupported.*` feature of an `[run.agent.acp]` that names no agent.
pub(crate) const UNSUPPORTED_ACP: &str = "workflow_toml.run.agent.acp";

/// What one layer's `[run.agent]` sets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Layer {
    pub backend: Option<String>,
    /// The layer's `[run.agent.acp]`, Fabro's own keys removed: the agent
    /// it names, if any, and the defaults beside it. Empty when the layer
    /// has no such table, or one with only Fabro's own keys.
    pub acp:     AgentTable,
    /// The file the layer was read from, for the diagnostics of a reference
    /// that does not resolve.
    pub path:    String,
}

/// Read `backend` and `acp` of the `[run.agent]` table in `path`. A value
/// that is not a backend, or an `acp` table that is not an agent (nor only
/// Fabro's own keys), is refused; a key that is set warns that Fabro's
/// reference schema would refuse it.
pub(crate) fn read(agent: &toml::Table, path: &str, span: &Span, diags: &mut Diagnostics) -> Layer {
    let mut layer = Layer {
        path: path.to_owned(),
        ..Layer::default()
    };
    if let Some(value) = agent.get("backend") {
        match value.as_str() {
            Some(backend @ ("api" | "acp")) => layer.backend = Some(backend.to_owned()),
            _ => diags.unsupported(
                UNSUPPORTED_BACKEND,
                span.clone(),
                format!("invalid `run.agent.backend` in `{path}`"),
                "use \"api\" or \"acp\"",
            ),
        }
        extension(path, "run.agent.backend", span, diags);
    }
    if let Some(value) = agent.get("acp") {
        match run_acp_agent(value) {
            Ok(agent) => layer.acp = agent,
            Err(problem) => diags.unsupported(
                UNSUPPORTED_ACP,
                span.clone(),
                format!("`[run.agent.acp]` in `{path}` {problem}"),
                "set `command = \"...\"`, a `config` table with a `command`, or `id = \"...\"` \
                 naming an agent of the host's catalog",
            ),
        }
        extension(path, "run.agent.acp", span, diags);
    }
    layer
}

/// The run's `[run.agent.acp]`: a hook's agent table, plus two keys that
/// are Fabro's alone: `read_only_mode` (the session mode Fabro's Ask Fabro
/// selects on the agent, a string) and `fabro_mcp` (how Fabro offers its run
/// tools to the agent: `auto`, `http`, `stdio` or `off`). Both go no further:
/// the steps the run lowers to start the agent without them, and Fabro reads
/// them from its own settings. A table with neither `command` nor `config`
/// names no agent: a layer may set Fabro's keys or the agent's defaults
/// (`model`, `reasoning_effort`) alone and leave the agent to another layer,
/// or to each node, as Fabro layers the table key by key with the agent
/// (`command`, `config` or `id`) as one key.
fn run_acp_agent(value: &toml::Value) -> Result<AgentTable, String> {
    let Some(table) = value.as_table() else {
        return Err("must be a table with `command`, `config` or `id`".into());
    };
    let mut table = table.clone();
    match table.remove("read_only_mode") {
        None | Some(toml::Value::String(_)) => {}
        Some(_) => return Err("`read_only_mode` must be a string".into()),
    }
    match table.remove("fabro_mcp") {
        None => {}
        Some(toml::Value::String(mode)) if FABRO_MCP_MODES.contains(&mode.as_str()) => {}
        Some(_) => {
            return Err(format!(
                "`fabro_mcp` must be one of {}",
                FABRO_MCP_MODES
                    .iter()
                    .map(|mode| format!("`{mode}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    AgentTable::read(&table)
}

/// The values Fabro's `[run.agent.acp] fabro_mcp` takes.
const FABRO_MCP_MODES: &[&str] = &["auto", "http", "stdio", "off"];

fn extension(path: &str, key: &str, span: &Span, diags: &mut Diagnostics) {
    diags.warning(
        PETRI_EXTENSION,
        span.clone(),
        format!(
            "`{key}` in `{path}` is a Petri extension; the reference Fabro settings schema does \
             not accept it"
        ),
    );
}

/// The run default: each key from `workflow` (what the bundle's
/// `workflow.toml` set), else the project layer's, else the host settings
/// layer's. The agent is one key: the highest layer that names one wins
/// whole, and a layer that sets only Fabro's own `[run.agent.acp]` keys
/// leaves it to the layers below. The agent's `model` and
/// `reasoning_effort` come from that layer (a catalog entry's under the
/// ones written beside `id`) and from the layers above it, the highest
/// first; a default with no agent to travel with is dropped. Every layer's
/// reference is resolved against `catalog`, even one a higher layer
/// overrides.
pub(crate) fn resolve(
    files: &dyn FileSource,
    inputs: &CompileInputs,
    workflow: Layer,
    catalog: Option<&AcpAgentCatalog>,
    diags: &mut Diagnostics,
) -> AgentDefault {
    let project = files
        .read(PROJECT_FILE)
        .map(|text| layer(&text, PROJECT_FILE, diags))
        .unwrap_or_default();
    let settings = match inputs.vars.get(SETTINGS_HOOKS_VAR) {
        Some(Value::String(text)) => layer(text, "settings.toml", diags),
        _ => Layer::default(),
    };
    let mut default = AgentDefault::default();
    let mut named = false;
    for layer in [workflow, project, settings] {
        default.backend = default.backend.or(layer.backend);
        let owner = format!("`[run.agent.acp]` in `{}`", layer.path);
        let agent = layer
            .acp
            .resolve(&owner, &Span::file(&layer.path), catalog, diags);
        if named {
            continue;
        }
        default.model = default.model.or(agent.model);
        default.reasoning_effort = default.reasoning_effort.or(agent.reasoning_effort);
        if agent.acp.is_some() {
            default.acp = agent.acp;
            named = true;
        }
    }
    if !named {
        default.model = None;
        default.reasoning_effort = None;
    }
    default
}

/// One lower layer's `[run.agent]`. Malformed TOML is the other layer
/// readers' to report.
fn layer(text: &str, path: &str, diags: &mut Diagnostics) -> Layer {
    let Ok(table) = text.parse::<toml::Table>() else {
        return Layer::default();
    };
    let Some(agent) = table
        .get("run")
        .and_then(toml::Value::as_table)
        .and_then(|run| run.get("agent"))
        .and_then(toml::Value::as_table)
    else {
        return Layer::default();
    };
    read(agent, path, &Span::file(path), diags)
}

/// Apply the run default to the merged prompt and agent hooks: a hook that
/// names no backend takes the default's, and a hook on ACP that names no
/// agent takes `[run.agent.acp]` with its defaults. A hook's own `acp` that
/// references the catalog (`id`) is resolved here, the entry's defaults
/// under the hook's. A hook that names an agent but runs on the API is
/// refused, as a node's `acp.*` on the API is.
pub(crate) fn apply_to_hooks(
    default: &AgentDefault,
    hooks: &mut [HookDefinition],
    catalog: Option<&AcpAgentCatalog>,
    diags: &mut Diagnostics,
) {
    let default_agent = ResolvedAgent {
        acp:              default.acp.clone(),
        model:            default.model.clone(),
        reasoning_effort: default.reasoning_effort.clone(),
    };
    for hook in hooks {
        let (HookKind::Prompt { backend, acp, .. } | HookKind::Agent { backend, acp, .. }) =
            &mut hook.kind
        else {
            continue;
        };
        if backend.is_none() {
            backend.clone_from(&default.backend);
        }
        let on_acp = backend.as_deref() == Some("acp");
        if let Some(id) = acp
            .as_ref()
            .and_then(|acp| acp.get("id"))
            .and_then(Value::as_str)
        {
            let path = hook.source.as_deref().unwrap_or("hooks");
            let text = |key: &str| {
                acp.as_ref()
                    .and_then(|acp| acp.get(key))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let table = AgentTable {
                agent:            Some(AgentRef::Catalog(id.to_owned())),
                model:            text("model"),
                reasoning_effort: text("reasoning_effort"),
            };
            let owner = format!("the `acp` of hook `{}` in `{path}`", hook.name);
            *acp = table
                .resolve(&owner, &Span::file(path), catalog, diags)
                .hook_value();
        } else if on_acp && acp.is_none() {
            *acp = default_agent.hook_value();
        }
        if !on_acp && acp.is_some() {
            let path = hook.source.as_deref().unwrap_or("hooks");
            diags.push(
                frontend::Diagnostic::error(
                    "fabro.hooks.backend",
                    Span::file(path),
                    format!(
                        "hook `{}` in `{path}` sets `acp` but runs on the API",
                        hook.name
                    ),
                )
                .with_hint("set `backend = \"acp\"` on the hook, or remove `acp`"),
            );
        }
    }
}
