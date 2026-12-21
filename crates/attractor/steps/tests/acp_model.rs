//! Model and reasoning-effort selection on an ACP stage, against Petri's
//! scripted agent (`tests/testdata/scripted_acp_agent.py`): the node's
//! `model` and `reasoning_effort` are set on the session after `session/new`
//! and before the first prompt, through session config options (flat or
//! grouped) or the legacy model list; a value the node named itself that the
//! agent cannot take fails the stage with what the agent offers, a default
//! that cannot be applied warns and the stage runs on; and the model and
//! effort in effect are on the stage's event and output.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use attractor_steps::acp::{ENVELOPE_KIND, MODEL_EVENT, MODEL_WARNING_EVENT, UNAVAILABLE_CLASS};
use attractor_steps::prompt::PROMPT_EVENT;
use attractor_steps::register;
use frontend_attractor::load;
use runtime::driver::ExecutionReport;
use runtime::engine::Event;
use runtime::executor::{MapSecrets, Retention};
use runtime::frontend::{CompileInputs, NoFiles};
use runtime::ir::{ExprOrValue, Graph, RunStatus, StepEvent, Value};
use runtime::{RunOptions, Runtime};
use serde_json::json;
use testkit::{RunDir, log_lines, output_of, status_of};

/// A model option and an effort option, both flat. The effort option offers
/// `high` only once the model is `opus` (`EFFORTS_BY_MODEL`).
const FLAT: &str = r#"[
  {"id": "mode", "name": "Mode", "category": "mode", "type": "select", "currentValue": "code",
   "options": [{"value": "code", "name": "Code"}, {"value": "plan", "name": "Plan"}]},
  {"id": "model", "name": "Model", "category": "model", "type": "select", "currentValue": "default",
   "options": [{"value": "default", "name": "Default"}, {"value": "sonnet", "name": "Sonnet"},
               {"value": "opus", "name": "Opus"}]},
  {"id": "effort", "name": "Effort", "category": "thought_level", "type": "select",
   "currentValue": "default",
   "options": [{"value": "default", "name": "Default"}, {"value": "low", "name": "Low"}]}
]"#;

const EFFORTS_BY_MODEL: &str = r#"{"opus": [
  {"value": "default", "name": "Default"}, {"value": "low", "name": "Low"},
  {"value": "high", "name": "High"}
]}"#;

/// Antigravity's shape: opaque ids, grouped models, categories doing the
/// naming and effort names the workflow writes (`Extra`).
const GROUPED: &str = r#"[
  {"id": "llm", "name": "Model", "category": "model", "type": "select", "currentValue": "m-1",
   "options": [
     {"group": "fast", "name": "Fast", "options": [{"value": "m-1", "name": "Flash"}]},
     {"group": "smart", "name": "Smart", "options": [{"value": "m-2", "name": "Pro Preview"}]}
   ]},
  {"id": "thinking", "name": "Thinking", "category": "thought_level", "type": "select",
   "currentValue": "t-low",
   "options": [{"value": "t-low", "name": "Low"}, {"value": "t-extra", "name": "Extra"}]}
]"#;

const LEGACY: &str = r#"{
  "availableModels": [{"modelId": "gemini-flash", "name": "Gemini Flash"},
                      {"modelId": "gemini-pro", "name": "Gemini Pro"}],
  "currentModelId": "gemini-flash"
}"#;

fn scripted_agent(dir: &RunDir) -> PathBuf {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/testdata/scripted_acp_agent.py");
    let script =
        fs::read_to_string(&source).unwrap_or_else(|e| panic!("{}: {e}", source.display()));
    let path = dir.path().join("scripted_acp_agent.py");
    fs::write(&path, script).expect("write the scripted agent");
    path
}

/// What one run was given and left behind.
struct Ran {
    report:  ExecutionReport,
    /// The `session/set_*` requests the agent received, in order.
    sets:    Vec<Value>,
    /// The prompts the agent received.
    prompts: usize,
}

impl Ran {
    fn customs(&self, kind: &str) -> Vec<Value> {
        self.report
            .state
            .log
            .events()
            .filter_map(|event| match event {
                Event::StepProgressRecorded {
                    ev: StepEvent::Custom(value),
                    ..
                } if value["kind"] == kind => Some(value.clone()),
                _ => None,
            })
            .collect()
    }

    /// The one [`MODEL_EVENT`] of node `a`.
    fn model_event(&self) -> Value {
        let events = self.customs(MODEL_EVENT);
        assert_eq!(events.len(), 1, "{events:?}");
        events.into_iter().next().expect("one event")
    }
}

/// Run a one-agent graph on the scripted agent. `graph_attrs` and
/// `node_attrs` are DOT attribute text; `env` configures the agent;
/// `patch` edits the lowered node config (to ask for a value as a default
/// the DOT language has no place for).
async fn run(
    label: &str,
    graph_attrs: &str,
    node_attrs: &str,
    env: &[(&str, &str)],
    patch: impl FnOnce(&mut Value),
) -> Ran {
    let dir = RunDir::new(label);
    let agent = scripted_agent(&dir);
    let sets = dir.path().join("sets.jsonl");
    let prompts = dir.path().join("prompts.jsonl");
    let text = format!(
        r#"digraph T {{
        graph [goal="Greet", backend="acp", acp.command="python3 {}"{graph_attrs}]
        start [shape=Mdiamond]
        exit [shape=Msquare]
        a [prompt="Say hello"{node_attrs}]
        start -> a -> exit
    }}"#,
        agent.display()
    );
    let lowered = load("test.fabro", &text, &NoFiles, &CompileInputs::new());
    let errors: Vec<String> = lowered
        .diagnostics
        .iter()
        .filter(|d| d.is_error())
        .map(ToString::to_string)
        .collect();
    assert!(errors.is_empty(), "{errors:?}");
    let mut graph: Graph = lowered.graph.expect("lowers");
    patch(
        &mut graph
            .body
            .nodes
            .iter_mut()
            .find(|n| n.name == "a")
            .expect("node a")
            .step
            .config,
    );
    let mut pairs = vec![
        ("ACP_MODE", "replies"),
        ("ACP_REPLIES", r#"["hello"]"#),
        ("ACP_SET_RECORD", sets.to_str().expect("utf-8")),
        ("ACP_PROMPTS_RECORD", prompts.to_str().expect("utf-8")),
    ];
    pairs.extend_from_slice(env);
    for scope in &mut graph.body.scopes {
        for (key, value) in &pairs {
            scope
                .env
                .insert((*key).into(), ExprOrValue::Value(json!(value)));
        }
    }
    let mut options = RunOptions::new(dir.path());
    options.grace = Duration::from_secs(2);
    options.retention = Retention::Always;
    options.echo = false;
    let report = register(Runtime::standard().secrets(MapSecrets::empty()))
        .options(options)
        .run(graph)
        .await
        .expect("replay is byte-identical");
    let lines = |path: &Path| -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).expect("a JSON line"))
            .collect()
    };
    Ran {
        report,
        sets: lines(&sets),
        prompts: lines(&prompts).len(),
    }
}

fn set(method: &str, params: Value) -> Value {
    let mut request = serde_json::Map::new();
    request.insert("method".to_owned(), Value::from(method));
    request.insert("params".to_owned(), params);
    Value::Object(request)
}

/// The node's model is set first, then its effort from the options the
/// model's answer returned (`high` is offered only once the model is
/// `opus`), both before the first prompt; the event, the output and the
/// envelopes say what is in effect.
#[tokio::test]
async fn a_stage_sets_its_model_then_its_effort_through_config_options() {
    let ran = run(
        "acp-model-flat",
        "",
        r#", model="opus", reasoning_effort="high""#,
        &[
            ("ACP_CONFIG_OPTIONS", FLAT),
            ("ACP_EFFORTS_BY_MODEL", EFFORTS_BY_MODEL),
        ],
        |_| {},
    )
    .await;
    assert_eq!(
        ran.report.status,
        RunStatus::Success,
        "{:?}",
        ran.report.state.errors()
    );
    assert_eq!(ran.sets, [
        set(
            "session/set_config_option",
            json!({ "sessionId": "sess-1", "configId": "model", "value": "opus" })
        ),
        set(
            "session/set_config_option",
            json!({ "sessionId": "sess-1", "configId": "effort", "value": "high" })
        ),
    ]);
    assert_eq!(ran.prompts, 1);
    let event = ran.model_event();
    assert_eq!(event["node"], "a");
    assert_eq!(event["backend"], "acp");
    assert_eq!(event["model"], "opus");
    assert_eq!(event["reasoning_effort"], "high");
    assert_eq!(
        event["requested"],
        json!({ "model": "opus", "reasoning_effort": "high" })
    );
    assert!(ran.customs(MODEL_WARNING_EVENT).is_empty());
    let output = output_of(&ran.report, "a");
    assert_eq!(output["text"], "hello");
    assert_eq!(output["model"], "opus");
    assert_eq!(output["reasoning_effort"], "high");
    // Each set request is on the stream as a backend envelope, with the
    // value the agent then reported.
    let exchanged: Vec<Value> = ran
        .customs(ENVELOPE_KIND)
        .into_iter()
        .filter(|e| e["event"]["method"] == "session/set_config_option")
        .map(|e| json!([e["event"]["params"]["configId"], e["event"]["current"]]))
        .collect();
    assert_eq!(exchanged, [
        json!(["model", "opus"]),
        json!(["effort", "high"])
    ]);
}

/// An ACP agent stage reports the prompt it sends as the prompt step does
/// (`attractor.prompt` with the backend and the agent's program, no model),
/// before the model selection: a host folding the two in order ends on the
/// model in effect.
#[tokio::test]
async fn a_stage_reports_its_prompt_before_its_model() {
    let ran = run(
        "acp-model-prompt-event",
        "",
        r#", model="opus""#,
        &[("ACP_CONFIG_OPTIONS", FLAT)],
        |_| {},
    )
    .await;
    assert_eq!(
        ran.report.status,
        RunStatus::Success,
        "{:?}",
        ran.report.state.errors()
    );
    let kinds: Vec<String> = ran
        .report
        .state
        .log
        .events()
        .filter_map(|event| match event {
            Event::StepProgressRecorded {
                ev: StepEvent::Custom(value),
                ..
            } => value["kind"].as_str().map(str::to_owned),
            _ => None,
        })
        .filter(|kind| kind == PROMPT_EVENT || kind == MODEL_EVENT)
        .collect();
    assert_eq!(kinds, [PROMPT_EVENT, MODEL_EVENT]);
    let prompts = ran.customs(PROMPT_EVENT);
    let [event] = prompts.as_slice() else {
        panic!("one prompt event: {prompts:?}");
    };
    assert_eq!(event["node"], "a");
    assert_eq!(event["backend"], "acp");
    assert_eq!(event["agent"], "python3");
    assert_eq!(event["model"], Value::Null);
    assert_eq!(event["sources"], json!([]));
    let prompt = event["prompt"].as_str().expect("the prompt text");
    assert!(prompt.contains("Say hello"), "{prompt}");
    assert_eq!(ran.prompts, 1);
    assert_eq!(ran.model_event()["model"], "opus");
}

/// Grouped options flatten, the options are found by category whatever
/// their ids, and a value the workflow writes as the offered name (in any
/// case) is sent as the option's value.
#[tokio::test]
async fn grouped_options_match_by_name_ignoring_case() {
    let ran = run(
        "acp-model-grouped",
        "",
        r#", model="pro preview", reasoning_effort="EXTRA""#,
        &[("ACP_CONFIG_OPTIONS", GROUPED)],
        |_| {},
    )
    .await;
    assert_eq!(
        ran.report.status,
        RunStatus::Success,
        "{:?}",
        ran.report.state.errors()
    );
    assert_eq!(ran.sets, [
        set(
            "session/set_config_option",
            json!({ "sessionId": "sess-1", "configId": "llm", "value": "m-2" })
        ),
        set(
            "session/set_config_option",
            json!({ "sessionId": "sess-1", "configId": "thinking", "value": "t-extra" })
        ),
    ]);
    let event = ran.model_event();
    assert_eq!(event["model"], "m-2");
    assert_eq!(event["reasoning_effort"], "t-extra");
    assert_eq!(
        event["requested"],
        json!({ "model": "pro preview", "reasoning_effort": "EXTRA" })
    );
}

/// A value the session is already on is not set again, and a stage that
/// asks for nothing sends nothing: the event and the output still carry
/// what the agent reports. A list the agent pushes in a
/// `config_option_update` replaces the one `session/new` returned: the
/// event says what the agent reported when the session opened, the output
/// what it was on when the stage ended.
#[tokio::test]
async fn a_current_value_is_not_set_and_nothing_asked_reports_the_agents_own() {
    let ran = run(
        "acp-model-current",
        "",
        r#", model="default", reasoning_effort="low""#,
        &[("ACP_CONFIG_OPTIONS", FLAT)],
        |_| {},
    )
    .await;
    assert_eq!(ran.report.status, RunStatus::Success);
    assert_eq!(ran.sets, [set(
        "session/set_config_option",
        json!({ "sessionId": "sess-1", "configId": "effort", "value": "low" })
    )]);

    let updated = FLAT.replace(
        r#""currentValue": "default",
   "options": [{"value": "default", "name": "Default"}, {"value": "sonnet""#,
        r#""currentValue": "sonnet",
   "options": [{"value": "default", "name": "Default"}, {"value": "sonnet""#,
    );
    assert_ne!(updated, FLAT);
    let ran = run(
        "acp-model-none",
        "",
        "",
        &[
            ("ACP_CONFIG_OPTIONS", FLAT),
            ("ACP_CONFIG_UPDATE", &updated),
        ],
        |_| {},
    )
    .await;
    assert_eq!(ran.report.status, RunStatus::Success);
    assert!(ran.sets.is_empty(), "{:?}", ran.sets);
    let event = ran.model_event();
    assert_eq!(event["model"], "default");
    assert_eq!(event["reasoning_effort"], "default");
    assert_eq!(
        event["requested"],
        json!({ "model": null, "reasoning_effort": null })
    );
    let output = output_of(&ran.report, "a");
    assert_eq!(
        output["model"], "sonnet",
        "the pushed list replaced the first"
    );
    assert_eq!(output["reasoning_effort"], "default");
    assert!(
        ran.customs(ENVELOPE_KIND)
            .iter()
            .any(|e| e["event"]["update"]["sessionUpdate"] == "config_option_update"),
        "the update is recorded like any other"
    );

    // An agent that reports no model at all: the event says so and the
    // output carries neither field.
    let ran = run("acp-model-silent", "", "", &[], |_| {}).await;
    assert_eq!(ran.report.status, RunStatus::Success);
    let event = ran.model_event();
    assert!(event["model"].is_null() && event["reasoning_effort"].is_null());
    let output = output_of(&ran.report, "a");
    assert!(output.get("model").is_none() && output.get("reasoning_effort").is_none());
}

/// An agent with the legacy model list takes `session/set_model`. It has no
/// effort option: the node's own effort fails the stage, a default one
/// warns and the stage runs on.
#[tokio::test]
async fn a_legacy_agent_takes_set_model_and_has_no_effort() {
    let ran = run(
        "acp-model-legacy",
        "",
        r#", model="Gemini Pro""#,
        &[("ACP_MODELS", LEGACY)],
        |config| config["reasoning_effort"] = json!("high"),
    )
    .await;
    assert_eq!(
        ran.report.status,
        RunStatus::Success,
        "{:?}",
        ran.report.state.errors()
    );
    assert_eq!(ran.sets, [set(
        "session/set_model",
        json!({ "sessionId": "sess-1", "modelId": "gemini-pro" })
    )]);
    let event = ran.model_event();
    assert_eq!(event["model"], "gemini-pro");
    assert!(event["reasoning_effort"].is_null());
    let warnings = ran.customs(MODEL_WARNING_EVENT);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert_eq!(warnings[0]["setting"], "reasoning_effort");
    assert_eq!(warnings[0]["requested"], "high");
    assert_eq!(warnings[0]["offered"], json!([]));
    assert_eq!(
        warnings[0]["message"],
        "reasoning effort `high` cannot be selected: the ACP agent offers no reasoning effort \
         selection; continuing on the agent's own reasoning effort"
    );
    assert_eq!(output_of(&ran.report, "a")["model"], "gemini-pro");

    let ran = run(
        "acp-model-legacy-effort",
        ", default_max_retries=0",
        r#", reasoning_effort="high", on_failure="exit""#,
        &[("ACP_MODELS", LEGACY)],
        |_| {},
    )
    .await;
    assert_eq!(ran.report.status, RunStatus::Failed);
    let output = output_of(&ran.report, "a");
    assert_eq!(output["failure_class"], UNAVAILABLE_CLASS);
    assert_eq!(
        output["failure_reason"],
        "node `a` sets `reasoning_effort=\"high\"`, but reasoning effort `high` cannot be \
         selected: the ACP agent offers no reasoning effort selection"
    );
    assert_eq!(ran.prompts, 0);
}

/// A model the node named itself that the agent cannot take fails the stage
/// before its first turn, naming the node, the value and what the agent
/// offers: a value it does not offer, an agent with no selection at all,
/// and a set request the agent refuses.
#[tokio::test]
async fn an_explicit_value_the_agent_cannot_take_fails_before_the_first_turn() {
    let failed = |ran: &Ran| {
        assert_eq!(ran.report.status, RunStatus::Failed);
        assert_eq!(status_of(&ran.report, "a").as_deref(), Some("failure"));
        assert_eq!(ran.prompts, 0, "no turn ran");
        let output = output_of(&ran.report, "a");
        assert_eq!(output["failure_class"], UNAVAILABLE_CLASS, "{output}");
        output["failure_reason"]
            .as_str()
            .expect("a reason")
            .to_owned()
    };
    let node = r#", model="gpt-9", on_failure="exit""#;
    let graph = ", default_max_retries=0";

    let ran = run(
        "acp-model-not-offered",
        graph,
        node,
        &[("ACP_CONFIG_OPTIONS", FLAT)],
        |_| {},
    )
    .await;
    assert_eq!(
        failed(&ran),
        "node `a` sets `model=\"gpt-9\"`, but the ACP agent does not offer model `gpt-9`; it \
         offers: `default`, `sonnet`, `opus`"
    );
    assert!(ran.sets.is_empty(), "nothing was sent: {:?}", ran.sets);

    let ran = run("acp-model-no-selection", graph, node, &[], |_| {}).await;
    assert_eq!(
        failed(&ran),
        "node `a` sets `model=\"gpt-9\"`, but model `gpt-9` cannot be selected: the ACP agent \
         offers no model selection"
    );

    let ran = run(
        "acp-model-refused",
        graph,
        r#", model="opus", on_failure="exit""#,
        &[
            ("ACP_CONFIG_OPTIONS", FLAT),
            ("ACP_SET_ERROR", "model locked by policy"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(
        failed(&ran),
        "node `a` sets `model=\"opus\"`, but the ACP agent refused model `opus`: model locked \
         by policy; it offers: `default`, `sonnet`, `opus`"
    );
    assert_eq!(ran.sets.len(), 1);

    let ran = run(
        "acp-model-legacy-not-offered",
        graph,
        node,
        &[("ACP_MODELS", LEGACY)],
        |_| {},
    )
    .await;
    assert_eq!(
        failed(&ran),
        "node `a` sets `model=\"gpt-9\"`, but the ACP agent does not offer model `gpt-9`; it \
         offers: `gemini-flash` (Gemini Flash), `gemini-pro` (Gemini Pro)"
    );
}

/// A model the node did not name itself (a stylesheet rule here, as the
/// graph's `default_model` and the agent's default are) that the agent
/// cannot take is a warning on the event stream and the stage's stderr; the
/// stage runs on the agent's own model, which the event and output record.
#[tokio::test]
async fn a_default_the_agent_cannot_take_warns_and_the_stage_continues() {
    let ran = run(
        "acp-model-default-unavailable",
        r#", model_stylesheet="* { model: gpt-9; reasoning_effort: low }""#,
        "",
        &[("ACP_CONFIG_OPTIONS", FLAT)],
        |_| {},
    )
    .await;
    assert_eq!(
        ran.report.status,
        RunStatus::Success,
        "{:?}",
        ran.report.state.errors()
    );
    assert_eq!(ran.prompts, 1);
    // The model was not set; the effort, which the agent offers, was.
    assert_eq!(ran.sets, [set(
        "session/set_config_option",
        json!({ "sessionId": "sess-1", "configId": "effort", "value": "low" })
    )]);
    let warnings = ran.customs(MODEL_WARNING_EVENT);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = &warnings[0];
    assert_eq!(warning["node"], "a");
    assert_eq!(warning["backend"], "acp");
    assert_eq!(warning["setting"], "model");
    assert_eq!(warning["requested"], "gpt-9");
    assert_eq!(warning["current"], "default");
    assert_eq!(
        warning["offered"],
        json!([
            { "value": "default", "name": "Default" },
            { "value": "sonnet", "name": "Sonnet" },
            { "value": "opus", "name": "Opus" },
        ])
    );
    let message = "the ACP agent does not offer model `gpt-9`; it offers: `default`, `sonnet`, \
                   `opus`; continuing on model `default`";
    assert_eq!(warning["message"], message);
    assert!(
        log_lines(&ran.report)
            .iter()
            .any(|line| line == &format!("acp: {message}")),
        "{:?}",
        log_lines(&ran.report)
    );
    let event = ran.model_event();
    assert_eq!(event["model"], "default");
    assert_eq!(event["reasoning_effort"], "low");
    assert_eq!(
        event["requested"],
        json!({ "model": "gpt-9", "reasoning_effort": "low" })
    );
    assert_eq!(output_of(&ran.report, "a")["model"], "default");

    // A refused set request on a default is the same warning.
    let ran = run(
        "acp-model-default-refused",
        r#", default_model="opus""#,
        "",
        &[
            ("ACP_CONFIG_OPTIONS", FLAT),
            ("ACP_SET_ERROR", "model locked by policy"),
        ],
        |_| {},
    )
    .await;
    assert_eq!(ran.report.status, RunStatus::Success);
    let warnings = ran.customs(MODEL_WARNING_EVENT);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0]["message"]
            .as_str()
            .is_some_and(|m| m.contains("refused model `opus`: model locked by policy")),
        "{warnings:?}"
    );
    assert_eq!(ran.model_event()["model"], "default");
}
