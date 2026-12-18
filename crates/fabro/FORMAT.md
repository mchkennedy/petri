# The Fabro layer, as lowered

Petri runs Fabro workflows: an Attractor graph (`*.fabro`, `*.dot`) with
Fabro's settings files around it. The language, every construct in the DOT
file, and what the graph runs are
[`crates/attractor/FORMAT.md`](../attractor/FORMAT.md). This page says how
each section of Fabro's files resolves into the run settings that lowering
applies, and what the Fabro launch keeps for itself. The Fabro frontend
(`crates/fabro/frontend`) reads the files the way the pinned Fabro reads
them, then lowers through the Attractor frontend. The reference Fabro
revision, the required workflow bundles, the feature matrix, and the
accepted differences are frozen in
[`crates/fabro/acceptance/CONTRACT.md`](acceptance/CONTRACT.md).

What a host that embeds Petri relies on (interfaces, identities, event
positions, acknowledgements, versions) and what stays Fabro's platform's is
[`crates/fabro/HANDOFF.md`](HANDOFF.md).

## The files

Three layers, lowest first: the operator's `~/.fabro/settings.toml`
(`$FABRO_HOME/settings.toml` when set; the host reads it and binds the text
as the `fabro.settings_toml` compile variable, so lowering reads no
environment), `.fabro/project.toml` at the bundle root, and `workflow.toml`
beside the workflow file. The bundle root is the nearest ancestor holding a
`.fabro` directory, the root Fabro resolves `fabro/...` paths against; a file
inside the bundle belongs to the bundle's parent. Every section below is
read once at load and resolved into a value the lowering applies; a file that
names a setting and cannot be read is an error, never a silent skip. A host
that embeds Petri binds the lowest layer's text itself
(`Fabro::with_settings_toml`) and may bind its MCP catalog beside it
(`Fabro::with_mcp_catalog_toml`, the `fabro.mcp_catalog_toml` variable) and
its ACP agent catalog (`Fabro::with_acp_agent_catalog_toml`, the
`fabro.acp_agent_catalog_toml` variable): a
Fabro server hands its environment catalog to Petri as `[environments.<id>]`
tables of the settings layer, and its MCP and ACP agent catalogs through
those variables, so a bundle can name any of them without declaring it.

## Sections

| Fabro | At load |
|---|---|
| `[workflow]` `name`, `description`, `graph`, `metadata`, `engine` | accepted and read by nothing: `engine = "petri"` or `"legacy"` is the key Fabro reads to choose the engine, and Petri is the engine, so the value is not inspected. Any other `[workflow]` key is `unsupported.workflow_toml.key`, as Fabro's parser refuses it |
| `[run.inputs]` in `workflow.toml` beside the file | input defaults, under the host's `--input` / `--inputs-file` |
| `[run] goal` (text or `{ file }`) | the run goal, over the graph's own `goal` attribute, which is the default when no settings state one. Above `workflow.toml` sits the launch: `petri run --goal <text>` (bound as the `petri.launch_goal` compile variable, which a host binds to the goal its run resolved, an intent's override included) replaces `[run] goal`. One rule, as Fabro's run materialization orders them: launch goal, else `[run] goal`, else the graph's `goal`. Both settings forms render `{{ inputs.* }}` and `{{ vars.* }}` at load, as the graph's goal does, and the goal that wins is the one `{{ goal }}`, every agent and prompt stage, and `Graph.params["goal"]` see |
| `[run.model]` `provider`, `name`, `controls.reasoning_effort`, `controls.speed` | the model, provider, reasoning effort and speed an agent or prompt node gets when neither it nor the graph (`default_model`, `default_provider`) names one. The launch sits on both sides of the file layers, as Fabro's run settings order them. Above them: `petri run --model`, `--provider` (bound as the `petri.launch_model` and `petri.launch_provider` compile variables, which a host binds to its own explicit flags, as Fabro's `fabro run --model`, `--provider`) override `[run.model]` and the graph's defaults, each on its own, on every agent and prompt node that names no model of its own, by attribute or stylesheet rule. A node that names its own model keeps it and gets no launch provider either: its provider comes from the node and the defaults. A provider alone, where nothing names a model, runs its default model from the runner's catalog. Below them: a host's own default (`petri.default_model`, `petri.default_provider`, such as a server's catalog default; `petri run` binds neither) fills the name and provider nothing else set. Blank values count as unset. `Graph.params["fabro.launch"]` records all four as given (`model`, `provider`, `default_model`, `default_provider`) |
| `[run.model.fallbacks]` `"<model>" = ["provider:model", ...]` | Fabro's model-keyed fallback chains ("Model fallback" in `crates/attractor/FORMAT.md`). The frontend checks the shape (a table keyed by a requested model; each entry a bare token, `provider:selector`, or the legacy `provider/selector`; a provider-qualified key is refused as Fabro refuses it, `fabro.model_fallbacks`) and puts the chains on every agent and prompt node config under `fallbacks`; the runner resolves them against its catalog at the first LLM stage |
| `[run.execution]` `mode`, `approval` | launch defaults in `Graph.params["fabro.launch"]`: `mode = "dry_run"` runs the stub registry and simulates every sandbox (no provider plugin is launched, whatever `[run.environment]` selects), `approval = "auto"` answers every question with its first choice. `--dry-run`, `--auto-approve`, `--interactive` and `--interview-script` win |
| `[run.clone]` `enabled`, `depth` | the server clones the repository into the sandbox before the first stage | the root `start` stage checks the repository out into its workspace before anything runs there: a clone of the repository the run was loaded from (`--repo`, else the bundle root above the workflow file; the runtime binds it as the `petri.repository` compile variable, absolute) at `depth` commits (Fabro's default 100; `0` is the full history), packed on the host and delivered through the scope's executor to the environment's own `tar`, so a Docker workspace receives the same files as a host one. `tar` extracts with `--no-same-owner`, so the files belong to the user the stages run as, never to the host user that packed them, and `git` in a root sandbox does not refuse the workspace as a repository of dubious ownership. The clone's `origin` is the repository's own `origin` when it has one; nothing is fetched. `enabled = false` starts from an empty workspace. A file outside a Git work tree, or a host that lowers in memory without binding the variable, also starts empty, with a `checkout:` log line saying so. The launch parameter carries `clone` (`enabled`, `depth`, `repository`); a delivered checkout logs `checkout: <root> at <commit> (depth N)` and emits an `attractor.checkout` `StepEvent::Custom` (`repository`, `commit`, `depth`, `files`) |
| `[run.model]` in `.fabro/project.toml` and the host's user settings layer | the three layers combine, settings under project under workflow | the same order: a `[run.model]` key `workflow.toml` leaves unset is filled from `.fabro/project.toml`, then from the settings layer (`fabro.settings_toml`, which `petri` binds from `$FABRO_HOME/settings.toml`, else `~/.fabro/settings.toml`). This is how a workflow that names no model, such as the pinned interview workflow, gets the operator's default |
| `[run.environment]` `id` over `[environments.<id>]` | `provider` selects the sandbox backend when `--backend` is not given: `local` is the host, `docker` the Docker plugin, `daytona` the Daytona plugin; a dry run selects none, since it acquires every scope on the simulated provider. `image.docker` becomes the scope's container image under `docker` and `daytona`, and warns `ignored.workflow_toml.environments.<id>.image` under `local`, which runs on the host as Fabro does. `env` is the scope environment; a value that is exactly `{{ secrets.NAME }}` is a `$secret` reference every command resolves at spawn (the standalone runner reads `PETRI_SECRET_NAME`; a missing secret fails the command with `secret_unavailable`) and masks in every log. `resources` size a Daytona runner, and warn `ignored.workflow_toml.environments.<id>.resources` under `local` and `docker`, which run unconstrained here. The other keys Fabro's environment table accepts, `cwd`, `network`, `lifecycle`, `labels` and `image.dockerfile`, are the platform's: known keys, read by nothing, accepted silently in every layer (the platform acts on them around the engine; the standalone runner builds no image and runs on `image.docker` or the backend's default runner image). A key outside Fabro's table warns `ignored.workflow_toml.environments.<id>.<key>` rather than refusing the run, since the host's layer is Fabro's own catalog. Both tables are read from every layer, the settings layer under `.fabro/project.toml` under `workflow.toml`, and merge key by key as Fabro's `combine` merges them (a higher layer's `image.docker` wins, a lower layer's `resources` still apply, `env` keys combine), so a bundle can name an environment only the host's layer declares, and a bundle with no `[run.environment]` runs in the one the settings layer selects; every diagnostic names the layer its setting came from. Above every layer sits the launch: `petri run --environment <id>` (bound as the `petri.launch_environment` compile variable, which a host binds to the environment its run selected) selects the id over every layer's `[run.environment]`, as `fabro run --environment` does. An `id` no layer declares, or a provider outside the three, is an error |
| `[run.prepare]` | removed: any explicit value is rejected with `unsupported.workflow_toml.run.prepare`; use ordinary command nodes after `start`. See [migration guidance](MIGRATION.md) for timeout, failure, environment and historical-run behavior |
| `[[run.hooks]]` in `workflow.toml`, `.fabro/project.toml` at the repository root, and the host's user settings layer | local hooks ("Hooks" in `crates/attractor/FORMAT.md`). Each layer is read on its own and the three merge as Fabro's `combine_hooks` does: settings, then project, then workflow, a higher layer's entry replacing a lower one with the same `id` in place and the rest appending. Every field is validated at load (`fabro.hooks.toml`, `.entry`, `.event`, `.transport`, `.timeout`, `.matcher`); a hooks layer that cannot be read is an error, so a configured hook is never skipped silently. A `checkpoint_saved` hook warns `fabro.hooks.checkpoint_saved` and never runs. The merged list lands in `Graph.params["attractor.hooks"]` and on the `start` and `exit` stages. The user layer (`~/.fabro/settings.toml`) is outside the repository, so the host passes its text as the `fabro.settings_toml` compile variable when it wants one |
| `[run.agent.mcps.<name>]` in `workflow.toml`, `.fabro/project.toml` and the host's user settings layer | MCP servers for agent nodes: native ones connect to them, ACP ones are offered them in `session/new` ("MCP servers" and "MCP servers on ACP" in `crates/attractor/FORMAT.md`). Each layer is read on its own with Fabro's field rules (`type` is `stdio`, `http` or `sandbox`; exactly one of `script` and `command`; `url`; `port`; `protocol` on `http` and `sandbox`, `streamable_http` by default or `sse`; `env`, `headers`; `startup_timeout` default `10s`, `tool_timeout` default `60s`; `enabled`), the three merge by name with the higher layer replacing the lower one whole (Fabro's sticky map) and `enabled = false` removing the name, and the merged list is carried on every agent node's config (`mcps`) and into nested workflows. `{{ inputs.* }}`, `{{ vars.* }}` and `{{ goal }}` substitute at load; a value under `env` or `headers` that is exactly `{{ secrets.NAME }}` is a `$secret` reference resolved when the server launches. A reference entry (`id = "<catalog id>"`, with `enabled`) resolves against the MCP catalog the host binds as `fabro.mcp_catalog_toml`, a TOML table keyed by catalog id with each entry in the inline shape: the entry is read with the inline rules under the reference's name, its `source` `mcp-catalog:<id>`, as Fabro's `resolve_mcp_entries` resolves it. Errors: `fabro.mcps.entry`, `fabro.mcps.type`, `fabro.mcps.shape`, `fabro.mcps.toml` (a layer that names servers and does not parse), `fabro.mcps.unbound`, `fabro.mcps.env_token` (`{{ env.* }}`, refused as Fabro refuses it), `fabro.mcps.reference` (an id the bound catalog does not have), `fabro.mcps.catalog` (a catalog that does not parse, or an entry that is not an inline server); `unsupported.workflow_toml.run.agent.mcps.reference` (`id = ...` with no catalog bound: the standalone runner has none), `unsupported.workflow_toml.run.agent.mcps.secret` (a secret token anywhere but a whole `env` or `headers` value) |
| other sections in `workflow.toml` | every section is diagnosed, none is dropped silently. Platform-only sections warn `ignored.workflow_toml.<section>` with why (`[run.working_dir]`, `[run.metadata]`, `[run.run_branch]`, `[run.meta_branch]`, `[run.pull_request]`, `[run.git]`, `[run.integrations]`, `[run.checkpoint]`, `[run.artifacts]`, `[run.notifications]`, `[run.interviews]`, `[run.scm]`, `[run.children]`, `[run.agent] fabro_tools`, and the top-level `[project]`, `[cli]`, `[server]`, `[llm]`). A requirement the standalone runner cannot meet is a specific `unsupported.workflow_toml.*` error (the MCP row above lists its three). A key Fabro's parser refuses (a legacy top-level key, an unknown `[run]` key, `_version` other than 1) is `unsupported.workflow_toml.key` / `unsupported.workflow_toml.version` with Fabro's rename hint. See `crates/fabro/acceptance/CONTRACT.md` for the per-option table |

The launch settings `workflow.toml` declared land in
`Graph.params["fabro.launch"]` (`sandbox_backend`, `dry_run`, `auto_approve`,
the Daytona sizes), beside the launch's model choice and the host's default as
given (`model`, `provider`, `default_model`, `default_provider`; `null` when
the launch or the host named none) and the `clone`
record (`enabled`, `depth`, `repository`), and the resolved environment in
`Graph.params["fabro.environment"]`; the CLI reads them back through
`Frontend::launch_settings` when it starts the run. The Fabro frontend adds
both after the Attractor lowering returns; the language's own parameters
(`inputs`, `vars`, `goal`, `attractor.hooks`, `attractor.workflow`) are the
lowering's.

## Diagnostics

What the Fabro frontend raises keeps the `fabro` prefix: `fabro.settings.toml`
(a settings file in any layer that is not TOML, with the line and column), `fabro.hooks.*` and `fabro.mcps.*` (a malformed
entry in any layer or in the host's MCP catalog), `fabro.model_fallbacks` (a chain table Fabro's parser
would refuse), `fabro.petri_extension` (`[run.agent] skills`, which Fabro
refuses), and the `unsupported.workflow_toml.*` and
`ignored.workflow_toml.*` families ("other sections" above). Everything the
DOT file itself raises is the language's, `attractor.*`.

Workflow environment secret references also reach agent processes: an ACP
agent however it is named (`acp.command`, `acp.config` or `PETRI_ACP_COMMAND`),
and a native agent's tool shells. They resolve when the agent starts, and a
missing one fails the agent node with `secret_unavailable` (Fabro failed the
whole run at start instead). Explicit `acp.config.env` entries override the
workflow environment for the same name. That is the reverse of Fabro, where
the workflow environment won. As in Fabro, an ACP agent gets no product API
key the workflow does not name. Secret values never enter the admitted graph or
unmasked run records. See "ACP products" in the Attractor format.

## Agent permissions (Petri extension)

`[run.agent] permissions = "read-only"` sets the run's default agent tool
access, below the graph's `default_permissions` and a node's `permissions`. It
layers like `[run.model]`: the bundle's `workflow.toml`, then
`.fabro/project.toml`, then the host's `settings.toml`. Each layer that sets the
key emits `fabro.petri_extension`, since the reference Fabro settings schema does
not accept it. See [Agent permissions](../../docs/agent-permissions.md) for the
levels and enforcement details.

## Default agent backend (Petri extension)

`[run.agent] backend = "acp"` with `[run.agent.acp]` (`command = "agent
--acp"`, a `config` table: `command`, `args`, `env`, or `id = "<slug>"`, an
agent of the host's catalog; exactly one of the three) runs every LLM use of
the run on that ACP agent: agent nodes, prompt nodes, prompted fan-ins, and
prompt and agent hooks that name no `backend` of their own. `backend = "api"`
(or no key) keeps the API. Each key layers on its own like `[run.model]`: the
bundle's `workflow.toml`, then `.fabro/project.toml`, then the host's
`settings.toml`, and each layer that sets one emits `fabro.petri_extension`.
The agent (`command`, `config` or `id`) is one key: the highest layer that
names one wins whole, and a layer whose `[run.agent.acp]` names none (only the
agent's defaults or Fabro's own keys, below) leaves it to the layers beneath.
A value that is not `api` or `acp` is
`unsupported.workflow_toml.run.agent.backend`; an `acp` table with any other
key, `id` beside `command` or `config`, or an agent that is not one, is
`unsupported.workflow_toml.run.agent.acp`.

`[run.agent.acp]` also takes the agent's defaults, two optional strings:
`model` and `reasoning_effort`. A stage on this agent that names neither
itself asks the agent for them ("Model and reasoning effort on ACP" in the
Attractor format): below the node's own attribute, a stylesheet rule and, for
the model, the graph's `default_model`. They travel with the agent: a node or
a graph that names its own `acp.command`/`acp.config` does not take them, and
with no agent in any layer they are dropped. They come from the layer that
names the agent and the layers above it, the highest first, so a workflow can
set `[run.agent.acp] model = "..."` for the agent the host's settings name;
a layer below the one that names the agent is not read. `[run.model]` (name,
provider, controls, fallbacks) and the launch's `--model`/`--provider` are the
API's and reach no ACP stage.

`id = "<slug>"` names an agent of the ACP agent catalog the host binds
(`Fabro::with_acp_agent_catalog_toml`, the `fabro.acp_agent_catalog_toml`
variable), a TOML document of `[agents.<slug>]` tables:

```toml
[agents.claude]
command = "claude-agent-acp"   # or: config = { command = "agy", args = ["acp"], env = { K = "v" } }
model = "opus"                 # optional default
reasoning_effort = "high"      # optional default
```

The entry supplies the agent and its defaults, and a `model` or
`reasoning_effort` written beside `id` overrides the entry's. An entry's other
keys are the host's and are ignored. An id the catalog does not have is
`fabro.acp_agents.reference` (the message lists the ids it has); a catalog
that is not TOML, an `agents` that is not a table of tables, or a referenced
entry that names no inline agent is `fabro.acp_agents.catalog`; a reference
with no catalog bound is `unsupported.workflow_toml.run.agent.acp.reference`
(the standalone runner binds none). Every layer's reference is resolved, even
one a higher layer overrides.

Precedence, lowest first: the settings layers, the graph's `backend`, a
stylesheet rule, the node's `backend`. The agent a node on ACP runs is its own
`acp.command`/`acp.config`, else the graph's, else `[run.agent.acp]`, whatever
named ACP; with none, `attractor.acp_requires_command`. A node on ACP only by
this default was written for any backend: its own `provider`, `speed` and
`max_tokens` warn `attractor.acp_default_ignores_attributes` and are dropped
from its config, where a node or graph that names ACP itself is still refused
for them (`attractor.acp_api_only_attributes`); its own `model` and
`reasoning_effort` are the agent's to run, as on any ACP node. Restricted permissions on an agent node
stay an error (`attractor.permissions_backend`), and under the default its hint
says the node can set `backend="api"`. Hooks take the default's backend and,
on ACP, its agent with its defaults when they name none; a hook's own `acp`
table takes the same keys (`command`, `config` or `id`, with `model` and
`reasoning_effort`; it must name an agent, else `fabro.hooks.acp`), and its
`id` resolves against the same catalog. A hook that sets `acp` but runs on the
API is `fabro.hooks.backend`. See "Hooks" in the Attractor format for a hook on
ACP.

`[run.agent.acp]` also takes two keys that are Fabro's alone, accepted
(beside `id` too) and dropped before lowering so the steps start the agent
without them:
`read_only_mode` (a string: the session mode Fabro's Ask Fabro selects on the
agent) and `fabro_mcp` (`auto`, `http`, `stdio` or `off`: how Fabro offers its
run tools to the agent over MCP, through the `HostMcpServers` capability).
Any other value of either is `unsupported.workflow_toml.run.agent.acp`; a
hook's `acp` table refuses both. The run's `[run.agent.mcps]` reach an ACP
agent node in its `session/new` ("MCP servers on ACP" in the Attractor
format).
