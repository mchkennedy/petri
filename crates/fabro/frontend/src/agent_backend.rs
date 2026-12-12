//! `[run.agent] backend` and `[run.agent.acp]` across the settings layers, a
//! Petri extension: the run's default backend for every LLM use (agent
//! nodes, prompt nodes, prompted fan-ins, prompt and agent hooks). The
//! bundle's `workflow.toml` wins, then `.fabro/project.toml`, then the host's
//! `settings.toml`, each key on its own, as `[run.agent] permissions`
//! layers. Every layer that sets a key is validated, even one a higher layer
//! overrides. The lowering puts the default below the graph's `backend`, a
//! stylesheet rule and a node attribute.

use frontend::{CompileInputs, Diagnostics, FileSource, Span};
use frontend_attractor::AgentDefault;
use frontend_attractor::hooks::{HookDefinition, HookKind};
use serde_json::Value;

use crate::PETRI_EXTENSION;
use crate::hooks::{self, PROJECT_FILE, SETTINGS_HOOKS_VAR};

/// The `unsupported.*` feature of a `backend` that is not `api` or `acp`.
pub(crate) const UNSUPPORTED_BACKEND: &str = "workflow_toml.run.agent.backend";
/// The `unsupported.*` feature of an `[run.agent.acp]` that names no agent.
pub(crate) const UNSUPPORTED_ACP: &str = "workflow_toml.run.agent.acp";

/// What one layer's `[run.agent]` sets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Layer {
    pub backend: Option<String>,
    /// The agent the layer's `[run.agent.acp]` names; `None` when the layer
    /// has no such table, or one with only Fabro's own keys.
    pub acp:     Option<Value>,
}

/// Read `backend` and `acp` of the `[run.agent]` table in `path`. A value
/// that is not a backend, or an `acp` table that is not an agent (nor only
/// Fabro's own keys), is refused; a key that is set warns that Fabro's
/// reference schema would refuse it.
pub(crate) fn read(agent: &toml::Table, path: &str, span: &Span, diags: &mut Diagnostics) -> Layer {
    let mut layer = Layer::default();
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
                "set `command = \"...\"` or a `config` table with a `command`",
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
/// names no agent (`None`): a layer may set Fabro's keys alone and leave the
/// agent to another layer, or to each node, as Fabro layers the table key by
/// key with the agent (`command` or `config`) as one key.
fn run_acp_agent(value: &toml::Value) -> Result<Option<Value>, String> {
    let Some(table) = value.as_table() else {
        return hooks::acp_agent(value).map(Some);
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
    if table.is_empty() {
        return Ok(None);
    }
    hooks::acp_agent(&toml::Value::Table(table)).map(Some)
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
/// leaves it to the layers below.
pub(crate) fn resolve(
    files: &dyn FileSource,
    inputs: &CompileInputs,
    workflow: Layer,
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
    AgentDefault {
        backend: workflow.backend.or(project.backend).or(settings.backend),
        acp:     workflow.acp.or(project.acp).or(settings.acp),
    }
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
/// agent takes `[run.agent.acp]`. A hook that names an agent but runs on
/// the API is refused, as a node's `acp.*` on the API is.
pub(crate) fn apply_to_hooks(
    default: &AgentDefault,
    hooks: &mut [HookDefinition],
    diags: &mut Diagnostics,
) {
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
        if on_acp && acp.is_none() {
            acp.clone_from(&default.acp);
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
