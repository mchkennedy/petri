//! The Fabro frontend's lowering: what the settings layers put into the
//! graph. `workflow.toml` beside the workflow, `.fabro/project.toml` at the
//! bundle root, the operator's settings layer, and the launch variables; the
//! launch record they persist; the bundle root. The language itself is
//! `crates/attractor/frontend/tests/lowering.rs`.

mod support;

use std::time::Duration;
use std::{env, fs, process};

use frontend::{CompileInputs, Frontend};
use frontend_attractor::hooks;
use frontend_attractor::kinds::COMMAND_KIND;
use frontend_fabro::{
    ACP_AGENT_CATALOG_VAR, Fabro, SANDBOX_PROVIDER_KINDS_VAR, SETTINGS_HOOKS_VAR, load,
};
use serde_json::json;
use support::*;

#[test]
fn file_references_and_workflow_toml_defaults_resolve_through_the_file_source() {
    let files = files(&[
        (
            "wf/prompts/plan.md",
            "Plan {{ inputs.mode }}\n{% include \"partials/tail.md\" %}",
        ),
        (
            "wf/prompts/partials/tail.md",
            "tail {% include \"nested/end.md\" %}",
        ),
        ("wf/prompts/partials/nested/end.md", "done"),
        ("wf/workflow.toml", "[run.inputs]\nmode = \"fast\"\n"),
    ]);
    let text = dot(r#"
        a [prompt="@prompts/plan.md"]
        start -> a -> exit
    "#);
    let lowered = load("wf/workflow.fabro", &text, &files, &CompileInputs::new());
    let graph = lowered.graph.expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["prompt"],
        json!("Plan fast\ntail done")
    );
    assert!(
        codes(&dot(r#"
        a [prompt="@missing.md"]
        start -> a -> exit
    "#))
        .contains(&"attractor.file_not_found".to_string()),
        "a missing `@file` prompt reference is the language's diagnostic"
    );
}

/// Every `workflow.toml` section is diagnosed. Platform-only sections warn
/// with why, a requirement the standalone runner cannot meet is an
/// `unsupported.workflow_toml.*` error, and a key Fabro's own parser refuses
/// is an error with Fabro's rename hint.
#[test]
fn workflow_toml_sections_warn_or_reject_and_never_pass_silently() {
    let diags = |toml: &str| {
        let files = files(&[("wf/workflow.toml", toml)]);
        load(
            "wf/workflow.fabro",
            &dot(r#"
                a [shape=parallelogram, script="true"]
                start -> a -> exit
            "#),
            &files,
            &CompileInputs::new(),
        )
        .diagnostics
        .iter()
        .cloned()
        .collect::<Vec<_>>()
    };
    let codes = |toml: &str| {
        let mut out: Vec<String> = diags(toml).iter().map(|d| d.code.to_string()).collect();
        out.sort();
        out.dedup();
        out
    };

    // The code-review bundle's platform-only sections: warnings, and the
    // graph still lowers.
    let platform_only = diags(
        "_version = 1\n[workflow]\ngraph = \"workflow.fabro\"\n[run]\ngoal = \"g\"\n\
         [run.inputs]\nmode = \"changes\"\n[run.clone]\ndepth = 1\n[run.run_branch]\n\
         enabled = false\n[run.pull_request]\nenabled = false\n[run.model.fallbacks]\n\
         \"m\" = [\"p:m\"]\n[run.model]\nprovider = \"openai\"\n[run.environment]\n\
         id = \"review\"\n[run.integrations.github.permissions]\npull_requests = \"write\"\n\
         [run.checkpoint]\nexclude_globs = []\n[run.artifacts]\ninclude = []\n\
         [run.execution]\nmode = \"normal\"\n[run.agent]\nfabro_tools = true\n\
         [run.children]\nauto_approve = true\n\
         [environments.review]\nprovider = \"docker\"\n[environments.review.network]\n\
         mode = \"none\"\n[environments.review.image]\ndockerfile = { path = \"Dockerfile\" }\n",
    );
    assert!(
        platform_only.iter().all(|d| !d.is_error()),
        "platform-only sections are warnings: {platform_only:#?}"
    );
    let platform_codes: Vec<String> = platform_only.iter().map(|d| d.code.to_string()).collect();
    for code in [
        "ignored.workflow_toml.run.run_branch",
        "ignored.workflow_toml.run.pull_request",
        "ignored.workflow_toml.run.integrations",
        "ignored.workflow_toml.run.checkpoint",
        "ignored.workflow_toml.run.artifacts",
        "ignored.workflow_toml.run.children",
        "ignored.workflow_toml.run.agent.fabro_tools",
    ] {
        assert!(
            platform_codes.contains(&code.to_string()),
            "{code} in {platform_codes:?}"
        );
    }
    // Sections the runner now applies do not warn, and neither do the
    // platform's own environment keys (`network`, `image.dockerfile`).
    for code in [
        "ignored.workflow_toml.run.goal",
        "ignored.workflow_toml.run.clone",
        "ignored.workflow_toml.run.model",
        "ignored.workflow_toml.run.model.fallbacks",
        "ignored.workflow_toml.run.environment",
        "ignored.workflow_toml.run.execution",
        "ignored.workflow_toml.environments",
        "ignored.workflow_toml.environments.review.network",
        "ignored.workflow_toml.environments.review.image.dockerfile",
    ] {
        assert!(
            !platform_codes.contains(&code.to_string()),
            "{code} is applied or known, not ignored: {platform_codes:?}"
        );
    }
    assert!(
        platform_only
            .iter()
            .all(|d| d.message.contains("is ignored: ")),
        "each warning says why: {platform_only:#?}"
    );

    // Requirements the standalone runner cannot meet: specific errors.
    assert_eq!(
        codes("[run.environment]\nid = \"nowhere\"\n"),
        ["unsupported.workflow_toml.run.environment"],
        "an environment id with no table is refused, as Fabro refuses it"
    );
    assert_eq!(
        codes("[run.environment]\nid = \"e\"\n[environments.e]\nprovider = \"k8s\"\n"),
        ["unsupported.workflow_toml.environments.provider"]
    );
    assert_eq!(
        codes("[run.prepare]\nsteps = [{ script = \"a\", command = [\"b\"] }]\n"),
        ["unsupported.workflow_toml.run.prepare"],
        "preparation settings are removed"
    );
    // A hook whose event Fabro does not know is a specific error; a good one
    // loads (see `hooks_load_from_every_layer_and_merge_by_id`).
    assert_eq!(
        codes("[[run.hooks]]\nevent = \"stage.completed\"\nscript = \"true\"\n"),
        ["fabro.hooks.event"]
    );
    // A malformed MCP entry is an error from the MCP reader (`fabro.mcps.*`);
    // a well-formed one lowers onto the agent nodes
    // (`mcps_lower_onto_agent_nodes`).
    assert_eq!(
        codes("[run.agent.mcps.files]\ntype = \"stdio\"\ncommand = \"mcp\"\n"),
        ["fabro.mcps.entry"]
    );
    // An empty hook list or MCP table asks for nothing.
    assert!(codes("[run]\nhooks = []\n[run.agent.mcps]\n").is_empty());
    // Sub-agents and compaction have no `workflow.toml` surface at the
    // pinned Fabro (its `[run.agent]` accepts `fabro_tools` and `mcps` only),
    // so a request for one is refused as Fabro refuses it, never passed
    // silently. `skills` is the runner's own extension
    // (`run_agent_skills_is_a_warned_extension`).
    for key in ["subagents", "compaction", "context_window"] {
        assert_eq!(
            codes(&format!("[run.agent]\n{key} = {{ enabled = true }}\n")),
            ["unsupported.workflow_toml.key"],
            "`[run.agent] {key}` is refused"
        );
    }
    // The model fallback chain is read (task 12): a well-formed table is
    // silent, a provider-qualified key is refused as Fabro refuses it.
    assert!(codes("[run.model.fallbacks]\n\"m\" = [\"p:m\"]\n").is_empty());
    assert_eq!(codes("[run.model.fallbacks]\n\"p/m\" = [\"q:m\"]\n"), [
        "fabro.model_fallbacks"
    ]);

    // Keys Fabro's parser refuses, with its rename hint.
    let legacy = diags("version = 1\n[vars]\nmode = \"x\"\n[llm]\nmodel = \"m\"\n");
    let hints: Vec<(String, Option<String>)> = legacy
        .iter()
        .filter(|d| d.is_error())
        .map(|d| (d.code.to_string(), d.hint.clone()))
        .collect();
    assert!(
        hints.contains(&(
            "unsupported.workflow_toml.key".to_string(),
            Some("rename to `_version`".to_string())
        )),
        "{hints:?}"
    );
    assert!(
        hints.contains(&(
            "unsupported.workflow_toml.key".to_string(),
            Some("rename to `[run.inputs]`".to_string())
        )),
        "{hints:?}"
    );
    assert!(
        hints.contains(&(
            "unsupported.workflow_toml.key".to_string(),
            Some("rename to `[run.model]`".to_string())
        )),
        "{hints:?}"
    );
    assert_eq!(codes("_version = 2\n"), [
        "unsupported.workflow_toml.version"
    ]);
    assert_eq!(codes("[run]\nnot_a_key = 1\n"), [
        "unsupported.workflow_toml.key"
    ]);
    // A clean file is clean.
    assert!(codes("_version = 1\n[workflow]\ngraph = \"workflow.fabro\"\n").is_empty());
}

/// `[workflow]` carries what Fabro's parser accepts: `name`, `description`,
/// `graph`, `metadata` and `engine`, which Fabro reads to choose the engine.
/// Petri is the engine, so the lowering reads none of them and none
/// diagnoses; a key outside the set is refused as Fabro refuses it.
#[test]
fn workflow_engine_is_a_known_key_and_unknown_workflow_keys_are_refused() {
    let lowered = |toml: &str| {
        load(
            "wf/workflow.fabro",
            &dot(r#"
                a [shape=parallelogram, script="true"]
                start -> a -> exit
            "#),
            &files(&[("wf/workflow.toml", toml)]),
            &CompileInputs::new(),
        )
    };
    for engine in ["petri", "legacy"] {
        let lowered = lowered(&format!(
            "_version = 1\n[workflow]\nname = \"n\"\ndescription = \"d\"\n\
             graph = \"workflow.fabro\"\nengine = \"{engine}\"\n[workflow.metadata]\n\
             team = \"t\"\n"
        ));
        assert!(
            lowered.diagnostics.is_empty(),
            "`engine = \"{engine}\"` is accepted silently: {:?}",
            lowered.diagnostics
        );
        let graph = lowered.graph.expect("lowers");
        assert_eq!(
            node(&graph, "a").step.kind,
            COMMAND_KIND,
            "the engine key changes nothing in the lowering"
        );
    }
    let lowered = lowered("[workflow]\nengine = \"petri\"\nnot_a_key = 1\n");
    let refused: Vec<_> = lowered.diagnostics.errors().collect();
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(refused[0].code, "unsupported.workflow_toml.key");
    assert!(
        refused[0].message.contains("`workflow.not_a_key`"),
        "{refused:?}"
    );
    assert!(lowered.graph.is_none(), "a refused key withholds the graph");
}

/// `[run.environment]` maps the provider onto the launch settings the CLI
/// reads, the image onto the scope's container target, and literal env onto
/// the scope env; authored setup commands receive workflow secret references.
#[test]
fn run_environment_and_setup_commands_lower_onto_the_scope_and_the_graph() {
    let files = files(&[(
        "wf/workflow.toml",
        "[run]\ngoal = \"Fix {{ inputs.target }}\"\n[run.inputs]\ntarget = \"main\"\n\
         [run.model]\nprovider = \"openai\"\nname = \"gpt-5.6-sol\"\n\
         [run.model.controls]\nreasoning_effort = \"low\"\nspeed = \"fast\"\n\
         [run.model.fallbacks]\n\"gpt-5.6-sol\" = [\"anthropic:claude-opus\", \"openrouter/kimi-k3\"]\n\
         [run.execution]\nmode = \"dry_run\"\napproval = \"auto\"\n\
         [run.environment]\nid = \"review\"\n[run.environment.env]\nOVERRIDE = \"run\"\n\
         [environments.review]\nprovider = \"docker\"\n[environments.review.image]\n\
         docker = \"ghcr.io/acme/review:1\"\n[environments.review.resources]\ncpu = 4\n\
         [environments.review.env]\nLANG = \"C.UTF-8\"\nOVERRIDE = \"base\"\n\
         TOKEN = \"{{ secrets.REVIEW_TOKEN }}\"\n",
    )]);
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"
            a [prompt="x"]
            c [shape=parallelogram, script="true"]
            install [shape=parallelogram, script="make deps", timeout="30s", on_failure="exit"]
            setup [shape=parallelogram, script="STEP=two sh -c 'echo {{ inputs.target }}'", timeout="30s", on_failure="exit"]
            start -> install -> setup -> a -> c -> exit
        "#),
        &files,
        &CompileInputs::new(),
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let graph = lowered.graph.expect("lowers");
    // Launch settings, as the CLI reads them.
    let launch = Fabro::new().launch_settings(&graph);
    assert_eq!(launch.sandbox_backend.as_deref(), Some("docker"));
    assert!(launch.dry_run && launch.auto_approve);
    assert_eq!(
        graph.params["fabro.launch"]["cpu_cores"],
        json!(null),
        "resources size Daytona only"
    );
    assert_eq!(
        graph.params["goal"],
        json!("Fix main"),
        "[run] goal renders and applies"
    );
    // The scope: image and literal env; the secret is not on the scope.
    let scope = &graph.scopes[0];
    assert!(
        matches!(&scope.runtime.target, ir::RuntimeTarget::Container { image, .. } if image == "ghcr.io/acme/review:1"),
        "{:?}",
        scope.runtime.target
    );
    assert_eq!(scope.env["LANG"], ir::ExprOrValue::Value(json!("C.UTF-8")));
    assert_eq!(
        scope.env["OVERRIDE"],
        ir::ExprOrValue::Value(json!("run")),
        "the run's env wins over the named environment's"
    );
    assert!(
        !scope.env.contains_key("TOKEN"),
        "a secret never lands on the scope"
    );
    // Commands carry the secret as a reference, resolved at spawn.
    assert_eq!(
        node(&graph, "c").step.config["env"]["TOKEN"],
        json!({ "$secret": "REVIEW_TOKEN" })
    );
    // Model defaults reach the LLM node.
    let a = &node(&graph, "a").step.config;
    assert_eq!(a["model"], json!("gpt-5.6-sol"));
    assert_eq!(a["provider"], json!("openai"));
    assert_eq!(a["reasoning_effort"], json!("low"));
    assert_eq!(a["speed"], json!("fast"));
    // The fallback chains ride on the node as written, references canonical.
    assert_eq!(
        a["fallbacks"],
        json!({ "gpt-5.6-sol": ["anthropic:claude-opus", "openrouter:kimi-k3"] })
    );
    // Authored setup: first after start, in order, with timeout and exit policy.
    assert_eq!(tiers(&graph, "start")[0].1[0].0, "install");
    assert_eq!(tiers(&graph, "install")[0].1[0].0, "setup");
    assert_eq!(tiers(&graph, "setup")[0].1[0].0, "a");
    let two = node(&graph, "setup");
    assert_eq!(two.step.kind, COMMAND_KIND);
    assert_eq!(
        two.step.config["script"],
        json!("STEP=two sh -c 'echo main'")
    );
    assert_eq!(
        two.step.config["env"]["TOKEN"],
        json!({ "$secret": "REVIEW_TOKEN" })
    );
    assert_eq!(two.step.config["on_failure"], json!("exit"));
    assert_eq!(two.budget.timeout, Duration::from_secs(30));
}

/// `[run.model.fallbacks]` rides on the `start` node as written, beside
/// every LLM node's copy, so the start stage can check the table against
/// the catalog before anything runs.
#[test]
fn the_start_node_carries_the_fallback_table() {
    let files = files(&[(
        "wf/workflow.toml",
        "[run.model.fallbacks]\n\"gpt-5.6-sol\" = [\"anthropic:claude-sonnet-5\"]\n",
    )]);
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"
            a [prompt="x", backend="api", model="gpt-5.6-sol"]
            start -> a -> exit
        "#),
        &files,
        &CompileInputs::new(),
    );
    let graph = lowered.graph.expect("a graph");
    let table = json!({ "gpt-5.6-sol": ["anthropic:claude-sonnet-5"] });
    assert_eq!(node(&graph, "start").step.config["fallbacks"], table);
    assert_eq!(node(&graph, "a").step.config["fallbacks"], table);
    assert!(
        node(&graph, "exit").step.config.get("fallbacks").is_none(),
        "only `start` checks the table"
    );
}

#[test]
fn the_bundle_root_is_the_parent_of_dot_fabro() {
    let base = env::temp_dir().join(format!("petri-fabro-root-{}", process::id()));
    let inside = base.join(".fabro/workflows/one");
    fs::create_dir_all(&inside).expect("create the bundle");
    fs::create_dir_all(base.join("docs")).expect("create docs");
    let frontend = Fabro::new();
    assert_eq!(
        frontend.repo_root(&inside.join("workflow.fabro")),
        base,
        "a file inside the bundle belongs to the bundle's parent"
    );
    assert_eq!(frontend.repo_root(&base.join("docs/demo.fabro")), base);
    let loose = env::temp_dir().join(format!("petri-fabro-loose-{}", process::id()));
    fs::create_dir_all(&loose).expect("create a dir with no bundle");
    assert_eq!(
        frontend.repo_root(&loose.join("w.fabro")),
        loose,
        "no bundle: the file's own directory"
    );
    let _ = fs::remove_dir_all(&base);
    let _ = fs::remove_dir_all(&loose);
}

#[test]
fn an_unparseable_workflow_toml_that_configures_hooks_is_an_error() {
    let files = files(&[(
        "wf/workflow.toml",
        "[[run.hooks]]\nevent = \"stage_start\"\nscript = \"sed 's/\\(x\\)/y/'\"\n",
    )]);
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"
            a [prompt="x"]
            start -> a -> exit
        "#),
        &files,
        &CompileInputs::new(),
    );
    let codes: Vec<String> = lowered
        .diagnostics
        .iter()
        .map(|d| d.code.to_string())
        .collect();
    assert!(
        codes.contains(&"fabro.settings.toml".to_string()),
        "{codes:?}"
    );
    assert!(
        lowered.graph.is_none(),
        "a hook that cannot be read is never skipped silently"
    );
    // Invalid settings are rejected even without hooks; they cannot hide removed
    // fields.
    let plain = self::files(&[("wf/workflow.toml", "[run]\ngoal = \"bad \\( escape\"\n")]);
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"
            a [prompt="x"]
            start -> a -> exit
        "#),
        &plain,
        &CompileInputs::new(),
    );
    assert!(lowered.graph.is_none(), "{:?}", lowered.diagnostics);
    assert!(
        lowered
            .diagnostics
            .iter()
            .any(|d| d.code == "fabro.settings.toml")
    );
}

#[test]
fn hooks_load_from_every_layer_and_merge_by_id() {
    let files = files(&[
        (
            ".fabro/project.toml",
            "[[run.hooks]]\nid = \"guard\"\nevent = \"stage_start\"\nscript = \"project-guard\"\n\
             [[run.hooks]]\nevent = \"run_complete\"\nurl = \"https://example.test/done\"\n",
        ),
        (
            "wf/workflow.toml",
            "[[run.hooks]]\nid = \"guard\"\nevent = \"stage_start\"\nscript = \"workflow-guard\"\nmatcher = \"^agent$\"\n\
             [[run.hooks]]\nevent = \"checkpoint_saved\"\nscript = \"never\"\n",
        ),
    ]);
    let inputs = CompileInputs::new().with_var(
        SETTINGS_HOOKS_VAR,
        "[[run.hooks]]\nevent = \"run_start\"\nscript = \"user-start\"\nsandbox = false\n",
    );
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"
            a [prompt="x"]
            start -> a -> exit
        "#),
        &files,
        &inputs,
    );
    let codes: Vec<String> = lowered
        .diagnostics
        .iter()
        .map(|d| d.code.to_string())
        .collect();
    assert!(
        codes.contains(&"fabro.hooks.checkpoint_saved".to_string()),
        "{codes:?}"
    );
    assert!(lowered.diagnostics.errors().count() == 0, "{codes:?}");
    let graph = lowered.graph.expect("lowers");
    let hooks = graph.params["attractor.hooks"]
        .as_array()
        .expect("hook list")
        .clone();
    let summary: Vec<(String, String, String)> = hooks
        .iter()
        .map(|h| {
            (
                h["event"].as_str().unwrap_or("?").to_owned(),
                h["command"]
                    .as_str()
                    .or(h["url"].as_str())
                    .unwrap_or("?")
                    .to_owned(),
                h["source"].as_str().unwrap_or("?").to_owned(),
            )
        })
        .collect();
    assert_eq!(summary, vec![
        (
            "run_start".into(),
            "user-start".into(),
            "settings.toml".into()
        ),
        (
            "stage_start".into(),
            "workflow-guard".into(),
            "wf/workflow.toml".into()
        ),
        (
            "run_complete".into(),
            "https://example.test/done".into(),
            ".fabro/project.toml".into()
        ),
        (
            "checkpoint_saved".into(),
            "never".into(),
            "wf/workflow.toml".into()
        ),
    ]);
    assert_eq!(hooks[1]["matcher"], json!("^agent$"));
    assert_eq!(hooks[0]["sandbox"], json!(false));
}

/// `[run.agent.mcps]` from the three settings layers lands on every agent
/// node (never on a prompt node), merged by name with the higher layer
/// winning, interpolated, with secrets as `$secret` references; a nested
/// workflow's agents inherit the parent's servers.
#[test]
fn mcps_lower_onto_agent_nodes_and_into_nested_workflows() {
    let files = files(&[
        (
            "wf/workflow.toml",
            "[run.agent.mcps.notes]\ntype = \"stdio\"\ncommand = [\"srv\", \"{{ inputs.root }}\"]\nenv = { TOKEN = \"{{ secrets.NOTES }}\" }\ntool_timeout = \"90s\"\n[run.agent.mcps.gone]\ntype = \"http\"\nurl = \"http://gone\"\nenabled = false\n",
        ),
        (
            ".fabro/project.toml",
            "[run.agent.mcps.notes]\ntype = \"http\"\nurl = \"http://low\"\n[run.agent.mcps.gone]\ntype = \"http\"\nurl = \"http://gone\"\n",
        ),
        (
            "wf/child.fabro",
            "digraph C { start [shape=Mdiamond] exit [shape=Msquare] inner [prompt=\"x\"] start -> inner -> exit }",
        ),
    ]);
    let inputs = CompileInputs::new().with_input("root", "/srv").with_var(
        SETTINGS_HOOKS_VAR,
        "[run.agent.mcps.user]\ntype = \"http\"\nurl = \"http://user\"\n",
    );
    let lowered = load(
        "wf/w.fabro",
        &dot(r#"
            graph [backend="api", default_model="m"]
            a [prompt="a"]
            p [shape=tab, prompt="p"]
            child [shape=house, stack.child_workflow="child.fabro"]
            start -> a -> p -> child -> exit
        "#),
        &files,
        &inputs,
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let graph = lowered.graph.expect("graph");
    let mcps = &node(&graph, "a").step.config["mcps"];
    let names: Vec<&str> = mcps
        .as_array()
        .expect("a list")
        .iter()
        .map(|s| s["name"].as_str().expect("name"))
        .collect();
    assert_eq!(names, ["notes", "user"], "merged by name, `gone` disabled");
    assert_eq!(mcps[0]["transport"]["type"], json!("stdio"));
    assert_eq!(
        mcps[0]["transport"]["command"],
        json!(["srv", "/srv"]),
        "the workflow layer wins and interpolates"
    );
    assert_eq!(
        mcps[0]["transport"]["env"]["TOKEN"],
        json!({"$secret": "NOTES"})
    );
    assert_eq!(mcps[0]["tool_timeout_ms"], json!(90_000));
    assert_eq!(mcps[0]["startup_timeout_ms"], json!(10_000));
    assert_eq!(mcps[0]["source"], json!("wf/workflow.toml"));
    assert_eq!(mcps[1]["transport"]["url"], json!("http://user"));
    assert!(
        node(&graph, "p").step.config.get("mcps").is_none(),
        "a prompt node has no tools"
    );
    let child = lowered.children.first().expect("the child graph");
    let inner = child
        .body
        .nodes
        .iter()
        .find(|n| n.name == "inner")
        .expect("inner");
    assert_eq!(
        inner.step.config["mcps"].as_array().map(Vec::len),
        Some(2),
        "the nested workflow inherits the servers"
    );
}

/// `[run.agent] skills` names extra skill directories: a Petri extension
/// Fabro refuses, so it warns, and it reaches agent nodes (not prompt
/// nodes) as `skill_dirs`. A value that is not a list of paths is refused.
#[test]
fn run_agent_skills_is_a_warned_extension() {
    let lowered = |toml: &str| {
        let files = files(&[("wf/workflow.toml", toml)]);
        load(
            "wf/workflow.fabro",
            &dot(r#"
                a [prompt="Work."]
                p [shape=tab, prompt="Summarize."]
                start -> a -> p -> exit
            "#),
            &files,
            &CompileInputs::new(),
        )
    };
    let good =
        lowered("_version = 1\n[run.agent]\nskills = [\"own/skills\", \"/shared/skills\"]\n");
    let codes: Vec<String> = good
        .diagnostics
        .iter()
        .map(|d| d.code.to_string())
        .collect();
    assert_eq!(codes, ["fabro.petri_extension"], "{:?}", good.diagnostics);
    let graph = good.graph.expect("lowers");
    let config = |name: &str| {
        graph
            .body
            .nodes
            .iter()
            .find(|n| n.name == name)
            .expect("node")
            .step
            .config
            .clone()
    };
    assert_eq!(
        config("a")["skill_dirs"],
        serde_json::json!(["own/skills", "/shared/skills"])
    );
    assert!(
        config("p").get("skill_dirs").is_none(),
        "a prompt node has no tools, so no skills"
    );
    let none = lowered("_version = 1\n[run.agent]\nskills = []\n");
    assert!(
        none.diagnostics.iter().next().is_none(),
        "{:?}",
        none.diagnostics
    );
    for bad in [
        "[run.agent]\nskills = { enabled = true }\n",
        "[run.agent]\nskills = [\"\"]\n",
        "[run.agent]\nskills = [1]\n",
    ] {
        let refused = lowered(bad);
        let codes: Vec<String> = refused
            .diagnostics
            .iter()
            .map(|d| d.code.to_string())
            .collect();
        assert_eq!(
            codes,
            ["unsupported.workflow_toml.run.agent.skills"],
            "{bad}: {:?}",
            refused.diagnostics
        );
    }
}

/// Every agent node carries the reference sub-agent configuration (on,
/// Pebble's open-session bound); a prompt node, which runs no tools, does
/// not; and the `[run.agent] subagents` key stays refused as Fabro refuses
/// it, with a hint that says the tools are always on.
#[test]
fn agent_nodes_carry_the_reference_subagent_configuration() {
    use frontend_attractor::subagents::{CONFIG_KEY, DEFAULT_MAX_OPEN_SESSIONS, SubagentConfig};
    let graph = lower_ok(&dot(r#"
        graph [backend="api", default_model="test/model"]
        agent [prompt="delegate"]
        ask [shape=tab, prompt="summarize"]
        start -> agent -> ask -> exit
    "#));
    let agent = &node(&graph, "agent").step.config;
    let read: SubagentConfig =
        serde_json::from_value(agent[CONFIG_KEY].clone()).expect("the configuration reads");
    assert_eq!(read, SubagentConfig::reference());
    assert!(read.enabled);
    assert_eq!(read.max_open_sessions, DEFAULT_MAX_OPEN_SESSIONS);
    assert!(
        node(&graph, "ask").step.config.get(CONFIG_KEY).is_none(),
        "a prompt node runs no tools"
    );

    let files = files(&[(
        "wf/workflow.toml",
        "[run.agent]\nsubagents = { enabled = false }\n",
    )]);
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"
            a [shape=parallelogram, script="true"]
            start -> a -> exit
        "#),
        &files,
        &CompileInputs::new(),
    );
    let refusal = lowered
        .diagnostics
        .iter()
        .find(|d| d.code.as_str() == "unsupported.workflow_toml.key")
        .expect("the key is refused");
    assert!(refusal.is_error());
    assert!(
        refusal.message.contains("run.agent.subagents")
            && refusal
                .message
                .contains("always available to native agents"),
        "{}",
        refusal.message
    );
}

/// `[run.clone]` lowers onto the launch parameter with Fabro's defaults
/// (enabled, 100 commits), the repository the host bound rides beside it,
/// and the root `start` stage reads the same entry as its `checkout`.
#[test]
fn run_clone_lands_on_the_launch_param_with_the_bound_repository() {
    let lowered = load(
        "wf/workflow.fabro",
        &dot("c [shape=parallelogram, script=\"true\"]\nstart -> c -> exit"),
        &files(&[("wf/workflow.toml", "_version = 1\n")]),
        &CompileInputs::new(),
    );
    let graph = lowered.graph.expect("lowers");
    assert_eq!(
        graph.params["fabro.launch"]["clone"],
        json!({ "enabled": true, "depth": 100, "repository": null }),
        "Fabro's defaults, no repository when the host bound none"
    );
    assert_eq!(
        node(&graph, "start").step.config["checkout"],
        json!({ "enabled": true, "depth": 100, "repository": null }),
        "the start stage carries the same clone settings as its checkout"
    );

    let lowered = load(
        "wf/workflow.fabro",
        &dot("c [shape=parallelogram, script=\"true\"]\nstart -> c -> exit"),
        &files(&[(
            "wf/workflow.toml",
            "_version = 1\n[run.clone]\nenabled = false\ndepth = 0\n",
        )]),
        &CompileInputs::new().with_var(frontend::REPOSITORY_VAR, "/srv/repo"),
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    assert!(
        !lowered
            .diagnostics
            .iter()
            .any(|d| d.code.as_str() == "ignored.workflow_toml.run.clone"),
        "[run.clone] is applied, not ignored"
    );
    let graph = lowered.graph.expect("lowers");
    assert_eq!(
        graph.params["fabro.launch"]["clone"],
        json!({ "enabled": false, "depth": 0, "repository": "/srv/repo" })
    );

    let lowered = load(
        "wf/workflow.fabro",
        &dot("c [shape=parallelogram, script=\"true\"]\nstart -> c -> exit"),
        &files(&[(
            "wf/workflow.toml",
            "_version = 1\n[run.clone]\nmirror = true\n",
        )]),
        &CompileInputs::new(),
    );
    assert!(
        lowered
            .diagnostics
            .iter()
            .any(|d| d.code.as_str() == "unsupported.workflow_toml.key"),
        "a key Fabro's clone table refuses is refused: {:?}",
        lowered.diagnostics
    );
}

/// `[run.model]` from the settings and project layers fills what
/// `workflow.toml` left unset, in Fabro's order: workflow over project over
/// settings.
#[test]
fn run_model_defaults_come_from_the_project_and_settings_layers() {
    let layered = files(&[
        (
            ".fabro/project.toml",
            "_version = 1\n[run.model]\nname = \"project-model\"\n[run.model.controls]\nreasoning_effort = \"low\"\n",
        ),
        (
            "wf/workflow.toml",
            "_version = 1\n[run.model.controls]\nreasoning_effort = \"high\"\n",
        ),
    ]);
    let inputs = CompileInputs::new().with_var(
        SETTINGS_HOOKS_VAR,
        "[run.model]\nprovider = \"openai\"\nname = \"settings-model\"\n[run.model.controls]\nspeed = \"fast\"\n",
    );
    let lowered = load(
        "wf/workflow.fabro",
        &dot("a [prompt=\"x\"]\nstart -> a -> exit"),
        &layered,
        &inputs,
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let graph = lowered.graph.expect("lowers");
    let config = &node(&graph, "a").step.config;
    assert_eq!(
        config["model"],
        json!("project-model"),
        "project over settings"
    );
    assert_eq!(
        config["provider"],
        json!("openai"),
        "settings fills what no layer above set"
    );
    assert_eq!(
        config["reasoning_effort"],
        json!("high"),
        "workflow over project"
    );
    assert_eq!(config["speed"], json!("fast"));

    // A bundle that declares no model at all takes the settings layer's.
    let lowered = load(
        "wf/workflow.fabro",
        &dot("a [prompt=\"x\"]\nstart -> a -> exit"),
        &files(&[("wf/workflow.toml", "_version = 1\n")]),
        &CompileInputs::new().with_var(
            SETTINGS_HOOKS_VAR,
            "[run.model]\nprovider = \"anthropic\"\nname = \"claude-sonnet-5\"\n",
        ),
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let graph = lowered.graph.expect("lowers");
    let config = &node(&graph, "a").step.config;
    assert_eq!(config["model"], json!("claude-sonnet-5"));
    assert_eq!(config["provider"], json!("anthropic"));
}

fn lower_model(workflow_toml: &str, body: &str, inputs: &CompileInputs) -> ir::Graph {
    let lowered = load(
        "wf/workflow.fabro",
        &dot(body),
        &files(&[("wf/workflow.toml", workflow_toml)]),
        inputs,
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    lowered.graph.expect("lowers")
}

/// What the launch asks for (`petri run --model`, `--provider`, bound as the
/// `petri.launch_*` compile variables) overrides the graph's defaults and
/// `[run.model]`, each on its own, on agent and prompt nodes alike. A node's
/// own model and a stylesheet rule keep theirs. The launch parameter records
/// the launch as given.
#[test]
fn the_launch_model_overrides_the_defaults_but_not_the_node() {
    let body = r##"
        graph [default_model="graph-model", default_provider="graph-provider",
               model_stylesheet="#styled { model: styled-model; provider: styled-provider; }"]
        agent [prompt="x"]
        prompt [shape=tab, prompt="x"]
        explicit [prompt="x", model="node-model", provider="node-provider"]
        styled [prompt="x"]
        start -> agent -> prompt -> explicit -> styled -> exit
    "##;
    let workflow_toml = "[run.model]\nname = \"file-model\"\nprovider = \"file-provider\"\n";
    for (model, provider, expected_model, expected_provider) in [
        (
            "launch-model",
            "launch-provider",
            "launch-model",
            "launch-provider",
        ),
        ("launch-model", "", "launch-model", "graph-provider"),
        ("", "launch-provider", "graph-model", "launch-provider"),
        (" ", "\t", "graph-model", "graph-provider"),
    ] {
        let inputs = CompileInputs::new()
            .with_var(frontend::LAUNCH_MODEL_VAR, model)
            .with_var(frontend::LAUNCH_PROVIDER_VAR, provider);
        let graph = lower_model(workflow_toml, body, &inputs);
        for id in ["agent", "prompt"] {
            let config = &node(&graph, id).step.config;
            assert_eq!(config["model"], json!(expected_model), "{id}");
            assert_eq!(config["provider"], json!(expected_provider), "{id}");
        }
        let explicit = &node(&graph, "explicit").step.config;
        assert_eq!(explicit["model"], json!("node-model"));
        assert_eq!(explicit["provider"], json!("node-provider"));
        let styled = &node(&graph, "styled").step.config;
        assert_eq!(styled["model"], json!("styled-model"));
        assert_eq!(styled["provider"], json!("styled-provider"));
        let given = |text: &'static str| (!text.trim().is_empty()).then_some(text);
        assert_eq!(
            graph.params["fabro.launch"]["model"],
            json!(given(model)),
            "the launch parameter records the launch as given"
        );
        assert_eq!(
            graph.params["fabro.launch"]["provider"],
            json!(given(provider))
        );
    }

    // With no graph defaults, each half replaces its `[run.model]` field
    // and keeps the other.
    for (variable, value, model, provider) in [
        (
            frontend::LAUNCH_MODEL_VAR,
            "launch-model",
            "launch-model",
            "file-provider",
        ),
        (
            frontend::LAUNCH_PROVIDER_VAR,
            "launch-provider",
            "file-model",
            "launch-provider",
        ),
    ] {
        let graph = lower_model(
            workflow_toml,
            "agent [prompt=\"x\"]; start -> agent -> exit",
            &CompileInputs::new().with_var(variable, value),
        );
        let config = &node(&graph, "agent").step.config;
        assert_eq!(config["model"], json!(model));
        assert_eq!(config["provider"], json!(provider));
    }

    // A provider alone, where nothing names a model: the node carries the
    // provider and no model; the runner picks the provider's default model
    // from its catalog.
    let graph = lower_model(
        "_version = 1\n",
        "a [prompt=\"x\"]\nstart -> a -> exit",
        &CompileInputs::new().with_var(frontend::LAUNCH_PROVIDER_VAR, "openai"),
    );
    let config = &node(&graph, "a").step.config;
    assert_eq!(config.get("model"), None, "{config}");
    assert_eq!(config["provider"], json!("openai"));
}

/// A node that names its own model, by attribute or stylesheet rule, keeps
/// the launch's provider off it: its provider comes from the node and the
/// defaults, so the launch never pairs its provider with a model it did not
/// choose.
#[test]
fn a_node_that_names_its_model_keeps_the_launch_provider_off_it() {
    let graph = lower_model(
        "_version = 1\n",
        r##"
            graph [default_provider="graph-provider",
                   model_stylesheet="#styled { model: styled-model; }"]
            named [prompt="x", model="node-model"]
            styled [prompt="x"]
            other [prompt="x"]
            start -> named -> styled -> other -> exit
        "##,
        &CompileInputs::new()
            .with_var(frontend::LAUNCH_MODEL_VAR, "launch-model")
            .with_var(frontend::LAUNCH_PROVIDER_VAR, "launch-provider"),
    );
    for (id, model) in [("named", "node-model"), ("styled", "styled-model")] {
        let config = &node(&graph, id).step.config;
        assert_eq!(config["model"], json!(model), "{id}");
        assert_eq!(config["provider"], json!("graph-provider"), "{id}");
    }
    let other = &node(&graph, "other").step.config;
    assert_eq!(other["model"], json!("launch-model"));
    assert_eq!(other["provider"], json!("launch-provider"));
}

/// A nested workflow's nodes take the launch's model choice too, over the
/// child graph's own defaults.
#[test]
fn the_launch_model_reaches_nested_workflows() {
    let lowered = load(
        "wf/workflow.fabro",
        &dot(r#"child [shape=house, stack.child_workflow="child.fabro"]; start -> child -> exit"#),
        &files(&[(
            "wf/child.fabro",
            r#"digraph C {
                graph [default_model="child-model", default_provider="child-provider"]
                start [shape=Mdiamond] exit [shape=Msquare]
                inner [prompt="x"]
                named [prompt="x", model="node-model"]
                start -> inner -> named -> exit
            }"#,
        )]),
        &CompileInputs::new()
            .with_var(frontend::LAUNCH_MODEL_VAR, "launch-model")
            .with_var(frontend::LAUNCH_PROVIDER_VAR, "launch-provider"),
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let child = lowered.children.first().expect("the child graph");
    let config = |name: &str| {
        &child
            .body
            .nodes
            .iter()
            .find(|n| n.name == name)
            .unwrap_or_else(|| panic!("{name}"))
            .step
            .config
    };
    assert_eq!(config("inner")["model"], json!("launch-model"));
    assert_eq!(config("inner")["provider"], json!("launch-provider"));
    assert_eq!(config("named")["model"], json!("node-model"));
    assert_eq!(config("named")["provider"], json!("child-provider"));
}

/// The host's default (`petri.default_model`, `petri.default_provider`, such
/// as a server's catalog default) sits below every other layer: a node's own
/// attribute, the graph's `default_model`, then `[run.model]` all beat it, and
/// it fills only what none of them set. The launch parameter records it as
/// given.
#[test]
fn the_host_default_model_sits_below_every_layer() {
    let default = CompileInputs::new()
        .with_var(frontend::DEFAULT_MODEL_VAR, "default-model")
        .with_var(frontend::DEFAULT_PROVIDER_VAR, "default-provider");

    // The node's attribute, then `[run.model]`, beat the default.
    let graph = lower_model(
        "_version = 1\n[run.model]\nname = \"wf-model\"\n",
        "a [prompt=\"x\", model=\"node-model\"]\nb [prompt=\"x\"]\nstart -> a -> b -> exit",
        &default,
    );
    assert_eq!(node(&graph, "a").step.config["model"], json!("node-model"));
    assert_eq!(node(&graph, "b").step.config["model"], json!("wf-model"));
    assert_eq!(
        node(&graph, "b").step.config["provider"],
        json!("default-provider"),
        "the default fills the provider no layer set"
    );
    assert_eq!(
        graph.params["fabro.launch"]["default_model"],
        json!("default-model")
    );
    assert_eq!(
        graph.params["fabro.launch"]["default_provider"],
        json!("default-provider")
    );
    assert_eq!(graph.params["fabro.launch"]["model"], json!(null));

    // The graph's `default_model` beats the default.
    let graph = lower_model(
        "_version = 1\n",
        "graph [default_model=\"graph-model\"]\na [prompt=\"x\"]\nstart -> a -> exit",
        &default,
    );
    assert_eq!(node(&graph, "a").step.config["model"], json!("graph-model"));

    // Nothing else named a model: the default applies.
    let graph = lower_model(
        "_version = 1\n",
        "a [prompt=\"x\"]\nstart -> a -> exit",
        &default,
    );
    let config = &node(&graph, "a").step.config;
    assert_eq!(config["model"], json!("default-model"));
    assert_eq!(config["provider"], json!("default-provider"));

    // The launch beats the default.
    let graph = lower_model(
        "_version = 1\n",
        "a [prompt=\"x\"]\nstart -> a -> exit",
        &default
            .clone()
            .with_var(frontend::LAUNCH_MODEL_VAR, "launch-model"),
    );
    let config = &node(&graph, "a").step.config;
    assert_eq!(config["model"], json!("launch-model"));
    assert_eq!(config["provider"], json!("default-provider"));

    // Neither: the parameter says so, and the node names nothing.
    let graph = lower_model(
        "_version = 1\n",
        "a [prompt=\"x\"]\nstart -> a -> exit",
        &CompileInputs::new(),
    );
    assert_eq!(node(&graph, "a").step.config.get("model"), None);
    for key in ["model", "provider", "default_model", "default_provider"] {
        assert_eq!(graph.params["fabro.launch"][key], json!(null), "{key}");
    }
}

/// `[environments.<id>]` and `[run.environment]` come from every settings
/// layer: a bundle names an environment only the host's layer declares (a
/// Fabro server's catalog), a bundle with no `[run.environment]` takes the
/// host's selection, the bundle's keys win over the project's over the
/// host's key by key, and every diagnostic names the layer its setting came
/// from.
#[test]
fn environments_come_from_every_layer_and_the_bundle_wins() {
    let host = "[run.environment]\nid = \"docker-small\"\n\
                [environments.docker-small]\nprovider = \"docker\"\n\
                [environments.docker-small.image]\ndocker = \"catalog/runner:1\"\n\
                [environments.docker-small.env]\nFROM = \"catalog\"\nSHARED = \"catalog\"\n\
                [environments.docker-small.lifecycle]\npreserve = false\n\
                [environments.local]\nprovider = \"local\"\n\
                [environments.local.image]\ndocker = \"catalog/host:1\"\n";
    let inputs = CompileInputs::new().with_var(SETTINGS_HOOKS_VAR, host);
    let lower = |files: &dyn frontend::FileSource| {
        let lowered = load("wf/w.fabro", &dot("start -> exit"), files, &inputs);
        assert!(
            !lowered.diagnostics.has_errors(),
            "{:?}",
            lowered.diagnostics
        );
        let files: Vec<(String, String)> = lowered
            .diagnostics
            .iter()
            .map(|d| (d.code.to_string(), d.span.file.to_string()))
            .collect();
        (lowered.graph.expect("lowers"), files)
    };

    // The bundle names the host's environment and declares none itself.
    let (graph, diagnostics) = lower(&files(&[(
        "wf/workflow.toml",
        "[run.environment]\nid = \"docker-small\"\n",
    )]));
    let environment = &graph.params["fabro.environment"];
    assert_eq!(environment["id"], json!("docker-small"));
    assert_eq!(environment["provider"], json!("docker"));
    assert_eq!(environment["image"], json!("catalog/runner:1"));
    assert_eq!(environment["env"]["FROM"], json!("catalog"));
    assert_eq!(
        Fabro::new()
            .launch_settings(&graph)
            .sandbox_backend
            .as_deref(),
        Some("docker")
    );
    assert!(
        matches!(&graph.scopes[0].runtime.target, ir::RuntimeTarget::Container { image, .. } if image == "catalog/runner:1"),
        "{:?}",
        graph.scopes[0].runtime.target
    );
    assert!(
        diagnostics.is_empty(),
        "the host's `lifecycle` is the platform's key, known and silent: {diagnostics:?}"
    );

    // A bundle with no `workflow.toml` at all runs in the host's selection.
    let (graph, _) = lower(&frontend::NoFiles);
    assert_eq!(
        graph.params["fabro.environment"]["id"],
        json!("docker-small")
    );

    // Key by key: the bundle over the project over the host.
    let (graph, _) = lower(&files(&[
        (
            ".fabro/project.toml",
            "[environments.docker-small.image]\ndocker = \"project/runner:2\"\n\
             [environments.docker-small.env]\nSHARED = \"project\"\n",
        ),
        (
            "wf/workflow.toml",
            "[run.environment]\nid = \"docker-small\"\n\
             [environments.docker-small.env]\nSHARED = \"bundle\"\nOWN = \"bundle\"\n",
        ),
    ]));
    let environment = &graph.params["fabro.environment"];
    assert_eq!(environment["image"], json!("project/runner:2"));
    assert_eq!(
        environment["env"],
        json!({ "FROM": "catalog", "SHARED": "bundle", "OWN": "bundle" })
    );
    let (graph, _) = lower(&files(&[(
        "wf/workflow.toml",
        "[run.environment]\nid = \"docker-small\"\n\
         [environments.docker-small.image]\ndocker = \"bundle/runner:3\"\n",
    )]));
    assert_eq!(
        graph.params["fabro.environment"]["image"],
        json!("bundle/runner:3")
    );

    // Refusals name the layer the offending setting came from.
    let refused = |files: &dyn frontend::FileSource| {
        load("wf/w.fabro", &dot("start -> exit"), files, &inputs)
            .diagnostics
            .iter()
            .filter(|d| d.code.starts_with("unsupported."))
            .map(|d| (d.code.to_string(), d.span.file.to_string()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        refused(&files(&[(
            "wf/workflow.toml",
            "[run.environment]\nid = \"nowhere\"\n"
        )])),
        [(
            "unsupported.workflow_toml.run.environment".to_string(),
            "wf/workflow.toml".to_string()
        )],
        "an id no layer declares"
    );
    // The host's image on a local environment is ignored, as Fabro ignores
    // it on the host, and the warning names the layer that set it.
    let lowered = load(
        "wf/w.fabro",
        &dot("start -> exit"),
        &files(&[("wf/workflow.toml", "[run.environment]\nid = \"local\"\n")]),
        &inputs,
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let warnings: Vec<(String, String)> = lowered
        .diagnostics
        .iter()
        .map(|d| (d.code.to_string(), d.span.file.to_string()))
        .collect();
    assert_eq!(warnings, [(
        "ignored.workflow_toml.environments.local.image".to_string(),
        "settings.toml".to_string()
    )]);
    assert_eq!(
        lowered.graph.expect("lowers").params["fabro.environment"]["image"],
        json!(null)
    );
}

/// Fabro's platform-only environment keys are known in every layer and
/// warn nothing: a project layer like the Fabro repository's own, which
/// declares a Daytona environment with a Dockerfile, a lifecycle and
/// labels, lowers clean. A key neither Petri nor Fabro's table accepts
/// still warns, against the layer that set it.
#[test]
fn platform_environment_keys_are_known_and_unknown_ones_warn() {
    let project = "[run.environment]\nid = \"fabro-dev\"\n\
                   [environments.fabro-dev]\nprovider = \"daytona\"\n\
                   [environments.fabro-dev.image]\ndockerfile = { path = \"Dockerfile\" }\n\
                   [environments.fabro-dev.resources]\ncpu = 8\nmemory = \"16GB\"\n\
                   [environments.fabro-dev.lifecycle]\nauto_stop = \"30m\"\n\
                   [environments.fabro-dev.labels]\nrepo = \"fabro-sh/fabro\"\n";
    let lower = |project: &str, workflow: &str| {
        let lowered = load(
            "wf/w.fabro",
            &dot("start -> exit"),
            &files(&[
                (".fabro/project.toml", project),
                ("wf/workflow.toml", workflow),
            ]),
            &CompileInputs::new(),
        );
        let diagnostics: Vec<(String, String)> = lowered
            .diagnostics
            .iter()
            .map(|d| (d.code.to_string(), d.span.file.to_string()))
            .collect();
        (lowered.graph.expect("lowers"), diagnostics)
    };

    let (graph, diagnostics) = lower(project, "");
    assert!(
        diagnostics.is_empty(),
        "the platform's keys are known and silent: {diagnostics:?}"
    );
    let environment = &graph.params["fabro.environment"];
    assert_eq!(environment["id"], json!("fabro-dev"));
    assert_eq!(environment["provider"], json!("daytona"));
    assert_eq!(graph.params["fabro.launch"]["cpu_cores"], json!(8));

    // The same keys on an environment no run selects, and `cwd` and
    // `network` on the selected one, are as silent.
    let with_cwd = project.replacen(
        "provider = \"daytona\"\n",
        "provider = \"daytona\"\ncwd = \"/work\"\n",
        1,
    );
    let (_, diagnostics) = lower(
        &format!(
            "{with_cwd}[environments.fabro-dev.network]\nmode = \"block\"\n\
             [environments.other]\nprovider = \"docker\"\n\
             [environments.other.lifecycle]\npreserve = true\n"
        ),
        "",
    );
    assert!(diagnostics.is_empty(), "{diagnostics:?}");

    // A key outside Fabro's table warns, naming the layer, in every layer
    // and on every environment; the graph still lowers.
    let (_, diagnostics) = lower(
        &format!("{project}[environments.other]\nprovider = \"docker\"\nprovisioner = \"x\"\n"),
        "[environments.fabro-dev]\nimage_pull = \"always\"\n\
         [run.environment]\nid = \"fabro-dev\"\nlabel = \"y\"\n",
    );
    assert_eq!(diagnostics, [
        (
            "ignored.workflow_toml.environments.fabro-dev.image_pull".to_string(),
            "wf/workflow.toml".to_string()
        ),
        (
            "ignored.workflow_toml.environments.other.provisioner".to_string(),
            ".fabro/project.toml".to_string()
        ),
        (
            "ignored.workflow_toml.run.environment.label".to_string(),
            "wf/workflow.toml".to_string()
        ),
    ]);
}

/// The launch's environment (`petri run --environment`, the
/// `petri.launch_environment` variable) selects the id over every layer's
/// `[run.environment]`, as `fabro run --environment` does: a bundle whose
/// project file selects one environment runs in the launch's; a bundle with
/// no `[run.environment]` anywhere runs in it too; an id no layer declares
/// is refused.
#[test]
fn the_launch_environment_wins_over_every_layer() {
    let host = "[environments.local]\nprovider = \"local\"\n\
                [environments.big]\nprovider = \"daytona\"\n\
                [environments.big.resources]\ncpu = 8\n";
    let files = files(&[(".fabro/project.toml", "[run.environment]\nid = \"big\"\n")]);
    let launch = |id: &str| {
        CompileInputs::new()
            .with_var(SETTINGS_HOOKS_VAR, host)
            .with_var(frontend::LAUNCH_ENVIRONMENT_VAR, id)
    };
    let lowered = load(
        "wf/w.fabro",
        &dot("start -> exit"),
        &files,
        &launch("local"),
    );
    assert!(
        !lowered.diagnostics.has_errors(),
        "{:?}",
        lowered.diagnostics
    );
    let graph = lowered.graph.expect("lowers");
    assert_eq!(graph.params["fabro.environment"]["id"], json!("local"));
    assert_eq!(
        Fabro::new()
            .launch_settings(&graph)
            .sandbox_backend
            .as_deref(),
        Some("host")
    );
    // Without the launch, the project's selection stands.
    let graph = lower_ok_with(
        &dot("start -> exit"),
        &files,
        &CompileInputs::new().with_var(SETTINGS_HOOKS_VAR, host),
    );
    assert_eq!(graph.params["fabro.environment"]["id"], json!("big"));
    assert_eq!(graph.params["fabro.launch"]["cpu_cores"], json!(8));
    // No `[run.environment]` anywhere: the launch alone selects.
    let graph = lower_ok_with(&dot("start -> exit"), &frontend::NoFiles, &launch("big"));
    assert_eq!(graph.params["fabro.environment"]["id"], json!("big"));
    // An id no layer declares.
    let codes: Vec<String> = load(
        "wf/w.fabro",
        &dot("start -> exit"),
        &files,
        &launch("nowhere"),
    )
    .diagnostics
    .iter()
    .map(|d| d.code.to_string())
    .collect();
    assert_eq!(codes, ["unsupported.workflow_toml.run.environment"]);
}

/// One rule for the run goal, as Fabro's run materialization orders it: the
/// launch's goal (`petri run --goal`, the `petri.launch_goal` variable) over
/// `[run] goal` over the graph's own `goal` attribute, which is the default.
/// The goal that wins is the one `Graph.params["goal"]`, every stage's
/// config and `{{ goal }}` see, and both settings forms render as the
/// graph's does.
#[test]
fn the_run_goal_overrides_the_graphs_goal_and_the_launch_overrides_both() {
    let workflow = |graph_attrs: &str| {
        dot(&format!(
            r#"
            {graph_attrs}
            a [prompt="Toward: {{{{ goal }}}}"]
            start -> a -> exit
        "#
        ))
    };
    let with_settings = files(&[(
        "wf/workflow.toml",
        "[run]\ngoal = \"Settings {{ inputs.target }}\"\n[run.inputs]\ntarget = \"main\"\n",
    )]);
    let goal_of = |text: &str, files: &dyn frontend::FileSource, inputs: &CompileInputs| {
        let lowered = load("wf/workflow.fabro", text, files, inputs);
        assert!(
            !lowered.diagnostics.has_errors(),
            "{:?}",
            lowered.diagnostics
        );
        let graph = lowered.graph.expect("lowers");
        let stage = &node(&graph, "a").step.config;
        assert_eq!(
            stage["goal"], graph.params["goal"],
            "the stage sees the run's goal"
        );
        assert_eq!(
            stage["prompt"],
            json!(format!(
                "Toward: {}",
                graph.params["goal"].as_str().expect("text")
            )),
            "`{{{{ goal }}}}` renders the run's goal"
        );
        graph.params["goal"].clone()
    };
    let inputs = CompileInputs::new().with_input("target", "main");
    let launch = |goal: &str| inputs.clone().with_var(frontend::LAUNCH_GOAL_VAR, goal);

    // The graph alone: its own goal, rendered.
    assert_eq!(
        goal_of(
            &workflow("graph [goal=\"Graph {{ inputs.target }}\"]"),
            &frontend::NoFiles,
            &inputs
        ),
        json!("Graph main")
    );
    // `[run] goal` alone: the settings' goal.
    assert_eq!(
        goal_of(&workflow(""), &with_settings, &CompileInputs::new()),
        json!("Settings main")
    );
    // Both: the settings' goal replaces the graph's.
    assert_eq!(
        goal_of(
            &workflow("graph [goal=\"Graph {{ inputs.target }}\"]"),
            &with_settings,
            &CompileInputs::new()
        ),
        json!("Settings main")
    );
    // The launch replaces both, and renders like `[run] goal`.
    assert_eq!(
        goal_of(
            &workflow("graph [goal=\"Graph goal\"]"),
            &with_settings,
            &launch("Launch {{ inputs.target }}")
        ),
        json!("Launch main")
    );
    assert_eq!(
        goal_of(
            &workflow("graph [goal=\"Graph goal\"]"),
            &frontend::NoFiles,
            &launch("Launch")
        ),
        json!("Launch")
    );
    // A blank launch goal states none.
    assert_eq!(
        goal_of(
            &workflow("graph [goal=\"Graph goal\"]"),
            &with_settings,
            &launch("  ")
        ),
        json!("Settings main")
    );
}

#[test]
fn workflow_secrets_reach_agent_processes_as_references() {
    for agent in [
        r#"backend="acp", acp.command="agent --acp""#,
        r#"backend="acp", acp.config="{\"command\":\"agent\"}""#,
        r#"backend="api", model="claude-sonnet-5-5""#,
    ] {
        let files = files(&[(
            "wf/workflow.toml",
            "[environments.default]\nprovider = \"local\"\n[run.environment.env]\nTOKEN = \"{{ secrets.REVIEW_TOKEN }}\"\n",
        )]);
        let lowered = load(
            "wf/workflow.fabro",
            &dot(&format!(r#"a [{agent}, prompt="x"]; start -> a -> exit"#)),
            &files,
            &CompileInputs::new(),
        );
        assert!(
            !lowered.diagnostics.has_errors(),
            "{:?}",
            lowered.diagnostics
        );
        let graph = lowered.graph.expect("lowers");
        assert!(!graph.scopes[0].env.contains_key("TOKEN"));
        assert_eq!(
            node(&graph, "a").step.config["env"]["TOKEN"],
            json!({"$secret": "REVIEW_TOKEN"})
        );
    }
}

#[test]
fn acp_node_overrides_replace_the_graph_agent_through_the_fabro_frontend() {
    for (graph_attrs, node_attrs, inherited, overridden) in [
        (
            r#"acp.command="shared-agent""#,
            r#"acp.config="{\"command\":\"review-agent\",\"args\":[\"--strict\"]}""#,
            json!({"command": "shared-agent"}),
            json!({"config": {"command": "review-agent", "args": ["--strict"]}}),
        ),
        (
            r#"acp.config="{\"command\":\"shared-agent\"}""#,
            r#"acp.command="review-agent --strict""#,
            json!({"config": {"command": "shared-agent"}}),
            json!({"command": "review-agent --strict"}),
        ),
    ] {
        let graph = lower_ok(&dot(&format!(
            r#"
            graph [{graph_attrs}]
            plan [backend="acp", prompt="Plan the change"]
            review [backend="acp", prompt="Review the change", {node_attrs}]
            start -> plan -> review -> exit
        "#
        )));
        assert_eq!(node(&graph, "plan").step.config["acp"], inherited);
        assert_eq!(node(&graph, "review").step.config["acp"], overridden);
    }
}

#[test]
fn run_agent_permissions_are_typed_defaults_below_graph_and_stage() {
    let source = dot(
        r#"a [prompt="review"] b [prompt="edit", permissions="read-write"] start -> a -> b -> exit"#,
    );
    let run = files(&[(
        "wf/workflow.toml",
        "[run.agent]\npermissions = 'read-only'\n",
    )]);
    let lowered = load("wf/workflow.fabro", &source, &run, &CompileInputs::new());
    let graph = lowered.graph.expect("valid permissions");
    assert_eq!(node(&graph, "a").step.config["permissions"], "read-only");
    assert_eq!(node(&graph, "b").step.config["permissions"], "read-write");
    let source = source.replace(
        "digraph T {",
        "digraph T { graph [default_permissions=\"full\"]",
    );
    let graph = load("wf/workflow.fabro", &source, &run, &CompileInputs::new())
        .graph
        .expect("graph overrides run");
    assert_eq!(node(&graph, "a").step.config["permissions"], "full");
    for value in ["'readonly'", "true", "1", "[]"] {
        let bad = files(&[(
            "wf/workflow.toml",
            &format!("[run.agent]\npermissions = {value}\n"),
        )]);
        assert!(
            load("wf/workflow.fabro", &source, &bad, &CompileInputs::new())
                .graph
                .is_none()
        );
    }
}

#[test]
fn run_agent_permissions_layer_like_the_model_settings() {
    let source = dot(r#"a [prompt="review"] start -> a -> exit"#);
    let level = |workflow: Option<&str>, project: Option<&str>, host: Option<&str>| {
        let mut pairs = Vec::new();
        let workflow = workflow.map(|v| format!("[run.agent]\npermissions = '{v}'\n"));
        let project = project.map(|v| format!("[run.agent]\npermissions = '{v}'\n"));
        if let Some(text) = &workflow {
            pairs.push(("wf/workflow.toml", text.as_str()));
        }
        if let Some(text) = &project {
            pairs.push((".fabro/project.toml", text.as_str()));
        }
        let mut inputs = CompileInputs::new();
        if let Some(v) = host {
            inputs = inputs.with_var(
                SETTINGS_HOOKS_VAR,
                format!("[run.agent]\npermissions = '{v}'\n"),
            );
        }
        let lowered = load("wf/workflow.fabro", &source, &files(&pairs), &inputs);
        let warnings = lowered
            .diagnostics
            .iter()
            .filter(|d| d.code == "fabro.petri_extension")
            .count();
        let graph = lowered.graph.expect("lowers");
        (
            node(&graph, "a").step.config["permissions"].clone(),
            warnings,
        )
    };
    assert_eq!(level(None, None, None), (json!("full"), 0));
    assert_eq!(
        level(None, None, Some("read-write")),
        (json!("read-write"), 1)
    );
    assert_eq!(
        level(None, Some("read-only"), None),
        (json!("read-only"), 1)
    );
    assert_eq!(
        level(None, Some("read-only"), Some("read-write")),
        (json!("read-only"), 2),
        "the project layer is above the host's"
    );
    assert_eq!(
        level(Some("full"), Some("read-only"), Some("read-only")),
        (json!("full"), 3),
        "the bundle's workflow.toml is above both"
    );

    let bad_project = files(&[(
        ".fabro/project.toml",
        "[run.agent]\npermissions = 'readonly'\n",
    )]);
    let lowered = load(
        "wf/workflow.fabro",
        &source,
        &bad_project,
        &CompileInputs::new(),
    );
    assert!(lowered.graph.is_none(), "an invalid lower layer is refused");
}

/// `[run.agent] backend` and `[run.agent.acp]` lowered from the host's
/// settings layer alone.
#[expect(
    clippy::print_stderr,
    reason = "a graph that failed to lower explains itself in the test output"
)]
fn with_settings(source: &str, settings: &str) -> frontend::Lowered {
    let lowered = load(
        "wf/workflow.fabro",
        source,
        &files(&[]),
        &CompileInputs::new().with_var(SETTINGS_HOOKS_VAR, settings.to_owned()),
    );
    for d in lowered.diagnostics.iter() {
        eprintln!("{d}");
    }
    lowered
}

const ACP_DEFAULT: &str =
    "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\ncommand = 'agent --acp'\n";

/// The settings default reaches every LLM use: agent nodes, prompt nodes
/// and prompted fan-ins run on its agent, with the ACP timeout policy; a
/// command node is untouched.
#[test]
fn the_settings_backend_default_reaches_every_llm_node() {
    let source = dot(r#"
        a [prompt="work"]
        p [shape=tab, prompt="judge"]
        fork [shape=component]
        b [shape=parallelogram, script="true"]
        c [shape=parallelogram, script="true"]
        merge [shape=tripleoctagon, prompt="combine", timeout="30s"]
        start -> a -> p -> fork
        fork -> b
        fork -> c
        b -> merge
        c -> merge
        merge -> exit
    "#);
    let lowered = with_settings(&source, ACP_DEFAULT);
    let extensions = lowered
        .diagnostics
        .iter()
        .filter(|d| d.code == "fabro.petri_extension")
        .count();
    assert_eq!(extensions, 2, "backend and acp each warn");
    let graph = lowered.graph.expect("lowers");
    for name in ["a", "p", "merge"] {
        let config = &node(&graph, name).step.config;
        assert_eq!(config["backend"], "acp", "{name}");
        assert_eq!(config["acp"], json!({ "command": "agent --acp" }), "{name}");
        assert_eq!(
            node(&graph, name).budget.timeout_policy,
            ir::TimeoutPolicy::HandlerManaged,
            "{name}"
        );
    }
    assert!(node(&graph, "b").step.config.get("backend").is_none());

    // `config` spells the agent as a stdio server.
    let graph = with_settings(
        &source,
        "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp.config]\ncommand = 'agent'\nargs = ['--acp']\n",
    )
    .graph
    .expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["acp"],
        json!({ "config": { "command": "agent", "args": ["--acp"] } })
    );

    // Fabro's `read_only_mode` (Ask Fabro's session mode) is accepted and
    // does not reach the steps.
    let graph = with_settings(
        &source,
        "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\ncommand = 'agent --acp'\nread_only_mode = 'plan'\n",
    )
    .graph
    .expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["acp"],
        json!({ "command": "agent --acp" })
    );

    // Fabro's `fabro_mcp` (how it offers its run tools) is accepted in
    // each of its values and does not reach the steps either.
    for mode in ["auto", "http", "stdio", "off"] {
        let graph = with_settings(
            &source,
            &format!(
                "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\ncommand = 'agent \
                 --acp'\nread_only_mode = 'plan'\nfabro_mcp = '{mode}'\n"
            ),
        )
        .graph
        .expect("lowers");
        assert_eq!(
            node(&graph, "a").step.config["acp"],
            json!({ "command": "agent --acp" }),
            "{mode}"
        );
    }

    // An API default, or none, leaves every node on the API.
    for settings in ["[run.agent]\nbackend = 'api'\n", ""] {
        let graph = with_settings(&source, settings).graph.expect("lowers");
        let config = &node(&graph, "p").step.config;
        assert!(
            config.get("backend").is_none_or(|b| b == "api"),
            "{settings}: {config}"
        );
        assert!(config.get("acp").is_none(), "{settings}");
    }
}

/// Precedence, lowest first: the settings layers (host, project,
/// `workflow.toml`), the graph's `backend`, a stylesheet rule, the node's
/// attribute; the agent falls back to `[run.agent.acp]` below the graph's and
/// the node's `acp.*`.
#[test]
fn the_settings_backend_default_is_below_the_graph_stylesheet_and_node() {
    let backend = |workflow: Option<&str>, project: Option<&str>, host: Option<&str>| {
        let source = dot(r#"a [prompt="work"] start -> a -> exit"#);
        let layer = |v: &str| {
            format!("[run.agent]\nbackend = '{v}'\n\n[run.agent.acp]\ncommand = 'agent'\n")
        };
        let workflow = workflow.map(layer);
        let project = project.map(layer);
        let mut pairs = Vec::new();
        if let Some(text) = &workflow {
            pairs.push(("wf/workflow.toml", text.as_str()));
        }
        if let Some(text) = &project {
            pairs.push((".fabro/project.toml", text.as_str()));
        }
        let mut inputs = CompileInputs::new();
        if let Some(v) = host {
            inputs = inputs.with_var(SETTINGS_HOOKS_VAR, layer(v));
        }
        let graph = load("wf/workflow.fabro", &source, &files(&pairs), &inputs)
            .graph
            .expect("lowers");
        node(&graph, "a").step.config["backend"].clone()
    };
    assert_eq!(backend(None, None, Some("acp")), json!("acp"));
    assert_eq!(backend(None, Some("api"), Some("acp")), json!("api"));
    assert_eq!(backend(Some("acp"), Some("api"), Some("api")), json!("acp"));

    for (attrs, expected) in [
        (r#"graph [backend="api"] a [prompt="w"]"#, "api"),
        (
            r##"graph [model_stylesheet="#a { backend: api; }"] a [prompt="w"]"##,
            "api",
        ),
        (r#"a [prompt="w", backend="api"]"#, "api"),
        (r#"a [prompt="w"]"#, "acp"),
    ] {
        let graph = with_settings(&dot(&format!("{attrs} start -> a -> exit")), ACP_DEFAULT)
            .graph
            .unwrap_or_else(|| panic!("{attrs} lowers"));
        assert_eq!(
            node(&graph, "a").step.config["backend"],
            expected,
            "{attrs}"
        );
    }

    // The node's agent, then the graph's, then the settings'.
    let graph = with_settings(
        &dot(r#"
            graph [acp.command="graph-agent"]
            a [prompt="w"]
            b [prompt="w", acp.command="node-agent"]
            start -> a -> b -> exit
        "#),
        ACP_DEFAULT,
    )
    .graph
    .expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["acp"],
        json!({ "command": "graph-agent" })
    );
    assert_eq!(
        node(&graph, "b").step.config["acp"],
        json!({ "command": "node-agent" })
    );
    // A node on ACP by its own attribute takes the settings' agent too.
    let graph = with_settings(
        &dot(r#"a [prompt="w", backend="acp"] start -> a -> exit"#),
        "[run.agent.acp]\ncommand = 'agent --acp'\n",
    )
    .graph
    .expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["acp"],
        json!({ "command": "agent --acp" })
    );

    // A layer that sets only Fabro's own `[run.agent.acp]` keys names no
    // agent: the agent comes from the layer below it, or from the node.
    let source = dot(r#"a [prompt="w"] start -> a -> exit"#);
    let workflow = files(&[(
        "wf/workflow.toml",
        "[run.agent.acp]\nfabro_mcp = 'stdio'\nread_only_mode = 'plan'\n",
    )]);
    let graph = load(
        "wf/workflow.fabro",
        &source,
        &workflow,
        &CompileInputs::new().with_var(SETTINGS_HOOKS_VAR, ACP_DEFAULT.to_owned()),
    )
    .graph
    .expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["acp"],
        json!({ "command": "agent --acp" })
    );
    let graph = with_settings(
        &dot(r#"a [prompt="w", acp.command="node-agent"] start -> a -> exit"#),
        "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\nfabro_mcp = 'off'\n",
    )
    .graph
    .expect("lowers");
    assert_eq!(
        node(&graph, "a").step.config["acp"],
        json!({ "command": "node-agent" })
    );
}

/// A node on ACP only by the settings default was written for any backend:
/// its `provider`, `speed` and `max_tokens` warn and are dropped, where a
/// node that names ACP itself is refused for them; its `model` and
/// `reasoning_effort` are the agent's to run, explicit as on any ACP node.
/// Restricted permissions stay an error, with a hint that the node can
/// choose the API.
#[test]
fn a_defaulted_acp_softens_api_only_attributes_but_not_permissions() {
    let source = dot(r#"
        a [prompt="w", model="m", provider="anthropic", reasoning_effort="high", speed="fast", max_tokens="100"]
        p [shape=tab, prompt="j", model="m"]
        start -> a -> p -> exit
    "#);
    let lowered = with_settings(&source, ACP_DEFAULT);
    let warnings: Vec<_> = lowered
        .diagnostics
        .iter()
        .filter(|d| d.code == "attractor.acp_default_ignores_attributes")
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", lowered.diagnostics);
    assert!(!warnings[0].is_error());
    assert_eq!(
        warnings[0].message,
        "node `a` runs on the run's default `backend=\"acp\"` (`[run.agent] backend`), which \
         ignores `provider`, `max_tokens`, `speed`; an ACP stage takes `model` and \
         `reasoning_effort` only"
    );
    let graph = lowered.graph.expect("a defaulted ACP lowers");
    for name in ["a", "p"] {
        let config = &node(&graph, name).step.config;
        assert_eq!(config["backend"], "acp");
        assert_eq!(config["model"], "m", "{name}");
        // Written for any backend: asked for, not required.
        assert!(config.get("model_explicit").is_none(), "{name}");
        for key in ["provider", "speed", "max_tokens", "fallbacks"] {
            assert!(config.get(key).is_none(), "{name} keeps `{key}`: {config}");
        }
    }
    let a = &node(&graph, "a").step.config;
    assert_eq!(a["reasoning_effort"], "high");
    assert!(a.get("reasoning_effort_explicit").is_none());
    assert!(
        node(&graph, "p")
            .step
            .config
            .get("reasoning_effort")
            .is_none()
    );

    // Named by the node or the graph, an API-only attribute is still
    // refused; `model` alone is not.
    for attrs in [
        r#"a [prompt="w", backend="acp", provider="anthropic"]"#,
        r#"graph [backend="acp"] a [prompt="w", speed="fast"]"#,
    ] {
        let lowered = with_settings(&dot(&format!("{attrs} start -> a -> exit")), ACP_DEFAULT);
        assert!(lowered.graph.is_none(), "{attrs}");
        assert!(
            lowered
                .diagnostics
                .iter()
                .any(|d| d.code == "attractor.acp_api_only_attributes" && d.is_error()),
            "{attrs}"
        );
    }
    let graph = with_settings(
        &dot(r#"graph [backend="acp"] a [prompt="w", model="m"] start -> a -> exit"#),
        ACP_DEFAULT,
    )
    .graph
    .expect("a model on an ACP node lowers");
    assert_eq!(node(&graph, "a").step.config["model"], "m");

    // A model the stylesheet wrote reaches the agent as a default, not as
    // the node's own.
    let graph = with_settings(
        &dot(r#"graph [model_stylesheet="* { model: m; }"] a [prompt="w"] start -> a -> exit"#),
        ACP_DEFAULT,
    )
    .graph
    .expect("lowers");
    let styled = &node(&graph, "a").step.config;
    assert_eq!(styled["backend"], "acp");
    assert_eq!(styled["model"], "m");
    assert!(styled.get("model_explicit").is_none());

    let lowered = with_settings(
        &dot(r#"a [prompt="w", permissions="read-only"] start -> a -> exit"#),
        ACP_DEFAULT,
    );
    assert!(lowered.graph.is_none());
    let error = lowered
        .diagnostics
        .iter()
        .find(|d| d.code == "attractor.permissions_backend")
        .expect("refused");
    assert!(error.is_error());
    let hint = error.hint.as_deref().unwrap_or_default();
    assert!(
        hint.contains(r#"backend=\"api\""#) || hint.contains(r#"backend="api""#),
        "{hint}"
    );
    let graph = with_settings(
        &dot(r#"a [prompt="w", permissions="read-only", backend="api"] start -> a -> exit"#),
        ACP_DEFAULT,
    )
    .graph
    .expect("the node chose the API");
    assert_eq!(node(&graph, "a").step.config["permissions"], "read-only");
}

/// `[run.agent.acp]` carries the agent's default `model` and
/// `reasoning_effort`. They reach the stages that run on that agent, below
/// the node, a stylesheet and the graph's `default_model`; `[run.model]` and
/// the launch's `--model` are the API's and reach no ACP stage. The highest
/// layer that names an agent wins whole; a layer above it that names none
/// may still set either default.
#[test]
fn run_agent_acp_carries_the_agents_default_model_and_effort() {
    let source = dot(r#"
        graph [model_stylesheet=".sheet { model: sheet-model }"]
        a [prompt="w"]
        own [prompt="w", model="node-model", reasoning_effort="max"]
        sheet [prompt="w", class="sheet"]
        other [prompt="w", acp.command="node-agent"]
        p [shape=tab, prompt="j"]
        start -> a -> own -> sheet -> other -> p -> exit
    "#);
    let settings = "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\ncommand = 'agent \
                    --acp'\nmodel = 'opus'\nreasoning_effort = 'high'\nfabro_mcp = \
                    'stdio'\n\n[run.model]\nname = 'run-model'\nprovider = \
                    'anthropic'\n\n[run.model.controls]\nreasoning_effort = 'low'\nspeed = 'fast'\n";
    let inputs = CompileInputs::new()
        .with_var(SETTINGS_HOOKS_VAR, settings.to_owned())
        .with_var(frontend::LAUNCH_MODEL_VAR, "launch-model".to_owned())
        .with_var(frontend::LAUNCH_PROVIDER_VAR, "openai".to_owned());
    let lowered = load("wf/workflow.fabro", &source, &files(&[]), &inputs);
    let graph = lowered.graph.expect("lowers");
    let asked = |name: &str| {
        let config = &node(&graph, name).step.config;
        for key in ["provider", "speed", "max_tokens", "fallbacks"] {
            assert!(config.get(key).is_none(), "{name} {key}: {config}");
        }
        (
            config.get("model").cloned().unwrap_or_default(),
            config
                .get("model_explicit")
                .cloned()
                .unwrap_or(json!(false)),
            config.get("reasoning_effort").cloned().unwrap_or_default(),
            config
                .get("reasoning_effort_explicit")
                .cloned()
                .unwrap_or(json!(false)),
        )
    };
    let null = serde_json::Value::Null;
    for name in ["a", "p"] {
        assert_eq!(
            asked(name),
            (json!("opus"), json!(false), json!("high"), json!(false)),
            "{name}"
        );
        // Fabro's own key goes no further than the settings.
        assert_eq!(
            node(&graph, name).step.config["acp"],
            json!({ "command": "agent --acp" })
        );
    }
    // The node is on ACP by the settings default, so its own values win
    // without being required.
    assert_eq!(
        asked("own"),
        (
            json!("node-model"),
            json!(false),
            json!("max"),
            json!(false)
        )
    );
    assert_eq!(
        asked("sheet"),
        (
            json!("sheet-model"),
            json!(false),
            json!("high"),
            json!(false)
        )
    );
    // A node that names its own agent leaves the settings agent's defaults.
    assert_eq!(
        asked("other"),
        (null.clone(), json!(false), null, json!(false))
    );

    // Layering: the project names the agent with its defaults; the workflow
    // names none and overrides the model; the host's layer, below the
    // project's agent, is not read.
    let source = dot(r#"a [prompt="w"] start -> a -> exit"#);
    let layered = files(&[
        ("wf/workflow.toml", "[run.agent.acp]\nmodel = 'sonnet'\n"),
        (
            ".fabro/project.toml",
            "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\ncommand = \
             'project-agent'\nreasoning_effort = 'medium'\n",
        ),
    ]);
    let host = "[run.agent.acp]\ncommand = 'host-agent'\nmodel = 'host-model'\nreasoning_effort \
                = 'host-effort'\n";
    let graph = load(
        "wf/workflow.fabro",
        &source,
        &layered,
        &CompileInputs::new().with_var(SETTINGS_HOOKS_VAR, host.to_owned()),
    )
    .graph
    .expect("lowers");
    let config = &node(&graph, "a").step.config;
    assert_eq!(config["acp"], json!({ "command": "project-agent" }));
    assert_eq!(config["model"], "sonnet");
    assert_eq!(config["reasoning_effort"], "medium");

    // Defaults with no agent anywhere have nothing to travel with.
    let graph = with_settings(
        &dot(r#"a [prompt="w", backend="acp", acp.command="node-agent"] start -> a -> exit"#),
        "[run.agent.acp]\nmodel = 'opus'\n",
    )
    .graph
    .expect("lowers");
    assert!(node(&graph, "a").step.config.get("model").is_none());

    for bad in [
        "[run.agent.acp]\ncommand = 'a'\nmodel = 3\n",
        "[run.agent.acp]\ncommand = 'a'\nreasoning_effort = ''\n",
        "[run.agent.acp]\ncommand = 'a'\nprovider = 'anthropic'\n",
    ] {
        assert!(with_settings(&source, bad).graph.is_none(), "{bad}");
    }
}

/// `[run.agent.acp] id = "..."` names an agent of the catalog the host binds
/// (`fabro.acp_agent_catalog_toml`): the entry supplies the agent and its
/// defaults, the keys beside `id` override the entry's, and Fabro's own keys
/// are still accepted and stripped. `id` beside `command` or `config`, an id
/// the catalog lacks and a reference with no catalog are errors.
#[test]
fn run_agent_acp_names_a_catalog_agent_by_id() {
    const CATALOG: &str = r#"
[agents.claude]
command = "claude-agent-acp"
model = "opus"
reasoning_effort = "high"

[agents.agy]
config = { command = "agy", args = ["acp"], env = { K = "v" } }
"#;
    let source = dot(r#"a [prompt="w"] p [shape=tab, prompt="j"] start -> a -> p -> exit"#);
    let lower = |settings: &str, catalog: Option<&str>| {
        let mut inputs = CompileInputs::new().with_var(
            SETTINGS_HOOKS_VAR,
            format!("[run.agent]\nbackend = 'acp'\n\n{settings}"),
        );
        if let Some(catalog) = catalog {
            inputs = inputs.with_var(ACP_AGENT_CATALOG_VAR, catalog.to_owned());
        }
        load("wf/workflow.fabro", &source, &files(&[]), &inputs)
    };
    let graph = lower("[run.agent.acp]\nid = 'claude'\n", Some(CATALOG))
        .graph
        .expect("lowers");
    for name in ["a", "p"] {
        let config = &node(&graph, name).step.config;
        assert_eq!(
            config["acp"],
            json!({ "command": "claude-agent-acp", "catalog_id": "claude" })
        );
        assert_eq!(config["model"], "opus", "{name}");
        assert_eq!(config["reasoning_effort"], "high", "{name}");
        assert!(config.get("model_explicit").is_none());
    }
    // The settings' own keys override the entry's, each on its own, and
    // Fabro's keys ride beside `id`.
    let graph = lower(
        "[run.agent.acp]\nid = 'claude'\nmodel = 'sonnet'\nread_only_mode = 'plan'\nfabro_mcp = \
         'off'\n",
        Some(CATALOG),
    )
    .graph
    .expect("lowers");
    let config = &node(&graph, "a").step.config;
    assert_eq!(
        config["acp"],
        json!({ "command": "claude-agent-acp", "catalog_id": "claude" })
    );
    assert_eq!(config["model"], "sonnet");
    assert_eq!(config["reasoning_effort"], "high");
    // An entry may name its agent by `config` and carry no defaults.
    let graph = lower("[run.agent.acp]\nid = 'agy'\n", Some(CATALOG))
        .graph
        .expect("lowers");
    let config = &node(&graph, "a").step.config;
    assert_eq!(
        config["acp"],
        json!({ "config": { "command": "agy", "args": ["acp"], "env": { "K": "v" } }, "catalog_id": "agy" })
    );
    assert!(config.get("model").is_none());

    // The `Fabro` frontend binds the catalog the host handed it.
    let fabro = Fabro::new()
        .with_settings_toml(Some(
            "[run.agent]\nbackend = 'acp'\n\n[run.agent.acp]\nid = 'claude'\n".to_owned(),
        ))
        .with_acp_agent_catalog_toml(Some(CATALOG.to_owned()));
    let graph = fabro
        .load(
            "wf/workflow.fabro",
            &source,
            &files(&[]),
            &CompileInputs::new(),
        )
        .graph
        .expect("lowers");
    assert_eq!(node(&graph, "a").step.config["model"], "opus");

    let refused = |settings: &str, catalog: Option<&str>, code: &str| {
        let lowered = lower(settings, catalog);
        assert!(lowered.graph.is_none(), "{settings}");
        let error = lowered
            .diagnostics
            .iter()
            .find(|d| d.code == code)
            .unwrap_or_else(|| panic!("{settings}: {:?}", lowered.diagnostics));
        assert!(error.is_error());
        error.message.clone()
    };
    assert_eq!(
        refused(
            "[run.agent.acp]\nid = 'gemini'\n",
            Some(CATALOG),
            "fabro.acp_agents.reference"
        ),
        "`[run.agent.acp]` in `settings.toml` references the ACP agent catalog entry `gemini`, \
         which the host's catalog does not have (it has `agy`, `claude`)"
    );
    assert!(
        refused(
            "[run.agent.acp]\nid = 'claude'\n",
            None,
            "unsupported.workflow_toml.run.agent.acp.reference"
        )
        .contains("the standalone runner has no agent catalog")
    );
    for both in [
        "[run.agent.acp]\nid = 'claude'\ncommand = 'agent'\n",
        "[run.agent.acp]\nid = 'claude'\nconfig = { command = 'agent' }\n",
    ] {
        assert!(
            refused(
                both,
                Some(CATALOG),
                "unsupported.workflow_toml.run.agent.acp"
            )
            .contains("sets both `id` and"),
            "{both}"
        );
    }
    refused(
        "[run.agent.acp]\nid = 'claude'\n",
        Some("agents = 3"),
        "fabro.acp_agents.catalog",
    );
}

/// A hook's `acp` table takes the same keys: its agent by `command`,
/// `config` or a catalog `id`, with the agent's default `model` and
/// `reasoning_effort` beside it, which ride on the hook's `acp` value for
/// the hook's session to select. A hook that names no agent takes
/// `[run.agent.acp]` with its defaults.
#[test]
fn hook_acp_tables_take_a_catalog_id_and_the_agents_defaults() {
    const CATALOG: &str = "[agents.claude]\ncommand = \"claude-agent-acp\"\nmodel = \"opus\"\nreasoning_effort = \"high\"\n";
    let source = dot(r#"a [shape=parallelogram, script="true"] start -> a -> exit"#);
    let settings = "
[run.agent]
backend = 'acp'

[run.agent.acp]
id = 'claude'
reasoning_effort = 'medium'

[[run.hooks]]
name = 'default'
event = 'stage_start'
prompt = 'ok?'

[[run.hooks]]
name = 'by-id'
event = 'stage_start'
agent = 'enabled'
prompt = 'check'
acp = { id = 'claude', model = 'sonnet' }

[[run.hooks]]
name = 'inline'
event = 'stage_start'
prompt = 'ok?'
acp = { command = 'own-agent', model = 'own-model', reasoning_effort = 'low' }

[[run.hooks]]
name = 'bare'
event = 'stage_start'
prompt = 'ok?'
acp = { config = { command = 'bare-agent' } }
";
    let lower = |settings: &str, catalog: Option<&str>| {
        let mut inputs = CompileInputs::new().with_var(SETTINGS_HOOKS_VAR, settings.to_owned());
        if let Some(catalog) = catalog {
            inputs = inputs.with_var(ACP_AGENT_CATALOG_VAR, catalog.to_owned());
        }
        load("wf/workflow.fabro", &source, &files(&[]), &inputs)
    };
    let graph = lower(settings, Some(CATALOG)).graph.expect("lowers");
    let hooks = graph.params[hooks::PARAM]
        .as_array()
        .expect("hooks")
        .clone();
    let acp = |name: &str| {
        hooks
            .iter()
            .find(|h| h["name"] == name)
            .unwrap_or_else(|| panic!("hook `{name}`"))["acp"]
            .clone()
    };
    assert_eq!(
        acp("default"),
        json!({
            "command": "claude-agent-acp",
            "catalog_id": "claude",
            "model": "opus",
            "reasoning_effort": "medium"
        })
    );
    assert_eq!(
        acp("by-id"),
        json!({
            "command": "claude-agent-acp",
            "catalog_id": "claude",
            "model": "sonnet",
            "reasoning_effort": "high"
        })
    );
    assert_eq!(
        acp("inline"),
        json!({ "command": "own-agent", "model": "own-model", "reasoning_effort": "low" })
    );
    assert_eq!(
        acp("bare"),
        json!({ "config": { "command": "bare-agent" } })
    );

    // A hook's reference fails as the run's does: an unknown id, and no
    // catalog at all.
    let hook = |acp: &str| {
        format!(
            "[run.agent]\nbackend = 'acp'\n\n[[run.hooks]]\nname = 'h'\nevent = \
             'stage_start'\nprompt = 'ok?'\nacp = {acp}\n"
        )
    };
    for (acp, catalog, code) in [
        (
            "{ id = 'gemini' }",
            Some(CATALOG),
            "fabro.acp_agents.reference",
        ),
        (
            "{ id = 'claude' }",
            None,
            "unsupported.workflow_toml.run.agent.acp.reference",
        ),
        (
            "{ id = 'claude', command = 'x' }",
            Some(CATALOG),
            "fabro.hooks.acp",
        ),
        ("{ model = 'opus' }", Some(CATALOG), "fabro.hooks.acp"),
    ] {
        let lowered = lower(&hook(acp), catalog);
        assert!(lowered.graph.is_none(), "{acp}");
        assert!(
            lowered
                .diagnostics
                .iter()
                .any(|d| d.code == code && d.is_error()),
            "{acp}: {:?}",
            lowered.diagnostics
        );
    }
}

/// A default with no agent anywhere is the missing-command error; a value
/// that is not a backend, or an agent table that names none, is refused.
#[test]
fn a_settings_backend_default_is_validated() {
    let source = dot(r#"a [prompt="w"] start -> a -> exit"#);
    let lowered = with_settings(&source, "[run.agent]\nbackend = 'acp'\n");
    assert!(lowered.graph.is_none());
    let error = lowered
        .diagnostics
        .iter()
        .find(|d| d.code == "attractor.acp_requires_command")
        .expect("refused");
    assert!(
        error
            .hint
            .as_deref()
            .is_some_and(|h| h.contains("[run.agent.acp]")),
        "{error:?}"
    );
    for bad in [
        "[run.agent]\nbackend = 'cli'\n",
        "[run.agent]\nbackend = true\n",
        "[run.agent.acp]\nargs = ['x']\n",
        "[run.agent.acp]\ncommand = ''\n",
        "[run.agent.acp]\ncommand = 'a'\nconfig = { command = 'b' }\n",
        "[run.agent.acp.config]\nargs = ['x']\n",
        "[run.agent.acp]\ncommand = 'a'\nread_only_mode = true\n",
        "[run.agent.acp]\ncommand = 'a'\nfabro_mcp = 'always'\n",
        "[run.agent.acp]\ncommand = 'a'\nfabro_mcp = true\n",
        "[run.agent.acp]\ncommand = 'a'\nmode = 'plan'\n",
    ] {
        assert!(with_settings(&source, bad).graph.is_none(), "{bad}");
    }
    let bad_workflow = files(&[("wf/workflow.toml", "[run.agent]\nbackend = 'acpx'\n")]);
    assert!(
        load(
            "wf/workflow.fabro",
            &source,
            &bad_workflow,
            &CompileInputs::new()
        )
        .graph
        .is_none()
    );
}

/// The default reaches prompt and agent hooks that name no backend; a hook
/// that names its own keeps it, and one that names an agent on the API is
/// refused.
#[test]
fn the_settings_backend_default_reaches_prompt_and_agent_hooks() {
    let source = dot(r#"a [shape=parallelogram, script="true"] start -> a -> exit"#);
    let settings = format!(
        "{ACP_DEFAULT}
[[run.hooks]]
name = 'judge'
event = 'stage_start'
prompt = 'ok?'

[[run.hooks]]
name = 'verify'
event = 'stage_start'
agent = 'enabled'
prompt = 'check'
acp = {{ command = 'own-agent' }}

[[run.hooks]]
name = 'api'
event = 'stage_start'
prompt = 'ok?'
backend = 'api'

[[run.hooks]]
name = 'script'
event = 'stage_start'
script = 'true'
"
    );
    let graph = with_settings(&source, &settings).graph.expect("lowers");
    let hooks = &graph.params[hooks::PARAM];
    let hook = |name: &str| {
        hooks
            .as_array()
            .expect("hooks")
            .iter()
            .find(|h| h["name"] == name)
            .unwrap_or_else(|| panic!("hook `{name}`"))
            .clone()
    };
    let judge = hook("judge");
    assert_eq!(judge["backend"], "acp", "{judge}");
    assert_eq!(judge["acp"], json!({ "command": "agent --acp" }), "{judge}");
    let verify = hook("verify");
    assert_eq!(verify["backend"], "acp", "{verify}");
    assert_eq!(verify["acp"], json!({ "command": "own-agent" }), "{verify}");
    let api = hook("api");
    assert_eq!(api["backend"], "api", "{api}");
    assert!(api.get("acp").is_none(), "{api}");
    assert!(hook("script").get("backend").is_none());

    let lowered = with_settings(
        &source,
        "[[run.hooks]]\nname = 'judge'\nevent = 'stage_start'\nprompt = 'ok?'\nacp = { command = 'a' }\n",
    );
    assert!(lowered.graph.is_none());
    assert!(
        lowered
            .diagnostics
            .iter()
            .any(|d| d.code == "fabro.hooks.backend" && d.message.contains("judge")),
        "{:?}",
        lowered.diagnostics
    );
}

/// A provider kind the host declares in `fabro.sandbox_provider_kinds` runs
/// on the linked backend: its `resources` are read, `resources.size`,
/// `image.snapshot` and `image.bootstrap` pass as the platform's keys, and
/// a Docker image warns as ignored. Without the declaration the kind is
/// refused, naming the kinds the host does have.
#[test]
fn a_host_declared_kind_runs_on_the_linked_backend() {
    let host = "[environments.boat]\nprovider = \"boat\"\n\
                [environments.boat.resources]\ncpu = 6\nsize = \"large\"\n\
                [environments.boat.image]\nsnapshot = \"snap_0123\"\ndocker = \"ubuntu:24.04\"\n\
                [environments.boat.image.bootstrap]\npath = \"tools/prepare.sh\"\n";
    let inputs = |kinds: Option<serde_json::Value>| {
        let inputs = CompileInputs::new()
            .with_var(SETTINGS_HOOKS_VAR, host)
            .with_var(frontend::LAUNCH_ENVIRONMENT_VAR, "boat");
        match kinds {
            Some(kinds) => inputs.with_var(SANDBOX_PROVIDER_KINDS_VAR, kinds),
            None => inputs,
        }
    };
    for kinds in [json!(["boat"]), json!("boat, other")] {
        let lowered = load(
            "wf/w.fabro",
            &dot("start -> exit"),
            &files(&[]),
            &inputs(Some(kinds)),
        );
        assert!(
            !lowered.diagnostics.has_errors(),
            "{:?}",
            lowered.diagnostics
        );
        let warnings = format!("{:?}", lowered.diagnostics);
        assert!(
            warnings.contains("environments.boat.image") && warnings.contains("directly on"),
            "{warnings}"
        );
        assert!(!warnings.contains("resources"), "{warnings}");
        let graph = lowered.graph.expect("lowers");
        assert_eq!(graph.params["fabro.environment"]["provider"], json!("boat"));
        assert_eq!(graph.params["fabro.environment"]["image"], json!(null));
        assert_eq!(graph.params["fabro.launch"]["cpu_cores"], json!(6));
        assert_eq!(
            Fabro::new()
                .launch_settings(&graph)
                .sandbox_backend
                .as_deref(),
            Some("linked")
        );
    }

    let lowered = load(
        "wf/w.fabro",
        &dot("start -> exit"),
        &files(&[]),
        &inputs(None),
    );
    let errors = format!("{:?}", lowered.diagnostics);
    assert!(lowered.graph.is_none());
    assert!(
        errors.contains("`local`, `docker` or `daytona`"),
        "{errors}"
    );
}
