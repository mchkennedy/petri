//! MCP servers on the ACP backend, against Petri's scripted agent
//! (`tests/testdata/scripted_acp_agent.py`): an agent node's `session/new`
//! carries the run's configured servers and the host's
//! (`attractor_steps::host_mcp::HostMcpServers`), stdio always and http or
//! sse only when the agent's `initialize` advertised them; what was offered
//! and dropped is the `attractor.acp.mcp` event, names only, and a drop is a
//! stderr line; the host's sensitive values are masked in every log; a
//! prompt node is offered nothing.
//!
//! The runs go through the coordinator (`execution::host`), which registers
//! the `ExecutionIdentity` the host's context is built from.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use attractor_steps::acp::{AcpMcpServer, MCP_EVENT, McpDrop};
use attractor_steps::host_mcp::{HostMcpContext, HostMcpOffer, HostMcpServers};
use attractor_steps::register;
use execution::RunKey;
use execution::host::{self, HostRun};
use frontend_attractor::load;
use runtime::driver::ExecutionReport;
use runtime::engine::Event;
use runtime::executor::{MapSecrets, Retention};
use runtime::frontend::{CompileInputs, NoFiles};
use runtime::ir::{ExprOrValue, Graph, RunStatus, StepEvent, Value};
use runtime::{RunOptions, Runtime};
use serde_json::json;
use testkit::{RunDir, log_lines, output_of};

/// The token the host's server carries in its header.
const HOST_TOKEN: &str = "host-bearer-token-0123456789";

fn scripted_agent(dir: &RunDir) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata/scripted_acp_agent.py");
    let script =
        fs::read_to_string(&source).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
    let path = dir.path().join("scripted_acp_agent.py");
    fs::write(&path, script).expect("write the scripted agent");
    path
}

fn lower(text: &str) -> Graph {
    let lowered = load("test.fabro", text, &NoFiles, &CompileInputs::new());
    let diagnostics: Vec<String> = lowered
        .diagnostics
        .iter()
        .map(ToString::to_string)
        .collect();
    lowered
        .graph
        .unwrap_or_else(|| panic!("lowers: {diagnostics:?}"))
}

/// One node `body` on the ACP backend running the scripted agent, with
/// `env` on every scope.
fn graph(agent: &Path, body: &str, env: &[(&str, &str)]) -> Graph {
    let mut graph = lower(&format!(
        r#"digraph T {{
        graph [goal="Greet", backend="acp", acp.command="python3 {}"]
        start [shape=Mdiamond]
        exit [shape=Msquare]
        {body}
    }}"#,
        agent.display()
    ));
    for scope in &mut graph.body.scopes {
        for (key, value) in env {
            scope
                .env
                .insert((*key).into(), ExprOrValue::Value(json!(value)));
        }
    }
    graph
}

fn node_config<'a>(graph: &'a mut Graph, name: &str) -> &'a mut Value {
    &mut graph
        .body
        .nodes
        .iter_mut()
        .find(|n| n.name == name)
        .unwrap_or_else(|| panic!("node `{name}`"))
        .step
        .config
}

/// The run's configured servers, as the Fabro frontend lowers
/// `[run.agent.mcps]`: a stdio one with a secret in its env, an http one
/// with a secret header.
fn configured_mcps() -> Value {
    json!([
        {
            "name": "fs",
            "transport": {
                "type": "stdio",
                "command": ["mcp-fs", "--root", "."],
                "env": { "FS_KEY": { "$secret": "FS_KEY" } },
            },
        },
        {
            "name": "docs",
            "transport": {
                "type": "http",
                "url": "https://docs.example/mcp",
                "headers": { "Authorization": { "$secret": "DOCS_TOKEN" } },
            },
        },
    ])
}

fn secrets() -> MapSecrets {
    MapSecrets::from_pairs(&[
        ("FS_KEY", "fs-secret-value-123"),
        ("DOCS_TOKEN", "docs-secret-value-456"),
    ])
}

/// The contexts the host was asked with.
#[derive(Default)]
struct Asked(Mutex<Vec<HostMcpContext>>);

impl Asked {
    fn contexts(&self) -> Vec<HostMcpContext> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// A host offering one http server with a bearer token, and withholding a
/// stdio one with a reason.
fn host(asked: Arc<Asked>) -> HostMcpServers {
    HostMcpServers::new().with(move |context: HostMcpContext| {
        let asked = asked.clone();
        async move {
            asked
                .0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(context);
            HostMcpOffer {
                servers:   vec![AcpMcpServer::Http {
                    name:    "host".into(),
                    url:     "http://127.0.0.1:9/mcp".into(),
                    headers: vec![("Authorization".into(), format!("Bearer {HOST_TOKEN}"))],
                }],
                sensitive: vec![HOST_TOKEN.into()],
                withheld:  vec![McpDrop::new(
                    "host-stdio",
                    "stdio",
                    "no host binary in the environment",
                )],
            }
        }
    })
}

fn runtime(dir: &RunDir, secrets: MapSecrets, host: Option<HostMcpServers>) -> Runtime {
    let mut options = RunOptions::new(dir.path());
    options.grace = Duration::from_secs(2);
    options.retention = Retention::Never;
    options.echo = false;
    options.run_key = Some(RunKey::new("acp-mcp-run"));
    let mut rt = register(Runtime::standard().secrets(secrets));
    if let Some(host) = host {
        rt = rt.capability(host);
    }
    rt.options(options)
}

async fn run_hosted(rt: &Runtime, graph: Graph) -> ExecutionReport {
    host::run_configured(rt, HostRun::new(graph), |_, _| {})
        .await
        .expect("the run completes")
}

fn mcp_events(report: &ExecutionReport) -> Vec<Value> {
    report
        .state
        .log
        .events()
        .filter_map(|event| match event {
            Event::StepProgressRecorded {
                ev: StepEvent::Custom(value),
                ..
            } if value["kind"] == MCP_EVENT => Some(value.clone()),
            _ => None,
        })
        .collect()
}

fn session_new(path: &Path) -> Value {
    serde_json::from_str(&fs::read_to_string(path).expect("the agent recorded session/new"))
        .expect("json")
}

/// The configured servers reach `session/new` in ACP's shape, their secrets
/// resolved; an agent that advertises no http MCP is offered the stdio one
/// alone, and the http one is reported dropped by name on the event and on
/// stderr. Advertising http, the agent is offered both.
#[tokio::test]
async fn configured_servers_arrive_in_session_new_and_http_only_when_advertised() {
    for advertised in [false, true] {
        let dir = RunDir::new("acp-mcp-configured");
        let agent = scripted_agent(&dir);
        let params = dir.path().join("session_new.json");
        let capabilities = if advertised { r#"{"http": true}"# } else { "" };
        let mut graph = graph(&agent, r#"a [prompt="Hi"] start -> a -> exit"#, &[
            ("ACP_MODE", "replies"),
            ("ACP_SESSION_NEW_PARAMS", params.to_str().expect("utf-8")),
            ("ACP_MCP_CAPABILITIES", capabilities),
            ("ACP_ECHO_SESSION_NEW", "1"),
        ]);
        node_config(&mut graph, "a")["mcps"] = configured_mcps();
        let report = run_hosted(&runtime(&dir, secrets(), None), graph).await;
        assert_eq!(
            report.status,
            RunStatus::Success,
            "{:?}",
            report.state.errors()
        );

        let offered = session_new(&params)["mcpServers"].clone();
        let fs_server = json!({
            "name": "fs",
            "command": "mcp-fs",
            "args": ["--root", "."],
            "env": [{ "name": "FS_KEY", "value": "fs-secret-value-123" }],
        });
        let docs_server = json!({
            "type": "http",
            "name": "docs",
            "url": "https://docs.example/mcp",
            "headers": [{ "name": "Authorization", "value": "docs-secret-value-456" }],
        });
        let events = mcp_events(&report);
        assert_eq!(events.len(), 1, "{events:?}");
        let event = &events[0];
        assert_eq!(event["node"], "a");
        assert_eq!(event["attempt"], 1);
        let lines = log_lines(&report);
        if advertised {
            assert_eq!(offered, json!([fs_server, docs_server]));
            assert_eq!(
                event["offered"],
                json!([
                    { "name": "fs", "transport": "stdio" },
                    { "name": "docs", "transport": "http" },
                ])
            );
            assert_eq!(event["dropped"], json!([]));
        } else {
            assert_eq!(offered, json!([fs_server]));
            assert_eq!(
                event["offered"],
                json!([{ "name": "fs", "transport": "stdio" }])
            );
            assert_eq!(
                event["dropped"],
                json!([{
                    "name": "docs",
                    "transport": "http",
                    "reason": "the agent does not advertise http MCP support",
                }])
            );
            assert!(
                lines.iter().any(|line| line
                    == "MCP server `docs` (http) not offered to the ACP agent: the agent does \
                        not advertise http MCP support"),
                "{lines:?}"
            );
        }
        let text = format!("{lines:?} {events:?}");
        assert!(
            !text.contains("secret-value"),
            "the agent's echo of session/new is masked: {text}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("FS_KEY") && line.contains("***")),
            "the echo reached the log, masked: {lines:?}"
        );
    }
}

/// The host's servers follow the configured ones; the host is asked once
/// per session with the stage's identity and what the agent advertised; its
/// withheld servers are reported with the client's own drops; and its
/// sensitive values are masked wherever the agent prints them.
#[tokio::test]
async fn host_servers_reach_the_agent_with_their_values_masked() {
    let dir = RunDir::new("acp-mcp-host");
    let agent = scripted_agent(&dir);
    let params = dir.path().join("session_new.json");
    let mut graph = graph(&agent, r#"a [prompt="Hi"] start -> a -> exit"#, &[
        ("ACP_MODE", "replies"),
        ("ACP_SESSION_NEW_PARAMS", params.to_str().expect("utf-8")),
        ("ACP_MCP_CAPABILITIES", r#"{"http": true, "sse": false}"#),
        ("ACP_ECHO_SESSION_NEW", "1"),
    ]);
    node_config(&mut graph, "a")["mcps"] = configured_mcps();
    let asked = Arc::new(Asked::default());
    let rt = runtime(&dir, secrets(), Some(host(asked.clone())));
    let report = run_hosted(&rt, graph).await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );

    let names: Vec<Value> = session_new(&params)["mcpServers"]
        .as_array()
        .expect("servers")
        .iter()
        .map(|server| server["name"].clone())
        .collect();
    assert_eq!(names, vec![json!("fs"), json!("docs"), json!("host")]);
    let host_server = &session_new(&params)["mcpServers"][2];
    assert_eq!(
        host_server["headers"],
        json!([{ "name": "Authorization", "value": format!("Bearer {HOST_TOKEN}") }]),
        "the agent itself gets the token"
    );

    let contexts = asked.contexts();
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].run, RunKey::new("acp-mcp-run"));
    assert_eq!(contexts[0].node, "a");
    assert!(contexts[0].support.http);
    assert!(!contexts[0].support.sse);

    let events = mcp_events(&report);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0]["offered"][2],
        json!({ "name": "host", "transport": "http" })
    );
    assert_eq!(
        events[0]["dropped"],
        json!([{
            "name": "host-stdio",
            "transport": "stdio",
            "reason": "no host binary in the environment",
        }])
    );

    let lines = log_lines(&report);
    let text = format!("{lines:?} {events:?}");
    assert!(
        !text.contains(HOST_TOKEN),
        "the host's token is never in a log or event: {text}"
    );
    assert!(
        lines.iter().any(|line| line.contains("Bearer ***")),
        "the agent's echo of the header reached the log, masked: {lines:?}"
    );
}

/// A prompt node is tool-free: even with configured servers and a host
/// capability, its session is offered no MCP server and the host is never
/// asked.
#[tokio::test]
async fn a_prompt_node_is_offered_no_servers() {
    let dir = RunDir::new("acp-mcp-prompt");
    let agent = scripted_agent(&dir);
    let params = dir.path().join("session_new.json");
    let graph = graph(
        &agent,
        r#"p [shape=tab, prompt="Summarize."] start -> p -> exit"#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_REPLIES", r#"["A summary."]"#),
            ("ACP_SESSION_NEW_PARAMS", params.to_str().expect("utf-8")),
            ("ACP_MCP_CAPABILITIES", r#"{"http": true}"#),
        ],
    );
    let asked = Arc::new(Asked::default());
    let rt = runtime(&dir, secrets(), Some(host(asked.clone())));
    let report = run_hosted(&rt, graph).await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    assert_eq!(output_of(&report, "p")["text"], json!("A summary."));
    assert_eq!(session_new(&params)["mcpServers"], json!([]));
    assert!(asked.contexts().is_empty(), "the host is not asked");
    assert!(mcp_events(&report).is_empty());
}

/// A `session/new` that fails still reports what the session was to be
/// offered and what was left out, so the stage shows why its agent did not
/// start with them.
#[tokio::test]
async fn a_failed_session_new_still_reports_its_servers() {
    let dir = RunDir::new("acp-mcp-failed");
    let agent = scripted_agent(&dir);
    // `auth` without the agent's key: `session/new` is refused.
    let mut graph = graph(
        &agent,
        r#"a [prompt="Hi", on_failure="exit"] start -> a -> exit"#,
        &[("ACP_MODE", "auth")],
    );
    node_config(&mut graph, "a")["mcps"] = configured_mcps();
    let report = run_hosted(&runtime(&dir, secrets(), None), graph).await;
    assert_eq!(report.status, RunStatus::Failed);
    let events = mcp_events(&report);
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(
        events[0]["offered"],
        json!([{ "name": "fs", "transport": "stdio" }])
    );
    assert_eq!(events[0]["dropped"][0]["name"], "docs");
    let lines = log_lines(&report);
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with("MCP server `docs` (http) not offered")),
        "{lines:?}"
    );
}

/// A run that registered host servers on a driver without the
/// coordinator's identity fails the ACP agent node routably rather than run
/// without the servers the host asked for.
#[tokio::test]
async fn a_bare_driver_with_host_servers_fails_the_node_routably() {
    let dir = RunDir::new("acp-mcp-bare");
    let agent = scripted_agent(&dir);
    let graph = graph(
        &agent,
        r#"a [prompt="Hi", on_failure="exit"] start -> a -> exit"#,
        &[("ACP_MODE", "replies")],
    );
    let rt = runtime(&dir, secrets(), Some(host(Arc::new(Asked::default()))));
    let report = rt.run(graph).await.expect("replay is byte-identical");
    assert_eq!(report.status, RunStatus::Failed);
    assert_eq!(
        output_of(&report, "a")["failure_class"],
        json!("capability_unavailable")
    );
}
