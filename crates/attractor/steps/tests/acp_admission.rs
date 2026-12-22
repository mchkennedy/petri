//! The host's check before an ACP agent starts
//! (`attractor_steps::acp::admission`): a host that admits the agent gives it
//! extra environment and names the account it runs on; a host that refuses it
//! sends the stage to the API agent on the route the lowering wrote beside the
//! node's agent; with no route the stage fails routably. Each decision is
//! reported as a progress event.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use attractor_steps::acp::admission::{
    ACCOUNT_EVENT, AcpAdmission, AcpAdmissionHandle, AcpDecision, AcpStart, FALLBACK_EVENT,
};
use attractor_steps::pebble::PebbleClient;
use attractor_steps::register;
use execution::host::{self, HostRun};
use ir::{ExprOrValue, Graph, RunStatus, Value};
use pebble_coding_agent::test_support::{
    ScriptedCall, ScriptedCompletion, ScriptedProvider, client_from, text_response,
};
use runtime::driver::{EventObserver, ExecutionReport};
use runtime::engine::{EngineState, Event, EventRecord};
use runtime::executor::Retention;
use runtime::frontend::{CompileInputs, NoFiles};
use runtime::ir::StepEvent;
use runtime::{RunOptions, Runtime};
use serde_json::json;
use testkit::{RunDir, log_lines, output_of, status_of};

/// Every `StepEvent::Custom` the run emitted, in order.
#[derive(Default)]
struct CustomEvents(Mutex<Vec<Value>>);

impl EventObserver for CustomEvents {
    fn on_record(&self, record: &EventRecord, _recorded_at: u64, _state: &EngineState) {
        if let Event::StepProgressRecorded {
            ev: StepEvent::Custom(value),
            ..
        } = &record.event
        {
            self.0.lock().expect("not poisoned").push(value.clone());
        }
    }
}

/// A host check that always gives `decision`, and remembers what it was
/// asked.
struct Fixed {
    decision: AcpDecision,
    asked:    Mutex<Vec<(String, Option<String>, bool)>>,
}

impl AcpAdmission for Fixed {
    fn admit(&self, request: &AcpStart<'_>) -> AcpDecision {
        self.asked.lock().expect("not poisoned").push((
            request.node.to_owned(),
            request.agent_id.map(str::to_owned),
            request.host,
        ));
        self.decision.clone()
    }
}

fn scripted_agent(dir: &RunDir) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata/scripted_acp_agent.py");
    let script =
        fs::read_to_string(&source).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
    let path = dir.path().join("scripted_acp_agent.py");
    fs::write(&path, script).expect("write the agent");
    path
}

/// A prompt node on the ACP agent, in a graph whose default model is the
/// API route the node falls back to.
fn graph(agent: &Path) -> Graph {
    graph_with(agent, r#"p [shape=tab, prompt="Summarize the interview."]"#)
}

/// `node`, named `p`, in a graph on the ACP agent whose default model is the
/// API route.
fn graph_with(agent: &Path, node: &str) -> Graph {
    let text = format!(
        r#"digraph T {{
        graph [goal="Summarize", default_model="test/model", backend="acp", acp.command="python3 {}"]
        start [shape=Mdiamond]
        exit [shape=Msquare]
        {node}
        start -> p -> exit
    }}"#,
        agent.display()
    );
    let lowered = frontend_attractor::load("test.fabro", &text, &NoFiles, &CompileInputs::new());
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    lowered.graph.expect("valid workflow")
}

fn with_env(mut graph: Graph, pairs: &[(&str, &str)]) -> Graph {
    for scope in &mut graph.body.scopes {
        for (key, value) in pairs {
            scope
                .env
                .insert((*key).into(), ExprOrValue::Value(json!(value)));
        }
    }
    graph
}

/// What a run under a fixed host check left: its report, its custom events,
/// the check, and the model provider.
type Ran = (
    ExecutionReport,
    Vec<Value>,
    Arc<Fixed>,
    Arc<ScriptedProvider>,
);

/// Run `graph` under a host check that always decides `decision`, with a
/// provider that answers the prompt step's calls with `completions`.
async fn run(
    dir: &RunDir,
    graph: Graph,
    decision: AcpDecision,
    completions: Vec<ScriptedCompletion>,
) -> Ran {
    run_on(
        dir,
        graph,
        decision,
        ScriptedProvider::new(Vec::new()).completing(completions),
    )
    .await
}

async fn run_on(
    dir: &RunDir,
    graph: Graph,
    decision: AcpDecision,
    provider: ScriptedProvider,
) -> Ran {
    let (client, provider) = client_from(provider);
    let events = Arc::new(CustomEvents::default());
    let check = Arc::new(Fixed {
        decision,
        asked: Mutex::new(Vec::new()),
    });
    let mut options = RunOptions::new(dir.path());
    options.grace = Duration::from_secs(2);
    options.retention = Retention::Never;
    options.echo = false;
    let rt = register(Runtime::standard())
        .capability(PebbleClient(client))
        .capability(AcpAdmissionHandle(check.clone()))
        .observe(events.clone())
        .options(options);
    let report = host::run_configured(&rt, HostRun::new(graph), |_, _| {})
        .await
        .expect("the run completes");
    let events = events.0.lock().expect("not poisoned").clone();
    (report, events, check, provider)
}

fn events_of<'a>(events: &'a [Value], kind: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["kind"] == kind).collect()
}

#[tokio::test]
async fn an_admitted_agent_starts_with_the_hosts_environment_and_reports_its_account() {
    let dir = RunDir::new("acp-admission-start");
    let agent = scripted_agent(&dir);
    let record = dir.path().join("env.json");
    let graph = with_env(graph(&agent), &[
        ("ACP_MODE", "replies"),
        ("ACP_ENV_RECORD", record.to_str().expect("utf-8")),
        ("ACP_ENV_RECORD_KEYS", "AGENT_KEY"),
        // The agent's own environment loses to the host's.
        ("AGENT_KEY", "from-the-workflow"),
    ]);
    let decision = AcpDecision::Start {
        env:        BTreeMap::new(),
        secret_env: BTreeMap::from([("AGENT_KEY".to_owned(), "from-the-host".to_owned())]),
        account:    Some("alice".to_owned()),
    };
    let (report, events, check, provider) = run(&dir, graph, decision, vec![]).await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let seen: Value =
        serde_json::from_str(&fs::read_to_string(&record).expect("the agent recorded its env"))
            .expect("json");
    assert_eq!(seen, json!({ "AGENT_KEY": "from-the-host" }));
    let lines = log_lines(&report);
    assert!(
        lines.iter().any(|line| line == "AGENT_KEY=***"),
        "the admitted credential the agent printed is masked: {lines:?}"
    );
    assert!(!format!("{lines:?}").contains("from-the-host"));
    assert_eq!(*check.asked.lock().expect("not poisoned"), vec![(
        "p".to_owned(),
        None,
        true
    )]);
    let accounts = events_of(&events, ACCOUNT_EVENT);
    assert_eq!(accounts.len(), 1, "{events:?}");
    assert_eq!(accounts[0]["node"], "p");
    assert_eq!(accounts[0]["agent"], "python3");
    assert_eq!(accounts[0]["account"], "alice");
    assert!(events_of(&events, FALLBACK_EVENT).is_empty());
    assert!(provider.completion_requests().is_empty());
}

#[tokio::test]
async fn a_refused_agent_runs_the_stage_on_the_api_route() {
    let dir = RunDir::new("acp-admission-fallback");
    let agent = scripted_agent(&dir);
    let graph = graph(&agent);
    let decision = AcpDecision::UseApi {
        reason: "missing_user_credentials".to_owned(),
    };
    let (report, events, _, provider) =
        run(&dir, graph, decision, vec![ScriptedCompletion::response(
            text_response("A summary from the API."),
        )])
        .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    assert_eq!(
        output_of(&report, "p")["text"],
        json!("A summary from the API.")
    );
    let requests = provider.completion_requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].model(), "test/model");
    let fallbacks = events_of(&events, FALLBACK_EVENT);
    assert_eq!(fallbacks.len(), 1, "{events:?}");
    assert_eq!(fallbacks[0]["node"], "p");
    assert_eq!(fallbacks[0]["reason"], "missing_user_credentials");
    assert_eq!(fallbacks[0]["model"], "test/model");
    assert!(events_of(&events, ACCOUNT_EVENT).is_empty());
}

#[tokio::test]
async fn a_refused_agent_with_no_api_route_fails_the_stage_routably() {
    let dir = RunDir::new("acp-admission-no-route");
    let agent = scripted_agent(&dir);
    let mut graph = graph(&agent);
    for node in &mut graph.body.nodes {
        if let Some(config) = node.step.config.as_object_mut() {
            config.remove("fallback_route");
        }
    }
    let decision = AcpDecision::UseApi {
        reason: "missing_user_credentials".to_owned(),
    };
    let (report, events, _, provider) = run(&dir, graph, decision, vec![]).await;
    assert_eq!(status_of(&report, "p").as_deref(), Some("failure"));
    let output = output_of(&report, "p");
    assert!(output.to_string().contains("acp_unavailable"), "{output}");
    assert!(events_of(&events, FALLBACK_EVENT).is_empty());
    assert!(provider.completion_requests().is_empty());
}

#[tokio::test]
async fn an_agent_stage_takes_the_same_decisions() {
    let node = r#"p [prompt="Say hello"]"#;

    let dir = RunDir::new("acp-admission-agent-start");
    let agent = scripted_agent(&dir);
    let record = dir.path().join("env.json");
    let graph = with_env(graph_with(&agent, node), &[
        ("ACP_MODE", "replies"),
        ("ACP_ENV_RECORD", record.to_str().expect("utf-8")),
        ("ACP_ENV_RECORD_KEYS", "AGENT_KEY"),
    ]);
    let decision = AcpDecision::Start {
        env:        BTreeMap::from([("AGENT_KEY".to_owned(), "from-the-host".to_owned())]),
        secret_env: BTreeMap::new(),
        account:    None,
    };
    let (report, events, _, _) =
        run_on(&dir, graph, decision, ScriptedProvider::new(Vec::new())).await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let seen: Value =
        serde_json::from_str(&fs::read_to_string(&record).expect("the agent recorded its env"))
            .expect("json");
    assert_eq!(seen, json!({ "AGENT_KEY": "from-the-host" }));
    let accounts = events_of(&events, ACCOUNT_EVENT);
    assert_eq!(accounts.len(), 1, "{events:?}");
    assert_eq!(accounts[0]["account"], Value::Null);

    let dir = RunDir::new("acp-admission-agent-fallback");
    let agent = scripted_agent(&dir);
    let decision = AcpDecision::UseApi {
        reason: "missing_user_credentials".to_owned(),
    };
    let (report, events, _, provider) = run_on(
        &dir,
        graph_with(&agent, node),
        decision,
        ScriptedProvider::new(vec![ScriptedCall::response(text_response(
            "hello from the api",
        ))]),
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    assert_eq!(
        output_of(&report, "p")["text"],
        json!("hello from the api"),
        "{}",
        output_of(&report, "p")
    );
    assert!(!provider.requests().is_empty());
    assert_eq!(events_of(&events, FALLBACK_EVENT).len(), 1, "{events:?}");
}
