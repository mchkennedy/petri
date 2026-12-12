//! The MCP servers an ACP session is offered, in ACP's own shape.
//!
//! ACP hands MCP servers to the agent in `session/new` (`mcpServers`): the
//! agent connects to them itself, from wherever it runs. A `stdio` server is
//! a command the agent spawns in its own environment (the scope: a host
//! directory or a container), an `http` or `sse` server an address the
//! agent reaches over that environment's network. Every agent must accept
//! `stdio`; `http` and `sse` only when its `initialize` response advertises
//! them (`agentCapabilities.mcpCapabilities`), so [`McpSupport::accepts`]
//! drops the others before the session opens, with a reason the stage puts
//! on its stderr and its [`MCP_EVENT`].
//!
//! The values a server carries (an `env` value, a header) may be secrets:
//! they reach the agent's stdin and nothing else. A server's `Debug` names
//! it and its transport only, and the event carries names and reasons,
//! never values.

use std::fmt;

use ir::Value;
use serde_json::json;

/// The `kind` of the `StepEvent::Custom` payload an ACP agent node records
/// once its session opens: `{ kind, node, firing, attempt, offered:
/// [{ name, transport }], dropped: [{ name, transport, reason }] }`, names
/// and reasons only.
pub const MCP_EVENT: &str = "attractor.acp.mcp";

/// One MCP server as ACP's `session/new` names it, its values resolved.
#[derive(Clone, PartialEq, Eq)]
pub enum AcpMcpServer {
    /// A command the agent spawns and speaks to over stdio.
    Stdio {
        name:    String,
        command: String,
        args:    Vec<String>,
        env:     Vec<(String, String)>,
    },
    /// A streamable HTTP endpoint the agent connects to.
    Http {
        name:    String,
        url:     String,
        headers: Vec<(String, String)>,
    },
    /// An SSE endpoint the agent connects to.
    Sse {
        name:    String,
        url:     String,
        headers: Vec<(String, String)>,
    },
}

impl AcpMcpServer {
    /// The server's name: the `<server>` an agent usually puts in its tool
    /// names.
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } | Self::Sse { name, .. } => name,
        }
    }

    /// The transport's name in events and messages.
    #[must_use]
    pub fn transport(&self) -> &'static str {
        match self {
            Self::Stdio { .. } => "stdio",
            Self::Http { .. } => "http",
            Self::Sse { .. } => "sse",
        }
    }

    /// The server as ACP 1's `McpServer`: a stdio server untagged, the
    /// others tagged by `type`; `env` and `headers` as `{ name, value }`
    /// lists.
    pub(crate) fn to_wire(&self) -> Value {
        let pairs = |pairs: &[(String, String)]| {
            pairs
                .iter()
                .map(|(name, value)| json!({ "name": name, "value": value }))
                .collect::<Vec<_>>()
        };
        match self {
            Self::Stdio {
                name,
                command,
                args,
                env,
            } => json!({ "name": name, "command": command, "args": args, "env": pairs(env) }),
            Self::Http { name, url, headers } => {
                json!({ "type": "http", "name": name, "url": url, "headers": pairs(headers) })
            }
            Self::Sse { name, url, headers } => {
                json!({ "type": "sse", "name": name, "url": url, "headers": pairs(headers) })
            }
        }
    }
}

/// Names and transports only: a server's values may be secrets.
impl fmt::Debug for AcpMcpServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AcpMcpServer")
            .field("name", &self.name())
            .field("transport", &self.transport())
            .finish_non_exhaustive()
    }
}

/// The MCP transports beyond stdio an agent advertised at `initialize`
/// (`agentCapabilities.mcpCapabilities`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct McpSupport {
    pub http: bool,
    pub sse:  bool,
}

impl McpSupport {
    /// Read the agent's `initialize` result.
    pub(crate) fn from_initialize(result: &Value) -> Self {
        let flag = |pointer: &str| {
            result
                .pointer(pointer)
                .and_then(Value::as_bool)
                .unwrap_or(false)
        };
        Self {
            http: flag("/agentCapabilities/mcpCapabilities/http"),
            sse:  flag("/agentCapabilities/mcpCapabilities/sse"),
        }
    }

    /// Why the agent cannot take `server`, or `None` when it can: stdio
    /// always, http and sse only as advertised.
    #[must_use]
    pub fn refuses(&self, server: &AcpMcpServer) -> Option<String> {
        let (supported, transport) = match server {
            AcpMcpServer::Stdio { .. } => return None,
            AcpMcpServer::Http { .. } => (self.http, "http"),
            AcpMcpServer::Sse { .. } => (self.sse, "sse"),
        };
        (!supported).then(|| format!("the agent does not advertise {transport} MCP support"))
    }
}

/// A server the session did not offer, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpDrop {
    pub name:      String,
    pub transport: String,
    pub reason:    String,
}

impl McpDrop {
    pub fn new(
        name: impl Into<String>,
        transport: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            name:      name.into(),
            transport: transport.into(),
            reason:    reason.into(),
        }
    }
}

/// What `session/new` offered and what it left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpReport {
    /// `(name, transport)` of every server the agent was offered.
    pub offered: Vec<(String, String)>,
    pub dropped: Vec<McpDrop>,
}

impl McpReport {
    /// Whether there is anything to say.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.offered.is_empty() && self.dropped.is_empty()
    }

    /// The report as the [`MCP_EVENT`] fields.
    #[must_use]
    pub fn to_value(&self) -> Value {
        json!({
            "offered": self
                .offered
                .iter()
                .map(|(name, transport)| json!({ "name": name, "transport": transport }))
                .collect::<Vec<_>>(),
            "dropped": self
                .dropped
                .iter()
                .map(|drop| json!({
                    "name": drop.name,
                    "transport": drop.transport,
                    "reason": drop.reason,
                }))
                .collect::<Vec<_>>(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(name: &str) -> AcpMcpServer {
        AcpMcpServer::Http {
            name:    name.into(),
            url:     "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer secret-token".into())],
        }
    }

    #[test]
    fn servers_take_acps_wire_shape_and_debug_hides_values() {
        let stdio = AcpMcpServer::Stdio {
            name:    "fs".into(),
            command: "mcp-fs".into(),
            args:    vec!["--root".into()],
            env:     vec![("TOKEN".into(), "t".into())],
        };
        assert_eq!(
            stdio.to_wire(),
            json!({ "name": "fs", "command": "mcp-fs", "args": ["--root"], "env": [{ "name": "TOKEN", "value": "t" }] })
        );
        assert_eq!(
            http("fabro").to_wire(),
            json!({ "type": "http", "name": "fabro", "url": "http://127.0.0.1:1/mcp", "headers": [{ "name": "Authorization", "value": "Bearer secret-token" }] })
        );
        let debug = format!("{:?}", http("fabro"));
        assert!(!debug.contains("secret-token"), "{debug}");
        assert!(debug.contains("fabro"), "{debug}");
    }

    #[test]
    fn stdio_is_always_accepted_and_http_only_as_advertised() {
        let none = McpSupport::from_initialize(&json!({ "agentCapabilities": {} }));
        assert_eq!(none, McpSupport::default());
        assert!(
            none.refuses(&AcpMcpServer::Stdio {
                name:    "s".into(),
                command: "c".into(),
                args:    vec![],
                env:     vec![],
            })
            .is_none()
        );
        assert_eq!(
            none.refuses(&http("h")).as_deref(),
            Some("the agent does not advertise http MCP support")
        );
        let both = McpSupport::from_initialize(&json!({
            "agentCapabilities": { "mcpCapabilities": { "http": true, "sse": true } }
        }));
        assert!(both.refuses(&http("h")).is_none());
    }
}
