//! An `acp` table (`[run.agent.acp]`, a hook's `acp`) and the host's ACP
//! agent catalog, a Petri extension.
//!
//! The table names its agent one way: `command` (a command line), `config`
//! (a stdio server table with a `command`), or `id`, a reference to the
//! catalog the host binds as the [`ACP_AGENT_CATALOG_VAR`] variable
//! (`Fabro::with_acp_agent_catalog_toml`). Beside the agent it may carry the
//! agent's defaults, `model` and `reasoning_effort`: what a stage on this
//! agent runs on when it names neither itself.
//!
//! The catalog is a TOML document with one `[agents.<id>]` table per agent:
//! `command` or `config`, and optionally `model` and `reasoning_effort`. A
//! reference takes the entry's agent, and the entry's defaults under the
//! ones written beside `id`. The standalone runner binds no catalog and
//! refuses a reference; a bound catalog without the id is
//! `fabro.acp_agents.reference`.

use frontend::{CompileInputs, Diagnostics, Span};
use serde_json::{Value, json};

/// The `CompileInputs` variable a host sets to the text of its ACP agent
/// catalog, when it has one: a TOML document of `[agents.<id>]` tables,
/// each with `command` or `config` and optionally `model` and
/// `reasoning_effort`. An `acp` table's `id = "<id>"` then resolves to that
/// agent. Without the variable, a reference is
/// `unsupported.workflow_toml.run.agent.acp.reference`.
pub const ACP_AGENT_CATALOG_VAR: &str = "fabro.acp_agent_catalog_toml";

/// The file name the catalog's own diagnostics carry.
const CATALOG_SOURCE: &str = "acp-agent-catalog";

/// The `unsupported.*` feature of a reference with no catalog bound.
pub(crate) const UNSUPPORTED_REFERENCE: &str = "workflow_toml.run.agent.acp.reference";

/// How an `acp` table names its agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AgentRef {
    /// A step's `acp` value: `{"command": "line"}` or `{"config": {...}}`.
    Inline(Value),
    /// `id = "<catalog id>"`.
    Catalog(String),
}

/// One `acp` table as written: the agent, when the table names one, and the
/// defaults beside it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct AgentTable {
    pub agent:            Option<AgentRef>,
    pub model:            Option<String>,
    pub reasoning_effort: Option<String>,
}

/// An agent with its references resolved: a step's `acp` value and the
/// agent's defaults.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ResolvedAgent {
    pub acp:              Option<Value>,
    pub model:            Option<String>,
    pub reasoning_effort: Option<String>,
}

impl ResolvedAgent {
    /// The agent as a hook's `acp` value: the step's value with the
    /// defaults beside the agent, for the hook executor to select.
    pub(crate) fn hook_value(&self) -> Option<Value> {
        let mut acp = self.acp.clone()?;
        if let Some(object) = acp.as_object_mut() {
            for (key, value) in [
                ("model", &self.model),
                ("reasoning_effort", &self.reasoning_effort),
            ] {
                if let Some(value) = value {
                    object.insert(key.to_owned(), json!(value));
                }
            }
        }
        Some(acp)
    }
}

impl AgentTable {
    /// Read an `acp` table. A table may name no agent (`agent` is `None`):
    /// whether that is allowed is the caller's to say.
    pub(crate) fn read(table: &toml::Table) -> Result<Self, String> {
        if let Some(key) = table.keys().find(|key| {
            !matches!(
                key.as_str(),
                "command" | "config" | "id" | "model" | "reasoning_effort"
            )
        }) {
            return Err(format!(
                "takes `command`, `config` or `id`, with `model` and `reasoning_effort`, not \
                 `{key}`"
            ));
        }
        let text = |key: &str| match table.get(key) {
            None => Ok(None),
            Some(toml::Value::String(value)) if !value.trim().is_empty() => {
                Ok(Some(value.trim().to_owned()))
            }
            Some(_) => Err(format!("`{key}` must be a non-empty string")),
        };
        let agent = match (text("id")?, table.get("command"), table.get("config")) {
            (Some(_), Some(_), _) => return Err("sets both `id` and `command`".into()),
            (Some(_), _, Some(_)) => return Err("sets both `id` and `config`".into()),
            (Some(id), None, None) => Some(AgentRef::Catalog(id)),
            (None, None, None) => None,
            (None, command, config) => Some(AgentRef::Inline(inline(command, config)?)),
        };
        Ok(Self {
            agent,
            model: text("model")?,
            reasoning_effort: text("reasoning_effort")?,
        })
    }

    /// Resolve the table's reference against `catalog`. `owner` names the
    /// table in diagnostics (`` `[run.agent.acp]` in `workflow.toml` ``).
    /// A reference that does not resolve is reported and leaves no agent.
    pub(crate) fn resolve(
        self,
        owner: &str,
        span: &Span,
        catalog: Option<&AcpAgentCatalog>,
        diags: &mut Diagnostics,
    ) -> ResolvedAgent {
        let mut resolved = ResolvedAgent {
            acp:              None,
            model:            self.model,
            reasoning_effort: self.reasoning_effort,
        };
        match self.agent {
            None => {}
            Some(AgentRef::Inline(acp)) => resolved.acp = Some(acp),
            Some(AgentRef::Catalog(id)) => {
                let Some(catalog) = catalog else {
                    diags.unsupported(
                        UNSUPPORTED_REFERENCE,
                        span.clone(),
                        format!(
                            "{owner} references the host's ACP agent catalog entry `{id}`; the \
                             standalone runner has no agent catalog"
                        ),
                        "name the agent inline with `command = \"...\"` or a `config` table",
                    );
                    return resolved;
                };
                let Some(entry) = catalog.get(&id) else {
                    let mut known = catalog.ids();
                    known.sort_unstable();
                    let known = if known.is_empty() {
                        "the catalog is empty".to_owned()
                    } else {
                        format!(
                            "it has {}",
                            known
                                .iter()
                                .map(|id| format!("`{id}`"))
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    };
                    diags.error(
                        "fabro.acp_agents.reference",
                        span.clone(),
                        format!(
                            "{owner} references the ACP agent catalog entry `{id}`, which the \
                             host's catalog does not have ({known})"
                        ),
                    );
                    return resolved;
                };
                match catalog_entry(entry) {
                    Ok(entry) => {
                        // The agent carries the id it came from, so the
                        // host's check at start knows which agent it is
                        // asked about.
                        resolved.acp = entry.acp.map(|mut acp| {
                            if let Value::Object(map) = &mut acp {
                                map.insert("catalog_id".into(), Value::String(id.clone()));
                            }
                            acp
                        });
                        resolved.model = resolved.model.or(entry.model);
                        resolved.reasoning_effort =
                            resolved.reasoning_effort.or(entry.reasoning_effort);
                    }
                    Err(problem) => diags.error(
                        "fabro.acp_agents.catalog",
                        Span::file(CATALOG_SOURCE),
                        format!("ACP agent catalog entry `{id}` {problem}"),
                    ),
                }
            }
        }
        resolved
    }
}

/// A catalog entry: an inline agent (`command` or `config`) with its
/// defaults. The host owns the catalog, so keys beyond those are the host's
/// and are ignored; an entry cannot reference another.
fn catalog_entry(entry: &toml::Table) -> Result<ResolvedAgent, String> {
    if entry.contains_key("id") {
        return Err("is itself a reference; a catalog entry names its agent inline".into());
    }
    let mut known = toml::Table::new();
    for key in ["command", "config", "model", "reasoning_effort"] {
        if let Some(value) = entry.get(key) {
            known.insert(key.to_owned(), value.clone());
        }
    }
    let table = AgentTable::read(&known)?;
    match table.agent {
        Some(AgentRef::Inline(acp)) => Ok(ResolvedAgent {
            acp:              Some(acp),
            model:            table.model,
            reasoning_effort: table.reasoning_effort,
        }),
        _ => Err("must set `command` (a string) or `config` (a table)".into()),
    }
}

/// An inline agent as a step's `acp` value: `command = "line"` is
/// `{"command": "line"}`, `config = {...}` is `{"config": {...}}`, one of
/// the two. The command line must split; the config needs a non-empty
/// `command` (the step checks the rest of the stdio shape when it starts
/// the agent).
fn inline(command: Option<&toml::Value>, config: Option<&toml::Value>) -> Result<Value, String> {
    match (command, config) {
        (Some(toml::Value::String(line)), None) => match shlex::split(line.trim()) {
            Some(words) if !words.is_empty() => Ok(json!({ "command": line })),
            _ => Err("`command` must be a non-empty command line with balanced quotes".into()),
        },
        (None, Some(config @ toml::Value::Table(inner))) => {
            let named = inner
                .get("command")
                .and_then(toml::Value::as_str)
                .is_some_and(|command| !command.trim().is_empty());
            if !named {
                return Err("`config` needs a non-empty `command`".into());
            }
            let json = serde_json::to_value(config).map_err(|e| e.to_string())?;
            Ok(json!({ "config": json }))
        }
        (Some(_), Some(_)) => Err("sets both `command` and `config`".into()),
        _ => Err("must set `command` (a string) or `config` (a table)".into()),
    }
}

/// The host's ACP agent catalog, parsed from [`ACP_AGENT_CATALOG_VAR`].
#[derive(Debug, Default)]
pub struct AcpAgentCatalog {
    agents: toml::Table,
}

impl AcpAgentCatalog {
    /// Parse the catalog text. A text that is not TOML, an `agents` that is
    /// not a table, or an entry that is not a table is
    /// `fabro.acp_agents.catalog`; the catalog then holds the entries that
    /// are tables, so a reference to a bad one is reported against the
    /// catalog. An entry's own fields are checked when it is referenced.
    pub fn parse(text: &str, diags: &mut Diagnostics) -> Self {
        let span = Span::file(CATALOG_SOURCE);
        let mut document: toml::Table = match text.parse() {
            Ok(document) => document,
            Err(error) => {
                diags.error(
                    "fabro.acp_agents.catalog",
                    span,
                    format!("the host's ACP agent catalog is not valid TOML: {error}"),
                );
                return Self::default();
            }
        };
        let entries = match document.remove("agents") {
            None => toml::Table::new(),
            Some(toml::Value::Table(entries)) => entries,
            Some(_) => {
                diags.error(
                    "fabro.acp_agents.catalog",
                    span,
                    "`agents` in the host's ACP agent catalog must be a table of \
                     `[agents.<id>]` tables",
                );
                return Self::default();
            }
        };
        let (agents, others): (toml::Table, toml::Table) =
            entries.into_iter().partition(|(_, entry)| entry.is_table());
        for id in others.keys() {
            diags.error(
                "fabro.acp_agents.catalog",
                span.clone(),
                format!("ACP agent catalog entry `{id}` must be a table of agent fields"),
            );
        }
        Self { agents }
    }

    /// The catalog the host bound, when it bound one.
    pub(crate) fn bound(inputs: &CompileInputs, diags: &mut Diagnostics) -> Option<Self> {
        match inputs.vars.get(ACP_AGENT_CATALOG_VAR) {
            Some(Value::String(text)) => Some(Self::parse(text, diags)),
            _ => None,
        }
    }

    fn get(&self, id: &str) -> Option<&toml::Table> {
        self.agents.get(id).and_then(toml::Value::as_table)
    }

    fn ids(&self) -> Vec<&str> {
        self.agents.keys().map(String::as_str).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        text.parse().expect("toml")
    }

    fn codes(diags: &Diagnostics) -> Vec<String> {
        diags.iter().map(|d| d.code.to_string()).collect()
    }

    #[test]
    fn a_table_names_its_agent_one_way_with_defaults_beside_it() {
        let read = |text: &str| AgentTable::read(&table(text));
        assert_eq!(
            read("command = \"agent --acp\"\nmodel = \"opus\"\nreasoning_effort = \"high\""),
            Ok(AgentTable {
                agent:            Some(AgentRef::Inline(json!({ "command": "agent --acp" }))),
                model:            Some("opus".into()),
                reasoning_effort: Some("high".into()),
            })
        );
        assert_eq!(
            read("id = \"claude\""),
            Ok(AgentTable {
                agent: Some(AgentRef::Catalog("claude".into())),
                ..AgentTable::default()
            })
        );
        assert_eq!(
            read("model = \"opus\""),
            Ok(AgentTable {
                model: Some("opus".into()),
                ..AgentTable::default()
            })
        );
        for (text, problem) in [
            (
                "id = \"claude\"\ncommand = \"agent\"",
                "sets both `id` and `command`",
            ),
            (
                "id = \"claude\"\nconfig = { command = \"agent\" }",
                "sets both `id` and `config`",
            ),
            (
                "command = \"agent\"\nconfig = { command = \"agent\" }",
                "sets both `command` and `config`",
            ),
            ("id = 3", "`id` must be a non-empty string"),
            (
                "command = \"agent\"\nmodel = \"\"",
                "`model` must be a non-empty string",
            ),
            (
                "command = \"agent\"\nprovider = \"anthropic\"",
                "takes `command`, `config` or `id`, with `model` and `reasoning_effort`, not \
                 `provider`",
            ),
        ] {
            assert_eq!(read(text), Err(problem.to_owned()), "{text}");
        }
    }

    #[test]
    fn a_reference_takes_the_entry_with_the_tables_own_defaults_over_it() {
        let mut diags = Diagnostics::new();
        let catalog = AcpAgentCatalog::parse(
            "[agents.claude]\ncommand = \"claude-agent-acp\"\nmodel = \"opus\"\nreasoning_effort \
             = \"high\"\nname = \"Claude Code\"\n\n[agents.agy]\nconfig = { command = \"agy\", \
             args = [\"acp\"], env = { K = \"v\" } }\n\n[agents.loop]\nid = \"claude\"\n",
            &mut diags,
        );
        assert!(diags.iter().next().is_none(), "the catalog parses");
        let span = Span::file("workflow.toml");
        let resolve = |text: &str, catalog: Option<&AcpAgentCatalog>| {
            let mut diags = Diagnostics::new();
            let resolved = AgentTable::read(&table(text)).expect("reads").resolve(
                "`[run.agent.acp]` in `workflow.toml`",
                &span,
                catalog,
                &mut diags,
            );
            (resolved, codes(&diags))
        };
        // The entry's agent and defaults; a host key (`name`) is ignored.
        assert_eq!(
            resolve("id = \"claude\"", Some(&catalog)),
            (
                ResolvedAgent {
                    acp:              Some(
                        json!({ "command": "claude-agent-acp", "catalog_id": "claude" })
                    ),
                    model:            Some("opus".into()),
                    reasoning_effort: Some("high".into()),
                },
                vec![]
            )
        );
        // A default beside `id` overrides the entry's, each on its own.
        assert_eq!(
            resolve("id = \"claude\"\nmodel = \"sonnet\"", Some(&catalog)),
            (
                ResolvedAgent {
                    acp:              Some(
                        json!({ "command": "claude-agent-acp", "catalog_id": "claude" })
                    ),
                    model:            Some("sonnet".into()),
                    reasoning_effort: Some("high".into()),
                },
                vec![]
            )
        );
        assert_eq!(
            resolve("id = \"agy\"", Some(&catalog)).0.acp,
            Some(
                json!({ "config": { "command": "agy", "args": ["acp"], "env": { "K": "v" } }, "catalog_id": "agy" })
            )
        );
        // An id the catalog lacks, an entry that is a reference, and a
        // reference with no catalog at all.
        let (missing, missing_codes) = resolve("id = \"gemini\"", Some(&catalog));
        assert_eq!(missing.acp, None);
        assert_eq!(missing_codes, ["fabro.acp_agents.reference"]);
        assert_eq!(resolve("id = \"loop\"", Some(&catalog)).1, [
            "fabro.acp_agents.catalog"
        ]);
        assert_eq!(resolve("id = \"claude\"", None).1, [format!(
            "unsupported.{UNSUPPORTED_REFERENCE}"
        )]);
    }

    #[test]
    fn a_catalog_that_does_not_parse_is_reported_once() {
        for text in ["agents = 3", "not toml [", "[agents]\nbad = \"x\""] {
            let mut diags = Diagnostics::new();
            AcpAgentCatalog::parse(text, &mut diags);
            assert_eq!(codes(&diags), ["fabro.acp_agents.catalog"], "{text}");
        }
    }
}
