//! MCP servers on the ACP backend: the run's `[run.agent.mcps]` and an
//! embedding application's own servers, offered to an ACP agent node's
//! session.
//!
//! An ACP agent owns its tools, so Petri cannot register a host's tools on
//! it the way [`crate::host_tools`] does on a native session; what ACP does
//! offer is `session/new`'s `mcpServers`, servers the agent connects to
//! itself. A host that embeds Petri (Fabro, offering its run tools) registers
//! a [`HostMcpServers`] capability. Each ACP agent node, after `initialize`,
//! asks it for the node's servers with a [`HostMcpContext`]: the stage's
//! Petri-defined identity, the MCP transports the agent advertised, and the
//! scope's execution environment (where the agent runs, so the host can
//! tell how a process there reaches it, `ExecEnv::host_address`, or probe
//! for a program). The host answers with a [`HostMcpOffer`]: the servers, the
//! values in them that are sensitive (registered with the run's masker
//! before the session opens, so an agent that prints one is masked in every
//! log), and notices the stage puts on its stderr (why a server was not
//! offered, say).
//!
//! The run's configured servers are mapped onto ACP's shape here
//! ([`configured`]): a `stdio` entry is a command the agent spawns in its
//! own environment (on the native backend Petri's host spawns it, so a
//! command that exists only on the host does not exist for an agent in a
//! container), an `http` entry an address the agent reaches (`protocol =
//! "sse"` makes it an SSE server). A `sandbox` entry needs Petri to launch
//! the server and route to its port, which ACP has no way to express: it is
//! dropped with that reason. `{"$secret": NAME}` values resolve through the
//! run's secrets, which registers them with the masker; an entry whose
//! secret the run cannot supply is dropped with the reason, as the native
//! backend skips it.
//!
//! A host server whose name is already taken (by a configured server, or an
//! earlier host server) is withheld with the reason: an agent addresses its
//! servers by name, so the configured one keeps it.
//!
//! The client then drops what the agent cannot take (an http or sse server
//! the agent did not advertise), and the node records [`MCP_EVENT`]: names,
//! transports and reasons, never a value. Every drop is also a stderr line,
//! once per server.
//!
//! Prompt nodes and ACP hooks get no servers: a prompt node is tool-free,
//! and a hook's agent runs outside a stage, with no run secrets and no
//! capabilities (the native backend gives agent hooks neither MCP servers
//! nor host tools either). The standalone runner registers no
//! `HostMcpServers`, so `petri run` offers the configured servers alone. As
//! with [`crate::host_tools`], a run that registered the capability on a
//! driver without the coordinator's [`ExecutionIdentity`] fails its ACP
//! agent nodes with `capability_unavailable`.

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use execution::{ExecutionId, ExecutionIdentity, InvocationId, RunKey};
use executor::{ExecEnv, SecretProvider};
use frontend_attractor::mcps::{McpHttpProtocol, McpServer, McpTransport, McpValue};
use ir::{Attempt, FiringId, LogStream, StepEvent};
use serde_json::json;
use smol_str::SmolStr;
use steps::{StepCtx, StepFailure};

use crate::acp::{AcpMcpServer, MCP_EVENT, McpDrop, McpReport, McpSupport};

/// The stage an ACP agent's host servers serve, as Petri names it, with
/// what the host needs to decide what to offer.
#[derive(Clone)]
#[non_exhaustive]
pub struct HostMcpContext {
    pub run:        RunKey,
    pub invocation: InvocationId,
    pub execution:  ExecutionId,
    /// The node's instance name.
    pub node:       SmolStr,
    pub firing:     FiringId,
    pub attempt:    Attempt,
    /// The MCP transports beyond stdio the agent advertised.
    pub support:    McpSupport,
    /// The scope's execution environment, where the agent runs.
    pub env:        Arc<dyn ExecEnv>,
}

impl fmt::Debug for HostMcpContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostMcpContext")
            .field("run", &self.run)
            .field("invocation", &self.invocation)
            .field("execution", &self.execution)
            .field("node", &self.node)
            .field("firing", &self.firing)
            .field("attempt", &self.attempt)
            .field("support", &self.support)
            .finish_non_exhaustive()
    }
}

/// What a host offers one ACP session.
#[derive(Clone, Debug, Default)]
pub struct HostMcpOffer {
    /// The servers, in order. The client still drops an http or sse server
    /// the agent did not advertise.
    pub servers:   Vec<AcpMcpServer>,
    /// The values in the servers that must never be written down (a token
    /// in a header or an env value): registered with the run's masker
    /// before the session opens.
    pub sensitive: Vec<String>,
    /// Servers the host decided not to offer, and why, reported with the
    /// client's own drops.
    pub withheld:  Vec<McpDrop>,
}

/// What builds one host's offer for a stage.
pub type HostMcpBuilder =
    Arc<dyn Fn(HostMcpContext) -> Pin<Box<dyn Future<Output = HostMcpOffer> + Send>> + Send + Sync>;

/// Host capability: the MCP servers an embedding application offers every
/// ACP agent node, as async builders called once per session with the
/// stage's [`HostMcpContext`]. Register it with `Runtime::capability`;
/// absent, a session is offered the configured servers alone.
#[derive(Clone, Default)]
pub struct HostMcpServers {
    builders: Vec<HostMcpBuilder>,
}

impl HostMcpServers {
    /// No servers yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a builder. Builders run in the order they were added.
    #[must_use]
    pub fn with<F, Fut>(mut self, builder: F) -> Self
    where
        F: Fn(HostMcpContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = HostMcpOffer> + Send + 'static,
    {
        self.builders
            .push(Arc::new(move |context| Box::pin(builder(context))));
        self
    }

    /// Whether no builder was added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.builders.is_empty()
    }

    /// Every builder's offer for `context`, in builder order.
    pub async fn build(&self, context: &HostMcpContext) -> HostMcpOffer {
        let mut offer = HostMcpOffer::default();
        for builder in &self.builders {
            let one = builder(context.clone()).await;
            offer.servers.extend(one.servers);
            offer.sensitive.extend(one.sensitive);
            offer.withheld.extend(one.withheld);
        }
        offer
    }
}

/// The servers an ACP agent node offers its agent, and those it left out
/// before the session: the configured ones, then the host's.
pub(crate) struct Assembled {
    pub(crate) servers:  Vec<AcpMcpServer>,
    pub(crate) withheld: Vec<McpDrop>,
}

/// The node's servers: `config` mapped onto ACP's shape, then the host's
/// offer for the stage. The host's sensitive values are registered with the
/// run's masker here.
pub(crate) async fn for_acp_node(
    config: &[McpServer],
    ctx: &StepCtx,
    support: McpSupport,
) -> Result<Assembled, StepFailure> {
    let mut assembled = configured(config, ctx.secrets.as_ref());
    let Some(host) = ctx.capability::<HostMcpServers>() else {
        return Ok(assembled);
    };
    let identity = ctx.require_capability::<ExecutionIdentity>()?;
    let context = HostMcpContext {
        run: identity.run.clone(),
        invocation: identity.invocation,
        execution: identity.execution,
        node: ctx.node.clone(),
        firing: ctx.firing,
        attempt: ctx.attempt,
        support,
        env: ctx.env.clone(),
    };
    let offer = host.build(&context).await;
    let masker = ctx.secrets.masker();
    for value in &offer.sensitive {
        masker.register(value);
    }
    assembled.withheld.extend(offer.withheld);
    for server in offer.servers {
        assembled.push_host(server);
    }
    Ok(assembled)
}

impl Assembled {
    /// Add a host server, unless a server of that name is already offered:
    /// an agent takes one server per name, and the run's configured one
    /// (the operator's choice) keeps it. The host's is withheld with the
    /// reason.
    fn push_host(&mut self, server: AcpMcpServer) {
        if self
            .servers
            .iter()
            .any(|offered| offered.name() == server.name())
        {
            let reason = format!(
                "another MCP server is already named `{}`; a `[run.agent.mcps]` entry keeps \
                 its name, so rename that entry to offer both",
                server.name()
            );
            self.withheld
                .push(McpDrop::new(server.name(), server.transport(), reason));
        } else {
            self.servers.push(server);
        }
    }
}

/// The run's configured servers in ACP's shape, their secrets resolved, in
/// configuration order; a `sandbox` server, an empty command or an
/// unavailable secret drops the entry with the reason.
pub(crate) fn configured(servers: &[McpServer], secrets: &dyn SecretProvider) -> Assembled {
    let mut assembled = Assembled {
        servers:  Vec::with_capacity(servers.len()),
        withheld: Vec::new(),
    };
    for server in servers {
        let kind = server.transport.kind();
        match acp_server(server, secrets) {
            Ok(acp) => assembled.servers.push(acp),
            Err(reason) => assembled
                .withheld
                .push(McpDrop::new(&server.name, kind, reason)),
        }
    }
    assembled
}

fn acp_server(server: &McpServer, secrets: &dyn SecretProvider) -> Result<AcpMcpServer, String> {
    let name = server.name.clone();
    match &server.transport {
        McpTransport::Stdio { command, env } => {
            let Some((program, args)) = command.split_first() else {
                return Err("the stdio entry has no command".into());
            };
            Ok(AcpMcpServer::Stdio {
                name,
                command: program.clone(),
                args: args.to_vec(),
                env: resolve(env, secrets, "env")?,
            })
        }
        McpTransport::Http {
            protocol,
            url,
            headers,
        } => {
            let headers = resolve(headers, secrets, "headers")?;
            let url = url.clone();
            Ok(match protocol {
                McpHttpProtocol::StreamableHttp => AcpMcpServer::Http { name, url, headers },
                McpHttpProtocol::Sse => AcpMcpServer::Sse { name, url, headers },
            })
        }
        McpTransport::Sandbox { .. } => Err(
            "a `sandbox` server is launched and routed by Petri, which an ACP agent cannot be \
             offered; use a `stdio` entry the agent spawns, or an `http` one it can reach"
                .into(),
        ),
    }
}

fn resolve(
    values: &BTreeMap<String, McpValue>,
    secrets: &dyn SecretProvider,
    field: &str,
) -> Result<Vec<(String, String)>, String> {
    values
        .iter()
        .map(|(key, value)| {
            let text = match value {
                McpValue::Literal(text) => text.clone(),
                McpValue::Secret { name } => secrets
                    .resolve(name)
                    .map_err(|error| {
                        format!("secret `{name}` for `{field}.{key}` is unavailable: {error}")
                    })?
                    .expose()
                    .to_string(),
            };
            Ok((key.clone(), text))
        })
        .collect()
}

/// The report `session/new` gives for `assembled` on an agent that takes
/// `support`: what the client would offer and drop, with what was withheld
/// before. The stage reports it when `session/new` fails, so what the
/// session was offered is not lost with it.
pub(crate) fn expected_report(assembled: &Assembled, support: McpSupport) -> McpReport {
    let mut report = McpReport {
        offered: Vec::new(),
        dropped: assembled.withheld.clone(),
    };
    for server in &assembled.servers {
        if let Some(reason) = support.refuses(server) {
            report
                .dropped
                .push(McpDrop::new(server.name(), server.transport(), reason));
        } else {
            report
                .offered
                .push((server.name().to_owned(), server.transport().to_owned()));
        }
    }
    report
}

/// Put the session's MCP report on the stage: a stderr line per dropped
/// server, and the [`MCP_EVENT`] when anything was offered or dropped.
pub(crate) async fn report(ctx: &StepCtx, report: &McpReport) {
    if report.is_empty() {
        return;
    }
    let masker = ctx.secrets.masker();
    for drop in &report.dropped {
        let _ = ctx
            .logs
            .send(StepEvent::Log {
                stream: LogStream::Stderr,
                line:   masker.mask(&format!(
                    "MCP server `{}` ({}) not offered to the ACP agent: {}",
                    drop.name, drop.transport, drop.reason
                )),
            })
            .await;
    }
    let mut event = json!({
        "kind": MCP_EVENT,
        "node": ctx.node,
        "firing": ctx.firing,
        "attempt": ctx.attempt,
    });
    if let (Some(event), serde_json::Value::Object(fields)) =
        (event.as_object_mut(), report.to_value())
    {
        event.extend(fields);
    }
    let _ = ctx
        .logs
        .send(StepEvent::Custom(masker.mask_value(&event)))
        .await;
}

#[cfg(test)]
mod tests {
    use executor::MapSecrets;

    use super::*;

    fn server(name: &str, transport: McpTransport) -> McpServer {
        McpServer {
            name: name.into(),
            transport,
            startup_timeout_ms: 1,
            tool_timeout_ms: 1,
            source: String::new(),
        }
    }

    #[test]
    fn configured_servers_take_acps_shape_and_drop_what_acp_cannot_carry() {
        let secrets = MapSecrets::from_pairs(&[("TOKEN", "token-value-123")]);
        let servers = [
            server("fs", McpTransport::Stdio {
                command: vec!["mcp-fs".into(), "--root".into(), ".".into()],
                env:     BTreeMap::from([("KEY".into(), McpValue::Secret {
                    name: "TOKEN".into(),
                })]),
            }),
            server("docs", McpTransport::Http {
                protocol: McpHttpProtocol::Sse,
                url:      "https://docs.example/mcp".into(),
                headers:  BTreeMap::new(),
            }),
            server("box", McpTransport::Sandbox {
                protocol: McpHttpProtocol::StreamableHttp,
                command:  vec!["serve".into()],
                port:     9000,
                env:      BTreeMap::new(),
            }),
            server("gone", McpTransport::Http {
                protocol: McpHttpProtocol::StreamableHttp,
                url:      "https://gone.example/mcp".into(),
                headers:  BTreeMap::from([("Authorization".into(), McpValue::Secret {
                    name: "MISSING".into(),
                })]),
            }),
        ];
        let assembled = configured(&servers, &secrets);
        assert_eq!(assembled.servers, vec![
            AcpMcpServer::Stdio {
                name:    "fs".into(),
                command: "mcp-fs".into(),
                args:    vec!["--root".into(), ".".into()],
                env:     vec![("KEY".into(), "token-value-123".into())],
            },
            AcpMcpServer::Sse {
                name:    "docs".into(),
                url:     "https://docs.example/mcp".into(),
                headers: vec![],
            },
        ]);
        let dropped: Vec<_> = assembled
            .withheld
            .iter()
            .map(|drop| (drop.name.as_str(), drop.transport.as_str()))
            .collect();
        assert_eq!(dropped, vec![("box", "sandbox"), ("gone", "http")]);
        assert!(assembled.withheld[1].reason.contains("MISSING"));
        assert_eq!(
            secrets.masker().mask("token-value-123"),
            "***",
            "a resolved secret is masked"
        );
    }

    #[test]
    fn a_host_server_whose_name_is_taken_is_withheld() {
        let secrets = MapSecrets::from_pairs(&[]);
        let mut assembled = configured(
            &[server("fabro", McpTransport::Stdio {
                command: vec!["own-fabro".into()],
                env:     BTreeMap::new(),
            })],
            &secrets,
        );
        let host = |name: &str| AcpMcpServer::Http {
            name:    name.into(),
            url:     "http://127.0.0.1:1/mcp".into(),
            headers: vec![],
        };
        assembled.push_host(host("fabro"));
        assembled.push_host(host("other"));
        assembled.push_host(host("other"));
        let offered: Vec<_> = assembled
            .servers
            .iter()
            .map(|server| (server.name(), server.transport()))
            .collect();
        assert_eq!(offered, vec![("fabro", "stdio"), ("other", "http")]);
        let withheld: Vec<_> = assembled
            .withheld
            .iter()
            .map(|drop| (drop.name.as_str(), drop.transport.as_str()))
            .collect();
        assert_eq!(withheld, vec![("fabro", "http"), ("other", "http")]);
        assert!(assembled.withheld[0].reason.contains("[run.agent.mcps]"));
    }
}
