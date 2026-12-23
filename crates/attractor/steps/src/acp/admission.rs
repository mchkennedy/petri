//! The host's check before an ACP agent starts.
//!
//! A host may install an [`AcpAdmissionHandle`] capability. Before an agent
//! or prompt stage starts its ACP agent, the step asks it once per attempt:
//! [`AcpDecision::Start`] starts the agent with the extra environment the
//! host gives (applied last, over the agent's own; the secret part is
//! registered with the run's secrets first, so it is masked like a resolved
//! `$secret`), and
//! [`AcpDecision::UseApi`] runs the stage on the API agent instead, on the
//! fallback route the lowering wrote beside the node's agent. With no
//! capability installed the agent starts as it always has.
//!
//! Each decision is reported as a progress event, so a projection can show
//! which account a stage ran as, or why it ran on the API, from the event
//! alone: [`ACCOUNT_EVENT`] and [`FALLBACK_EVENT`].

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use executor::SecretProvider;
use ir::Value;
use serde::{Deserialize, Serialize};
use serde_json::json;
use steps::StepCtx;

use super::{AgentCommand, EnvValue};

/// The `kind` of the progress event a stage emits when the host lets its
/// ACP agent start: `{ kind, node, firing, attempt, agent, account }`.
/// `account` is the login whose credentials the agent runs on, or null for
/// an agent that claims none.
pub const ACCOUNT_EVENT: &str = "attractor.acp.account";

/// The `kind` of the progress event a stage emits when the host refuses its
/// ACP agent and the stage runs on the API agent instead:
/// `{ kind, node, firing, attempt, agent, reason, model }`.
pub const FALLBACK_EVENT: &str = "agent.backend.fallback";

/// The key of a node's `acp` value naming the host's catalog entry the
/// agent came from. An agent written inline has none.
pub const CATALOG_ID_KEY: &str = "catalog_id";

/// What the host is asked about.
#[derive(Debug)]
pub struct AcpStart<'a> {
    /// The stage that wants to start the agent.
    pub node:     &'a str,
    /// The host catalog entry the agent came from, when it came from one.
    pub agent_id: Option<&'a str>,
    /// How the agent would be started.
    pub command:  &'a AgentCommand,
    /// Whether the stage's workspace is on the host's own filesystem (a
    /// host run) rather than in a sandbox.
    pub host:     bool,
}

/// The host's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AcpDecision {
    /// Start the agent, with `env` and `secret_env` set over its own
    /// environment. `secret_env` holds credentials: each value is masked in
    /// everything the run records. `account` names whose credentials the
    /// agent runs on.
    Start {
        env:        BTreeMap<String, String>,
        secret_env: BTreeMap<String, String>,
        account:    Option<String>,
    },
    /// Run the stage on the API agent instead, saying why.
    UseApi { reason: String },
}

/// The host's check.
pub trait AcpAdmission: Send + Sync {
    fn admit(&self, request: &AcpStart<'_>) -> AcpDecision;
}

/// The capability a host installs to be asked.
#[derive(Clone)]
pub struct AcpAdmissionHandle(pub Arc<dyn AcpAdmission>);

/// The API route an ACP stage falls back to: what an API node naming no
/// model would get from the launch and the run settings.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FallbackRoute {
    #[serde(default)]
    pub model:            Option<String>,
    #[serde(default)]
    pub provider:         Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub fallbacks:        BTreeMap<String, Vec<String>>,
}

/// The environment the host admitted an agent with. Its `Debug` names the
/// variables and never their values, so a config that is logged does not
/// carry a credential.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct AdmittedEnv(pub BTreeMap<String, String>);

impl fmt::Debug for AdmittedEnv {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.0.keys()).finish()
    }
}

/// The catalog id a node's `acp` value carries.
#[must_use]
pub fn catalog_id(acp: Option<&Value>) -> Option<&str> {
    acp?.get(CATALOG_ID_KEY)?.as_str()
}

/// Ask the host about starting `command` for the stage. `None` when no
/// check is installed.
pub(crate) fn ask(
    ctx: &StepCtx,
    acp: Option<&Value>,
    command: &AgentCommand,
) -> Option<AcpDecision> {
    let handle = ctx.capability::<AcpAdmissionHandle>()?;
    Some(handle.0.admit(&AcpStart {
        node: &ctx.node,
        agent_id: catalog_id(acp),
        command,
        host: ctx.env.shares_host_filesystem(),
    }))
}

/// The environment an admitted agent gets: `env` with `secret_env` over it,
/// each secret value registered with `secrets` (under
/// `acp-admitted:<NAME>`, so it shadows no name of the run's own) so the
/// run masks it.
pub(crate) fn admitted_env(
    secrets: &dyn SecretProvider,
    env: BTreeMap<String, String>,
    secret_env: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut admitted = env;
    for (name, value) in secret_env {
        let _ = secrets.register(&format!("acp-admitted:{name}"), &value);
        admitted.insert(name, value);
    }
    admitted
}

/// The command with the host's environment applied last, over the agent's
/// own, so the agent's `env` cannot undo it.
#[must_use]
pub(crate) fn with_admitted_env(
    mut command: AgentCommand,
    admitted: &BTreeMap<String, String>,
) -> AgentCommand {
    for (name, value) in admitted {
        command
            .env
            .insert(name.clone(), EnvValue::Literal(value.clone()));
    }
    command
}

/// Report that the stage's agent starts on `account`.
pub(crate) async fn report_account(ctx: &StepCtx, agent: Option<&str>, account: Option<&str>) {
    let _ = ctx
        .logs
        .send(ir::StepEvent::Custom(json!({
            "kind": ACCOUNT_EVENT,
            "node": ctx.node,
            "firing": ctx.firing,
            "attempt": ctx.attempt,
            "agent": agent,
            "account": account,
        })))
        .await;
}

/// Report that the stage runs on the API agent instead of `agent`.
pub(crate) async fn report_fallback(
    ctx: &StepCtx,
    agent: Option<&str>,
    reason: &str,
    model: Option<&str>,
) {
    let _ = ctx
        .logs
        .send(ir::StepEvent::Custom(json!({
            "kind": FALLBACK_EVENT,
            "node": ctx.node,
            "firing": ctx.firing,
            "attempt": ctx.attempt,
            "agent": agent,
            "reason": reason,
            "model": model,
        })))
        .await;
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn the_catalog_id_is_read_from_the_acp_value() {
        let acp = json!({ "command": "agent", "catalog_id": "claude" });
        assert_eq!(catalog_id(Some(&acp)), Some("claude"));
        assert_eq!(catalog_id(Some(&json!({ "command": "agent" }))), None);
        assert_eq!(catalog_id(None), None);
    }

    #[test]
    fn the_admitted_env_is_applied_over_the_agents_own() {
        let mut command = AgentCommand::from_command_line("agent --acp").expect("splits");
        command
            .env
            .insert("HOME".into(), EnvValue::Literal("/agent-home".into()));
        let admitted = BTreeMap::from([
            ("HOME".to_string(), "/empty".to_string()),
            ("TOKEN".to_string(), "t".to_string()),
        ]);
        let command = with_admitted_env(command, &admitted);
        assert_eq!(command.env["HOME"], EnvValue::Literal("/empty".into()));
        assert_eq!(command.env["TOKEN"], EnvValue::Literal("t".into()));
    }
}
