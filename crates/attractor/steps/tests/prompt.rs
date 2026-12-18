//! `attractor/prompt` against a scripted `lithos-llm` client: one model call
//! with no tools, the output contract and its repair turns, the result
//! mapping, the prompted fan-in, and the events a host maps onto Fabro's
//! `stage.prompt` and `prompt.completed`; and the same stage on an ACP
//! agent (Petri's scripted agent and Fabro's fake one): a tool-free session,
//! repair turns in the session, timeout and cancellation.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use attractor_steps::acp::{ENVELOPE_KIND as ACP_ENVELOPE, MODEL_EVENT as ACP_MODEL_EVENT};
use attractor_steps::fallback::PLAN_EVENT;
use attractor_steps::pebble::PebbleClient;
use attractor_steps::prompt::{COMPLETED_EVENT, PROMPT_EVENT};
use attractor_steps::register;
use execution::host::{self, HostRun};
use frontend_attractor::kinds::PROMPT_KIND;
use ir::{CancelScopeId, ExprOrValue, Graph, RunStatus, TimeoutPolicy, Value};
use lithos_llm::types::ReasoningEffort;
use pebble_coding_agent::test_support::{
    ScriptedCompletion, ScriptedProvider, client_from, message_text, text_response,
};
use runtime::driver::{EventObserver, ExecutionReport};
use runtime::engine::{EngineState, Event, EventRecord};
use runtime::executor::Retention;
use runtime::frontend::{CompileInputs, NoFiles};
use runtime::ir::StepEvent;
use runtime::{RunOptions, Runtime};
use serde_json::json;
use smol_str::SmolStr;
use testkit::{RunDir, output_of, status_of};
use tokio::time;

fn lower_all(text: &str) -> (Graph, Vec<Graph>) {
    let lowered = frontend_attractor::load("test.fabro", text, &NoFiles, &CompileInputs::new());
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    (lowered.graph.expect("valid workflow"), lowered.children)
}

fn lower(text: &str) -> Graph {
    lower_all(text).0
}

fn dot(body: &str) -> String {
    format!(
        r#"digraph T {{
        graph [default_model="test/model"]
        start [shape=Mdiamond]
        exit [shape=Msquare]
        {body}
    }}"#
    )
}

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

fn runtime(dir: &RunDir, client: lithos_llm::Client, events: Arc<CustomEvents>) -> Runtime {
    let mut options = RunOptions::new(dir.path());
    options.grace = Duration::from_millis(100);
    options.retention = Retention::Never;
    options.echo = false;
    register(Runtime::standard())
        .capability(PebbleClient(client))
        .observe(events)
        .options(options)
}

/// Run one workflow against a provider that answers `completions`, in order,
/// to the prompt step's non-streaming calls.
async fn run(
    label: &str,
    body: &str,
    completions: Vec<ScriptedCompletion>,
) -> (ExecutionReport, Arc<ScriptedProvider>, Vec<Value>) {
    let dir = RunDir::new(label);
    let (client, provider) = client_from(ScriptedProvider::new(Vec::new()).completing(completions));
    let events = Arc::new(CustomEvents::default());
    let rt = runtime(&dir, client, events.clone());
    let (graph, children) = lower_all(&dot(body));
    // The host path: a parallel node's branches run as child invocations.
    let report = host::run_configured(&rt, HostRun::new(graph).with_children(children), |_, _| {})
        .await
        .expect("the run completes");
    let events = events.0.lock().expect("not poisoned").clone();
    (report, provider, events)
}

#[tokio::test]
async fn a_prompt_node_makes_one_tool_free_call_and_writes_the_response() {
    let (report, provider, events) = run(
        "prompt-plain",
        r#"
        p [shape=tab, prompt="Summarize the interview.", model="thinking", provider="test", reasoning_effort="high"]
        start -> p -> exit
    "#,
        vec![ScriptedCompletion::response(text_response("A tidy summary."))],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let graph_node = report
        .state
        .graph()
        .nodes
        .iter()
        .find(|n| n.name == "p")
        .expect("the prompt node");
    assert_eq!(graph_node.step.kind, PROMPT_KIND);
    let requests = provider.completion_requests();
    assert_eq!(
        requests.len(),
        1,
        "one call, no agent loop: {}",
        output_of(&report, "p")
    );
    assert!(
        requests[0].tools().is_empty(),
        "a prompt node offers no tools"
    );
    assert_eq!(requests[0].model(), "test/thinking");
    assert_eq!(requests[0].reasoning_effort(), Some(ReasoningEffort::High));
    let sent = message_text(&requests[0].messages()[0]);
    assert!(sent.contains("Summarize the interview."), "{sent}");
    assert!(
        !sent.contains("final-output contract"),
        "no contract without an output_schema: {sent}"
    );
    let output = output_of(&report, "p");
    assert_eq!(output["text"], json!("A tidy summary."));
    assert_eq!(output["outcome"], json!("succeeded"));
    let kv = report.state.run_context();
    assert_eq!(kv.get("response.p"), Some(&json!("A tidy summary.")));
    assert_eq!(kv.get("last_response"), Some(&json!("A tidy summary.")));
    assert_eq!(kv.get("last_stage"), Some(&json!("p")));
    // The plan is the one fallback fact a prompt node reports; a prompt
    // node runs no Pebble session, so nothing else describes its route.
    let kinds: Vec<&str> = events.iter().filter_map(|e| e["kind"].as_str()).collect();
    assert_eq!(kinds, [PLAN_EVENT, PROMPT_EVENT, COMPLETED_EVENT]);
    let events: Vec<serde_json::Value> = events
        .into_iter()
        .filter(|e| {
            !e["kind"]
                .as_str()
                .is_some_and(|k| k.starts_with("attractor.fallback."))
        })
        .collect();
    assert!(
        events[0]["prompt"]
            .as_str()
            .is_some_and(|p| p.contains("Summarize the interview.")),
        "{}",
        events[0]
    );
    assert_eq!(events[1]["outcome"], json!("succeeded"));
    assert_eq!(events[1]["calls"], json!(1));
    assert_eq!(events[1]["response"], json!("A tidy summary."));
    assert!(events[1]["usage"]["tokens"]["input"].as_u64().is_some());
    let metrics = &report
        .state
        .history()
        .iter()
        .find(|r| r.name == "p")
        .expect("record")
        .outcome
        .metrics
        .custom;
    assert_eq!(metrics["prompt.calls"], json!(1));
}

#[tokio::test]
async fn a_routing_contract_is_repaired_then_routes_and_exhaustion_fails() {
    let (report, provider, _) = run(
        "prompt-repair",
        r#"
        p [shape=tab, prompt="Decide.", output_schema="routing", output_retries=1]
        yes [shape=parallelogram, script="true"]
        no [shape=parallelogram, script="true"]
        start -> p
        p -> yes [label="[Y] Yes"]
        p -> no [label="[N] No"]
        yes -> exit
        no -> exit
    "#,
        vec![
            ScriptedCompletion::response(text_response("I am not sure.")),
            ScriptedCompletion::response(text_response(
                r#"{"preferred_next_label": "No", "context_updates": {"why": "risk"}}"#,
            )),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let requests = provider.completion_requests();
    assert_eq!(requests.len(), 2, "one repair turn");
    let repair = &requests[1].messages();
    assert_eq!(repair.len(), 3, "prompt, failed reply, repair message");
    assert!(message_text(&repair[2]).contains("did not satisfy the output contract"));
    assert_eq!(status_of(&report, "no").as_deref(), Some("success"));
    assert_eq!(status_of(&report, "yes"), None);
    assert_eq!(report.state.run_context().get("why"), Some(&json!("risk")));

    let (report, _, events) = run(
        "prompt-exhausted",
        r#"
        p [shape=tab, prompt="Decide.", output_schema="routing", output_retries=1, on_failure="exit"]
        start -> p -> exit
    "#,
        vec![ScriptedCompletion::response(text_response("Never JSON."))],
    )
    .await;
    assert_eq!(report.status, RunStatus::Failed);
    let output = output_of(&report, "p");
    assert_eq!(output["failure_class"], json!("bad_output"));
    assert!(
        output["failure_reason"]
            .as_str()
            .is_some_and(|r| r.contains("after 1 repair attempt(s)")),
        "{output}"
    );
    assert_eq!(
        events.last().expect("completed")["outcome"],
        json!("failed")
    );
    assert_eq!(events.last().expect("completed")["calls"], json!(2));
}

#[tokio::test]
async fn a_json_schema_contract_writes_the_structured_output() {
    let (report, provider, _) = run(
        "prompt-schema",
        r#"
        p [shape=tab, prompt="Count.", output_schema="{\"type\":\"object\",\"required\":[\"n\"],\"properties\":{\"n\":{\"type\":\"integer\"}}}"]
        start -> p -> exit
    "#,
        vec![ScriptedCompletion::response(text_response(r#"{"n": 3}"#))],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    assert_eq!(
        output_of(&report, "p")["structured"],
        json!({ "n": 3 }),
        "{}",
        output_of(&report, "p")
    );
    assert_eq!(
        report.state.run_context().get("output.p"),
        Some(&json!({ "n": 3 }))
    );
    let sent = message_text(&provider.completion_requests()[0].messages()[0]);
    assert!(sent.contains("<output_schema>"), "{sent}");
}

/// `backend="acp"` on a prompt node, or the graph's, lowers: the node runs
/// on the ACP agent the node or the graph names. (Fabro's reference refuses
/// it as API-only; Petri runs the prompt as one tool-free agent session.)
#[test]
fn acp_on_a_prompt_node_lowers_with_its_agent() {
    let graph = lower(
        r#"digraph T {
        graph [backend="acp", acp.command="agent"]
        start [shape=Mdiamond]
        exit [shape=Msquare]
        a [prompt="x"]
        p [shape=tab, prompt="y"]
        q [shape=tab, prompt="z", acp.command="other --acp"]
        r [shape=tab, prompt="w", backend="api", model="test/model"]
        start -> a -> p -> q -> r -> exit
    }"#,
    );
    let node = |name: &str| {
        graph
            .nodes
            .iter()
            .find(|n| n.name == name)
            .expect("node")
            .step
            .config
            .clone()
    };
    assert_eq!(node("a")["backend"], json!("acp"));
    assert_eq!(node("p")["backend"], json!("acp"));
    assert_eq!(node("p")["acp"], json!({ "command": "agent" }));
    assert_eq!(node("q")["acp"], json!({ "command": "other --acp" }));
    assert_eq!(node("r")["backend"], json!("api"));
    assert!(node("r").get("acp").is_none(), "{}", node("r"));
}

#[tokio::test]
async fn a_prompted_fan_in_joins_in_order_then_prompts_over_the_results() {
    let (report, provider, events) = run(
        "prompt-fan-in",
        r#"
        fork [shape=component]
        a [shape=parallelogram, script="sleep 0.2; echo from-a"]
        b [shape=parallelogram, script="echo from-b"]
        merge [shape=tripleoctagon, prompt="Combine the branch results."]
        start -> fork
        fork -> a
        fork -> b
        a -> merge
        b -> merge
        merge -> exit
    "#,
        vec![ScriptedCompletion::response(text_response("Combined."))],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let output = output_of(&report, "merge");
    assert_eq!(
        output["sources"],
        json!(["a", "b"]),
        "{output} / {:?}",
        report
            .state
            .history()
            .iter()
            .map(|r| (r.name.to_string(), r.outcome.status.tag()))
            .collect::<Vec<_>>()
    );
    assert_eq!(output["branch_count"], json!(2));
    assert_eq!(output["text"], json!("Combined."));
    let sent = message_text(&provider.completion_requests()[0].messages()[0]);
    let a_at = sent.find("Branch 0: a").expect("branch a in the prompt");
    let b_at = sent.find("Branch 1: b").expect("branch b in the prompt");
    assert!(a_at < b_at, "branch order, not completion order:\n{sent}");
    assert!(sent.contains("from-a") && sent.contains("from-b"), "{sent}");
    assert!(sent.contains("Combine the branch results."), "{sent}");
    // The branch steps emit events of their own; the prompt event is the
    // one with the prompt kind.
    let prompt_event = events
        .iter()
        .find(|event| event["kind"] == PROMPT_EVENT)
        .expect("the prompt event");
    assert_eq!(prompt_event["sources"], json!(["a", "b"]));
    assert_eq!(
        report.state.run_context().get("response.merge"),
        Some(&json!("Combined."))
    );
}

// ── The ACP backend ────────────────────────────────────────────────────────

/// Petri's scripted ACP agent, copied to where a run can execute it.
fn scripted_agent(dir: &RunDir) -> PathBuf {
    copy_agent(
        dir,
        "tests/testdata/scripted_acp_agent.py",
        "scripted_acp_agent.py",
    )
}

/// Fabro's fake ACP agent (its `timeout` and `cancel` modes).
fn fake_agent(dir: &RunDir) -> PathBuf {
    copy_agent(
        dir,
        "../../fabro/acceptance/testdata/fake_acp_agent.py",
        "fake_acp_agent.py",
    )
}

fn copy_agent(dir: &RunDir, relative: &str, name: &str) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(relative);
    let script =
        fs::read_to_string(&source).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
    let path = dir.path().join(name);
    fs::write(&path, script).expect("write the agent");
    path
}

/// A workflow whose graph runs its LLM nodes on `agent`: no model anywhere.
fn acp_dot(agent: &Path, body: &str) -> String {
    format!(
        r#"digraph T {{
        graph [goal="Summarize", backend="acp", acp.command="python3 {}"]
        start [shape=Mdiamond]
        exit [shape=Msquare]
        {body}
    }}"#,
        agent.display()
    )
}

/// The agent's behaviour rides the scope environment.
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

/// A runtime with no model client: an ACP prompt needs none.
fn acp_runtime(dir: &RunDir, events: Arc<CustomEvents>) -> Runtime {
    let mut options = RunOptions::new(dir.path());
    options.grace = Duration::from_secs(2);
    options.retention = Retention::Never;
    options.echo = false;
    register(Runtime::standard())
        .observe(events)
        .options(options)
}

/// Run `body` on the scripted agent with `env` on every scope.
async fn run_acp(dir: &RunDir, body: &str, env: &[(&str, &str)]) -> (ExecutionReport, Vec<Value>) {
    let agent = scripted_agent(dir);
    let events = Arc::new(CustomEvents::default());
    let rt = acp_runtime(dir, events.clone());
    let (graph, children) = lower_all(&acp_dot(&agent, body));
    let graph = with_env(graph, env);
    let children = children
        .into_iter()
        .map(|child| with_env(child, env))
        .collect();
    let report = host::run_configured(&rt, HostRun::new(graph).with_children(children), |_, _| {})
        .await
        .expect("the run completes");
    let events = events.0.lock().expect("not poisoned").clone();
    (report, events)
}

fn custom_metrics(report: &ExecutionReport, node: &str) -> BTreeMap<SmolStr, Value> {
    report
        .state
        .history()
        .iter()
        .find(|r| r.name == node)
        .expect("record")
        .outcome
        .metrics
        .custom
        .clone()
}

/// The prompts the scripted agent received, in order.
fn prompts_sent(record: &Path) -> Vec<String> {
    fs::read_to_string(record)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("a JSON string"))
        .collect()
}

/// A prompt node on ACP: one session, the assembled prompt as its turn, the
/// response mapped exactly as the API's, the events carrying the backend and
/// the agent in place of a model selector, and the session's usage as
/// `prompt.usage`. No model client is installed.
#[tokio::test]
async fn a_prompt_node_on_acp_runs_one_agent_turn_and_writes_the_response() {
    let dir = RunDir::new("prompt-acp-plain");
    let record = dir.path().join("prompts.jsonl");
    let (report, events) = run_acp(
        &dir,
        r#"
        p [shape=tab, prompt="Summarize the interview."]
        start -> p -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_REPLIES", r#"["A tidy summary."]"#),
            ("ACP_PROMPTS_RECORD", record.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let output = output_of(&report, "p");
    assert_eq!(output["text"], json!("A tidy summary."));
    assert_eq!(output["outcome"], json!("succeeded"));
    assert_eq!(output["backend"], json!("acp"));
    assert_eq!(output["agent"], json!("python3"));
    assert!(output.get("model").is_none(), "{output}");
    let kv = report.state.run_context();
    assert_eq!(kv.get("response.p"), Some(&json!("A tidy summary.")));
    assert_eq!(kv.get("last_response"), Some(&json!("A tidy summary.")));
    assert_eq!(kv.get("last_stage"), Some(&json!("p")));
    let sent = prompts_sent(&record);
    assert_eq!(sent.len(), 1, "one turn: {sent:?}");
    assert!(sent[0].contains("Goal: Summarize"), "{}", sent[0]);
    assert!(sent[0].contains("Summarize the interview."), "{}", sent[0]);

    let stage: Vec<&Value> = events
        .iter()
        .filter(|e| {
            e["kind"]
                .as_str()
                .is_some_and(|k| k == PROMPT_EVENT || k == COMPLETED_EVENT)
        })
        .collect();
    assert_eq!(stage.len(), 2, "{events:?}");
    for event in &stage {
        assert_eq!(event["backend"], json!("acp"), "{event}");
        assert_eq!(event["agent"], json!("python3"), "{event}");
        assert!(event["model"].is_null(), "{event}");
    }
    assert!(
        events.iter().all(|e| !e["kind"]
            .as_str()
            .is_some_and(|k| k.starts_with("attractor.fallback."))),
        "an ACP prompt runs no fallback plan"
    );
    assert_eq!(stage[1]["outcome"], json!("succeeded"));
    // The agent reports no model or effort: both are null on the completed
    // event and absent from the output.
    assert!(stage[1]["reasoning_effort"].is_null(), "{}", stage[1]);
    assert!(stage[1].get("reasoning_effort").is_some(), "{}", stage[1]);
    assert!(output.get("reasoning_effort").is_none(), "{output}");
    assert_eq!(stage[1]["calls"], json!(1));
    assert_eq!(stage[1]["usage"]["tokens"]["input"], json!(10));
    let metrics = custom_metrics(&report, "p");
    assert_eq!(metrics["prompt.calls"], json!(1));
    assert_eq!(metrics["prompt.usage"]["tokens"]["input"], json!(10));
    assert_eq!(metrics["prompt.usage"]["tokens"]["output"], json!(5));
    assert_eq!(metrics["acp.turns"], json!(1));
    assert_eq!(metrics["acp.usage"], metrics["prompt.usage"]);
}

/// A prompt node's `model` and `reasoning_effort` are selected on its ACP
/// session before the turn, and what the agent reports in effect is on the
/// completed event and the output. A model the node named itself that the
/// agent does not offer fails the prompt before any turn.
#[tokio::test]
async fn a_prompt_node_on_acp_selects_and_records_its_model_and_effort() {
    const OPTIONS: &str = r#"[
      {"id": "model", "name": "Model", "category": "model", "type": "select",
       "currentValue": "default",
       "options": [{"value": "default", "name": "Default"}, {"value": "opus", "name": "Opus"}]},
      {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
       "currentValue": "low",
       "options": [{"value": "low", "name": "Low"}, {"value": "high", "name": "High"}]}
    ]"#;
    let dir = RunDir::new("prompt-acp-model");
    let sets = dir.path().join("sets.jsonl");
    let (report, events) = run_acp(
        &dir,
        r#"
        p [shape=tab, prompt="Summarize the interview.", model="Opus", reasoning_effort="high"]
        start -> p -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_REPLIES", r#"["A tidy summary."]"#),
            ("ACP_CONFIG_OPTIONS", OPTIONS),
            ("ACP_SET_RECORD", sets.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let requests: Vec<Value> = fs::read_to_string(&sets)
        .expect("the agent recorded the set requests")
        .lines()
        .map(|line| serde_json::from_str(line).expect("JSON"))
        .collect();
    assert_eq!(
        requests
            .iter()
            .map(|r| (&r["params"]["configId"], &r["params"]["value"]))
            .collect::<Vec<_>>(),
        [
            (&json!("model"), &json!("opus")),
            (&json!("effort"), &json!("high"))
        ]
    );
    let output = output_of(&report, "p");
    assert_eq!(output["agent"], json!("python3"));
    assert_eq!(output["model"], json!("opus"));
    assert_eq!(output["reasoning_effort"], json!("high"));
    let completed = events
        .iter()
        .find(|e| e["kind"] == COMPLETED_EVENT)
        .expect("completed");
    assert_eq!(completed["backend"], json!("acp"));
    assert_eq!(completed["agent"], json!("python3"));
    assert_eq!(completed["model"], json!("opus"));
    assert_eq!(completed["reasoning_effort"], json!("high"));
    let selected = events
        .iter()
        .find(|e| e["kind"] == ACP_MODEL_EVENT)
        .expect("the model event");
    assert_eq!(selected["node"], json!("p"));
    assert_eq!(selected["model"], json!("opus"));
    assert_eq!(
        selected["requested"],
        json!({ "model": "Opus", "reasoning_effort": "high" })
    );

    let dir = RunDir::new("prompt-acp-model-missing");
    let record = dir.path().join("prompts.jsonl");
    let (report, events) = run_acp(
        &dir,
        r#"
        p [shape=tab, prompt="Summarize the interview.", model="gpt-9", on_failure="exit"]
        start -> p -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_CONFIG_OPTIONS", OPTIONS),
            ("ACP_PROMPTS_RECORD", record.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(report.status, RunStatus::Failed);
    let output = output_of(&report, "p");
    assert_eq!(output["failure_class"], json!("acp_model_unavailable"));
    assert_eq!(
        output["failure_reason"],
        json!(
            "node `p` sets `model=\"gpt-9\"`, but the ACP agent does not offer model `gpt-9`; \
             it offers: `default`, `opus`"
        )
    );
    assert!(prompts_sent(&record).is_empty(), "no turn ran");
    let completed = events
        .iter()
        .find(|e| e["kind"] == COMPLETED_EVENT)
        .expect("completed");
    assert_eq!(completed["outcome"], json!("failed"));
    assert!(completed["model"].is_null(), "{completed}");
}

/// A routing contract on ACP: a reply that misses it gets a repair turn as
/// a further prompt in the same session, and the repaired reply routes.
#[tokio::test]
async fn a_routing_contract_on_acp_is_repaired_in_the_same_session() {
    let dir = RunDir::new("prompt-acp-routing");
    let record = dir.path().join("prompts.jsonl");
    let (report, events) = run_acp(
        &dir,
        r#"
        p [shape=tab, prompt="Decide.", output_schema="routing", output_retries=1]
        yes [shape=parallelogram, script="true"]
        no [shape=parallelogram, script="true"]
        start -> p
        p -> yes [label="[Y] Yes"]
        p -> no [label="[N] No"]
        yes -> exit
        no -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            (
                "ACP_REPLIES",
                r#"["I am not sure.", "{\"preferred_next_label\": \"No\", \"context_updates\": {\"why\": \"risk\"}}"]"#,
            ),
            ("ACP_PROMPTS_RECORD", record.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let sent = prompts_sent(&record);
    assert_eq!(sent.len(), 2, "one repair turn: {sent:?}");
    assert!(
        sent[1].contains("did not satisfy the output contract"),
        "{}",
        sent[1]
    );
    assert_eq!(status_of(&report, "no").as_deref(), Some("success"));
    assert_eq!(status_of(&report, "yes"), None);
    assert_eq!(report.state.run_context().get("why"), Some(&json!("risk")));
    let completed = events
        .iter()
        .find(|e| e["kind"] == COMPLETED_EVENT)
        .expect("completed");
    assert_eq!(completed["calls"], json!(2));
    assert_eq!(completed["repairs"], json!(1));
    assert_eq!(completed["usage"]["tokens"]["input"], json!(20));
}

/// A JSON Schema contract on ACP, repaired once: the structured output is
/// written as on the API. The schema rides the prompt; ACP has no response
/// format to ask for.
#[tokio::test]
async fn a_schema_contract_on_acp_is_repaired_then_writes_the_structured_output() {
    let dir = RunDir::new("prompt-acp-schema");
    let record = dir.path().join("prompts.jsonl");
    let (report, _) = run_acp(
        &dir,
        r#"
        p [shape=tab, prompt="Count.", output_schema="{\"type\":\"object\",\"required\":[\"n\"],\"properties\":{\"n\":{\"type\":\"integer\"}}}"]
        start -> p -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_REPLIES", r#"["{\"n\": \"three\"}", "{\"n\": 3}"]"#),
            ("ACP_PROMPTS_RECORD", record.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let output = output_of(&report, "p");
    assert_eq!(output["structured"], json!({ "n": 3 }), "{output}");
    assert_eq!(
        report.state.run_context().get("output.p"),
        Some(&json!({ "n": 3 }))
    );
    let sent = prompts_sent(&record);
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent[0].contains("<output_schema>"), "{}", sent[0]);
    assert_eq!(custom_metrics(&report, "p")["prompt.calls"], json!(2));
}

/// A prompted fan-in on ACP joins its branches in order, prompts the agent
/// over their results, and publishes the joined results as the plain fan-in
/// would.
#[tokio::test]
async fn a_prompted_fan_in_on_acp_prompts_the_agent_over_the_results() {
    let dir = RunDir::new("prompt-acp-fan-in");
    let record = dir.path().join("prompts.jsonl");
    let (report, _) = run_acp(
        &dir,
        r#"
        fork [shape=component]
        a [shape=parallelogram, script="sleep 0.2; echo from-a"]
        b [shape=parallelogram, script="echo from-b"]
        merge [shape=tripleoctagon, prompt="Combine the branch results."]
        start -> fork
        fork -> a
        fork -> b
        a -> merge
        b -> merge
        merge -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_REPLIES", r#"["Combined."]"#),
            ("ACP_PROMPTS_RECORD", record.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let output = output_of(&report, "merge");
    assert_eq!(output["sources"], json!(["a", "b"]));
    assert_eq!(output["branch_count"], json!(2));
    assert_eq!(output["text"], json!("Combined."));
    assert_eq!(output["backend"], json!("acp"));
    let sent = prompts_sent(&record);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let a_at = sent[0].find("Branch 0: a").expect("branch a in the prompt");
    let b_at = sent[0].find("Branch 1: b").expect("branch b in the prompt");
    assert!(a_at < b_at, "branch order:\n{}", sent[0]);
    assert!(sent[0].contains("from-a") && sent[0].contains("from-b"));
    assert_eq!(
        report.state.run_context().get("response.merge"),
        Some(&json!("Combined."))
    );
}

/// A prompt promises no tools: on ACP every permission request is answered
/// with the rejecting option, and the exchange is on the record.
#[tokio::test]
async fn a_prompt_on_acp_rejects_every_permission_request() {
    let dir = RunDir::new("prompt-acp-permission");
    let permission = dir.path().join("permission.json");
    let (report, events) = run_acp(
        &dir,
        r#"
        p [shape=tab, prompt="Answer."]
        start -> p -> exit
    "#,
        &[
            ("ACP_MODE", "replies"),
            ("ACP_REPLIES", r#"["Answered without tools."]"#),
            ("ACP_ASK_PERMISSION", "1"),
            ("ACP_PERMISSION", permission.to_str().expect("utf-8")),
        ],
    )
    .await;
    assert_eq!(
        report.status,
        RunStatus::Success,
        "{:?}",
        report.state.errors()
    );
    let answered: Value =
        serde_json::from_str(&fs::read_to_string(&permission).expect("the agent recorded it"))
            .expect("JSON");
    assert_eq!(
        answered,
        json!({ "outcome": { "outcome": "selected", "optionId": "reject" } })
    );
    let exchange = events
        .iter()
        .find(|e| e["kind"] == ACP_ENVELOPE && e["event"]["method"] == "session/request_permission")
        .expect("the permission exchange on the record");
    assert_eq!(
        exchange["event"]["blocked"],
        json!("a prompt node runs no tools")
    );
    assert_eq!(
        output_of(&report, "p")["text"],
        json!("Answered without tools.")
    );
}

/// A prompt on ACP hands its `timeout` to the turn: a turn that outlives it
/// is terminated and asks for a retry, as an ACP agent node's does.
#[tokio::test]
async fn a_prompt_on_acp_that_outlives_its_timeout_fails_retryably() {
    let dir = RunDir::new("prompt-acp-timeout");
    let agent = fake_agent(&dir);
    let graph = with_env(
        lower(&acp_dot(
            &agent,
            r#"
        p [shape=tab, prompt="Wait.", timeout="500ms", on_failure="exit"]
        start -> p -> exit
    "#,
        )),
        &[("ACP_MODE", "timeout")],
    );
    assert_eq!(
        graph
            .nodes
            .iter()
            .find(|n| n.name == "p")
            .expect("p")
            .budget
            .timeout_policy,
        TimeoutPolicy::HandlerManaged
    );
    let started = Instant::now();
    let report = acp_runtime(&dir, Arc::new(CustomEvents::default()))
        .run(graph)
        .await
        .expect("replay is byte-identical");
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "the deadline ended the turn: {:?}",
        started.elapsed()
    );
    assert_eq!(report.status, RunStatus::Failed);
    let output = output_of(&report, "p");
    assert_eq!(output["failure_class"], json!("retry_requested"));
    assert_eq!(
        output["failure_reason"],
        json!("the agent turn timed out after 500ms")
    );
}

/// Cancelling a run whose prompt is on an ACP turn sends `session/cancel`
/// and stops the agent.
#[tokio::test]
async fn cancelling_a_prompt_on_acp_sends_session_cancel() {
    let dir = RunDir::new("prompt-acp-cancel");
    let agent = fake_agent(&dir);
    let record = dir.path().join("cancel.txt");
    let graph = with_env(
        lower(&acp_dot(
            &agent,
            r#"
        p [shape=tab, prompt="Wait."]
        start -> p -> exit
    "#,
        )),
        &[
            ("ACP_MODE", "cancel"),
            ("ACP_CANCEL_RECORD", record.to_str().expect("utf-8")),
        ],
    );
    let rt = acp_runtime(&dir, Arc::new(CustomEvents::default()));
    let driver = rt.driver(graph);
    let handle = driver.handle();
    let run = tokio::spawn(driver.run());
    assert!(
        testkit::wait_for_file(&dir.path().join("scopes"), Duration::from_secs(10)).await,
        "the run started"
    );
    time::sleep(Duration::from_millis(800)).await;
    handle.cancel(CancelScopeId::ROOT).await;
    let report = run.await.expect("the run task");
    assert_ne!(report.status, RunStatus::Success);
    assert_eq!(
        fs::read_to_string(&record).ok().as_deref().map(str::trim),
        Some("session/cancel"),
        "the agent saw session/cancel"
    );
}

/// A prompt on `backend="acp"` that names no agent anywhere is refused at
/// lowering, as an agent node is.
#[test]
fn a_prompt_on_acp_without_an_agent_is_refused() {
    let lowered = frontend_attractor::load(
        "test.fabro",
        r#"digraph T {
        start [shape=Mdiamond]
        exit [shape=Msquare]
        p [shape=tab, prompt="x", backend="acp"]
        start -> p -> exit
    }"#,
        &NoFiles,
        &CompileInputs::new(),
    );
    assert!(
        lowered
            .diagnostics
            .iter()
            .any(|d| d.code == "attractor.acp_requires_command"),
        "{:?}",
        lowered.diagnostics
    );
}
