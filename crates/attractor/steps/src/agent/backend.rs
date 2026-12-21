//! The two agent transports share the step's output contract and repair loop.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use execution::hooks::{HookPoint, HookServiceHandle};
use frontend_attractor::kinds::RETRY_REQUESTED_CLASS;
use frontend_attractor::mcps::McpServer;
use ir::{Control, Value};
use lithos_llm::types::Usage;
use pebble_coding_agent::{CodingAgentExport, CodingInput, InputContent, ShutdownReason};
use serde::Deserialize;
use smol_str::SmolStr;
use steps::{SECRET_UNAVAILABLE_CLASS, StepCtx};
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::AgentConfig;
use crate::acp::{
    AcpError, AcpHooks, AgentCommand, Client, Effective, SelectError, Selection, Stage,
    UNAVAILABLE_CLASS,
};
use crate::fallback::{ModelFailure, Plan};
use crate::hooks::{ToolHookBinding, step_view};
use crate::pebble::{NativeSession, Resume};
use crate::{host_mcp, permissions};

/// How an agent node runs. The native API agent is the default, as Fabro's
/// `select_run_backend` picks `Api` for a node that names no backend; the
/// pinned bundles name none.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AgentBackend {
    Acp,
    #[default]
    Api,
}

/// The authored command is separate from workflow data. ACP still receives
/// their concatenation; only the native session expands skills.
pub(crate) enum Prompt {
    Authored {
        before: String,
        text:   String,
        after:  String,
    },
    Generated(String),
}

impl Prompt {
    /// The text an ACP agent receives: the parts in order.
    pub(crate) fn assembled(self) -> String {
        match self {
            Self::Authored {
                mut before,
                text,
                after,
            } => {
                before.push_str(&text);
                before.push_str(&after);
                before
            }
            Self::Generated(text) => text,
        }
    }

    fn into_coding_input(self) -> CodingInput {
        match self {
            Self::Authored {
                before,
                text,
                after,
            } => CodingInput::from(prompt_content(text))
                .with_context(prompt_content(before), prompt_content(after)),
            Self::Generated(text) => CodingInput::text(text).without_skill_expansion(),
        }
    }
}

/// An absent prompt segment must not become an empty text block:
/// providers such as Anthropic reject those blocks, including on fallback.
fn prompt_content(text: String) -> InputContent {
    if text.is_empty() {
        InputContent::default()
    } else {
        InputContent::text(text)
    }
}

pub(crate) enum Session {
    Acp(Box<Client>),
    Pebble(Box<NativeSession>),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum AgentError {
    #[error("agent cancelled")]
    Cancelled,
    #[error("{message}")]
    Failed { class: String, message: String },
    /// A typed model error, kept whole so the stage reports its class and
    /// the prompt step's own plan can read it.
    #[error("{0}")]
    Model(ModelFailure),
}
impl AgentError {
    pub(crate) fn failed(class: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Failed {
            class:   class.into(),
            message: message.into(),
        }
    }
}
impl From<AcpError> for AgentError {
    /// A turn that fails after the agent started asks for a retry. Fabro's
    /// ACP backend turns every such failure (the process exits before the
    /// protocol completes, a protocol error, a rejected request, a stop
    /// reason other than `end_turn` or `refusal`) into a handler error
    /// (`handler/llm/acp.rs::acp_error_to_workflow`), and its engine retries
    /// a handler error while attempts remain (`handler/mod.rs::should_retry`
    /// is `is_retryable`, true for the handler stage). The same failures
    /// carry the `retry_requested` class here, so `max_retries` and
    /// `retry_policy` apply to them; the message keeps what went wrong.
    fn from(error: AcpError) -> Self {
        match error {
            AcpError::Cancelled => Self::Cancelled,
            AcpError::StopReason(reason) => Self::failed(
                RETRY_REQUESTED_CLASS,
                format!("the agent stopped with `{reason}`"),
            ),
            other => Self::failed(RETRY_REQUESTED_CLASS, other.to_string()),
        }
    }
}

/// Start the ACP agent `command` names in the stage's scope. Its
/// environment is the workflow's secrets and the command's own `env`,
/// references resolved; nothing else of the run's secrets, not even a
/// product's API key.
pub(crate) async fn spawn_acp(command: &AgentCommand, ctx: &StepCtx) -> Result<Client, AgentError> {
    let spec = command
        .spec(ctx.secrets.as_ref())
        .map_err(|e| AgentError::failed(SECRET_UNAVAILABLE_CLASS.as_str(), e))?;
    let stage = Stage {
        node:    ctx.node.clone(),
        firing:  ctx.firing,
        attempt: ctx.attempt,
        scope:   ctx.scope,
        masker:  ctx.secrets.masker(),
    };
    Client::spawn(ctx.env.as_ref(), spec, ctx.logs.clone(), stage)
        .await
        .map_err(|e| AgentError::failed("spawn_failed", e.to_string()))
}

/// Open a tool-free ACP session (a prompt node's) in the stage's workspace,
/// with no MCP servers, on the model and effort `selection` asks for; a
/// session that does not open, or cannot take a value the node named
/// itself, stops the agent.
pub(crate) async fn open_acp(
    mut client: Client,
    ctx: &StepCtx,
    selection: &Selection,
) -> Result<Session, AgentError> {
    if let Err(error) = client.open_session(ctx.env.workspace_path()).await {
        client.terminate(ctx.env.grace()).await;
        return Err(error.into());
    }
    select(client, ctx, selection).await
}

/// Put the open session on the stage's model and effort, before its first
/// prompt. A value the node named itself that the agent cannot take fails
/// the stage here, naming the node and what the agent offers; that is the
/// workflow's to fix, so it asks for no retry.
async fn select(
    mut client: Client,
    ctx: &StepCtx,
    selection: &Selection,
) -> Result<Session, AgentError> {
    match client.select(selection).await {
        Ok(_) => Ok(Session::Acp(Box::new(client))),
        Err(error) => {
            client.terminate(ctx.env.grace()).await;
            Err(match error {
                SelectError::Unavailable(unavailable) => AgentError::failed(
                    UNAVAILABLE_CLASS,
                    format!(
                        "node `{}` sets `{}=\"{}\"`, but {unavailable}",
                        ctx.node,
                        unavailable.setting.name(),
                        unavailable.requested
                    ),
                ),
                SelectError::Acp(error) => error.into(),
            })
        }
    }
}

/// Open an agent node's ACP session in the stage's workspace, offering the
/// run's configured MCP servers and the host's (`crate::host_mcp`) once
/// `initialize` says which transports the agent takes, and report what was
/// offered and dropped, then put the session on the model and effort
/// `selection` asks for. A session that does not open stops the agent.
async fn open_acp_agent(
    mut client: Client,
    mcps: &[McpServer],
    ctx: &StepCtx,
    selection: &Selection,
) -> Result<Session, AgentError> {
    // What the session was to be offered, kept so a `session/new` that fails
    // (an agent that cannot start a stdio server, say) still reports it.
    let mut attempted = None;
    let opened = async {
        let support = client.initialize().await?;
        let assembled = match host_mcp::for_acp_node(mcps, ctx, support).await {
            Ok(assembled) => assembled,
            Err(failure) => return Ok(Err(failure)),
        };
        attempted = Some(host_mcp::expected_report(&assembled, support));
        let mut report = client
            .new_session(ctx.env.workspace_path(), assembled.servers)
            .await?;
        let mut dropped = assembled.withheld;
        dropped.append(&mut report.dropped);
        report.dropped = dropped;
        Ok::<_, AcpError>(Ok(report))
    }
    .await;
    match opened {
        Ok(Ok(report)) => {
            host_mcp::report(ctx, &report).await;
            select(client, ctx, selection).await
        }
        Ok(Err(failure)) => {
            client.terminate(ctx.env.grace()).await;
            Err(AgentError::failed(failure.class.as_str(), failure.message))
        }
        Err(error) => {
            if let Some(report) = attempted {
                host_mcp::report(ctx, &report).await;
            }
            client.terminate(ctx.env.grace()).await;
            Err(error.into())
        }
    }
}

impl Session {
    /// Open the node's session. `resume` says where a native conversation
    /// comes from (a plan's route, or a retained export with the plan it
    /// carries); an ACP node ignores it (ACP never reuses threads and runs
    /// no fallback, and the caller has said so).
    pub(crate) async fn open(
        config: &AgentConfig,
        ctx: &mut StepCtx,
        resume: Resume,
    ) -> Result<Self, AgentError> {
        match config.backend {
            AgentBackend::Api => NativeSession::open(config, ctx, resume)
                .await
                .map(|session| Self::Pebble(Box::new(session))),
            AgentBackend::Acp => {
                if permissions::effective(config.permissions, ctx) != crate::AgentPermissions::Full
                {
                    return Err(AgentError::failed(
                        "unsupported_permissions",
                        "backend=acp cannot enforce restricted agent permissions; use backend=api",
                    ));
                }
                let command = config
                    .command()
                    .map_err(|e| AgentError::failed("acp_unconfigured", e))?;
                let mut client = spawn_acp(&command, ctx).await?;
                // The hook service is asked at the two boundaries ACP has (a
                // permission request, a reported tool call finishing),
                // whoever serves it. The service also says which tool hooks
                // are configured, so the node can say what each one sees.
                if let Some(handle) = ctx.capability::<HookServiceHandle>() {
                    let service = &handle.0;
                    let mut post = service.configured_hooks(HookPoint::AfterToolUse);
                    post.extend(service.configured_hooks(HookPoint::AfterToolFailure));
                    let binding = ToolHookBinding::new(
                        service.clone(),
                        step_view(
                            ctx,
                            "agent",
                            &config.label,
                            &config.kv,
                            permissions::effective(config.permissions, ctx),
                        ),
                        ctx.node.clone(),
                        ctx.firing,
                        ctx.attempt,
                    );
                    let hooks = AcpHooks::new(
                        binding,
                        service.configured_hooks(HookPoint::BeforeToolUse),
                        post,
                    );
                    client.with_hooks(Arc::new(hooks)).await;
                }
                open_acp_agent(client, &config.mcps, ctx, &config.selection()).await
            }
        }
    }
    /// One prompt turn. `deadline` is the node's `timeout`, which an ACP
    /// agent consumes itself (`TimeoutPolicy::HandlerManaged`, as Fabro hands
    /// its `timeout_ms` to the ACP turn): a turn that outlives it is
    /// terminated and asks for a retry (class `retry_requested`), as Fabro's
    /// timed-out turn is a retryable handler error. A native Pebble session
    /// ignores it; the driver's interview-aware timer owns that deadline.
    pub(crate) async fn prompt(
        &mut self,
        prompt: Prompt,
        control: &mut mpsc::Receiver<Control>,
        grace: Duration,
        deadline: Option<Duration>,
    ) -> Result<String, AgentError> {
        match self {
            Self::Acp(client) => {
                let text = prompt.assembled();
                let turn = client.prompt(&text, control, grace);
                let result = match deadline {
                    Some(deadline) => timeout(deadline, turn).await.ok(),
                    None => Some(turn.await),
                };
                let Some(result) = result else {
                    client.terminate(grace).await;
                    return Err(AgentError::failed(
                        RETRY_REQUESTED_CLASS,
                        format!(
                            "the agent turn timed out after {}ms",
                            deadline
                                .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
                        ),
                    ));
                };
                result.map(|turn| turn.text).map_err(Into::into)
            }
            Self::Pebble(session) => session.prompt(prompt.into_coding_input(), control).await,
        }
    }
    /// The native session's fallback plan at the route it reached, after
    /// any failover Pebble ran. An ACP session has no plan.
    pub(crate) fn plan(&self) -> Option<Plan> {
        match self {
            Self::Acp(_) => None,
            Self::Pebble(session) => Some(session.plan()),
        }
    }
    pub(crate) async fn shutdown(
        &mut self,
        reason: ShutdownReason,
        grace: Duration,
    ) -> Result<(), AgentError> {
        match self {
            Self::Acp(client) => {
                client.terminate(grace).await;
                Ok(())
            }
            Self::Pebble(session) => session.shutdown(reason).await,
        }
    }
    /// The native conversation, warm, for the next node on its thread. An
    /// ACP session has none.
    pub(crate) fn export(&self) -> Option<CodingAgentExport> {
        match self {
            Self::Acp(_) => None,
            Self::Pebble(session) => Some(session.export()),
        }
    }
    /// ACP does not report tracked native writes. An empty list is absence,
    /// not a claim that a stage made no filesystem changes.
    pub(crate) fn take_files_touched(&mut self) -> Vec<String> {
        match self {
            Self::Acp(_) => Vec::new(),
            Self::Pebble(session) => session.take_files_touched(),
        }
    }

    /// The model and effort an ACP session runs on, as its agent reports
    /// them; a native session's are its plan's.
    pub(crate) fn acp_effective(&self) -> Option<Effective> {
        match self {
            Self::Acp(client) => Some(client.effective()),
            Self::Pebble(_) => None,
        }
    }

    /// The usage an ACP session's turns reported; a native session reports
    /// its own through its metrics.
    pub(crate) fn acp_usage(&self) -> Option<Usage> {
        match self {
            Self::Acp(client) => Some(client.usage()),
            Self::Pebble(_) => None,
        }
    }

    pub(crate) fn metrics(&self, turns: u64) -> BTreeMap<SmolStr, Value> {
        match self {
            Self::Acp(client) => client.metrics(turns),
            Self::Pebble(session) => session.metrics(),
        }
    }
}
