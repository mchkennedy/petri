# A scripted ACP agent that speaks the parts of the protocol the real
# products (Claude Code through `claude-code-acp`, Gemini CLI through
# `gemini --acp`) use beyond a plain text turn: a permission request for a
# tool call, `tool_call` and `tool_call_update` reports, a thought chunk, a
# plan, the session usage extension (`usage_update` and the `usage` a prompt
# response carries), `authenticate` before `session/new`, and model and
# effort selection (session config options, or the legacy model list).
# Petri's own
# test data (`crates/fabro/acceptance/testdata/fake_acp_agent.py` is Fabro's
# copy and stays as pinned).
#
# `ACP_MODE` selects the script:
#   tools (default)  one prompt turn: a thought, a plan, an `edit` tool call
#                    that asks permission (allowed: the file is written and
#                    the call completes; rejected: the call fails), a `read`
#                    tool call that never asks, a usage update, the answer
#                    text, and a prompt response with usage.
#   auth             `session/new` is refused with `auth_required` until the
#                    client authenticates with the advertised API-key
#                    method; then a plain text turn.
#   replies          every prompt turn answers the next text of
#                    ACP_REPLIES (a JSON list; the last one repeats), with
#                    usage of 10 input and 5 output tokens, and the session
#                    stays open for the next prompt (a repair turn). With
#                    ACP_ASK_PERMISSION set, the first turn asks permission
#                    for an `edit` tool call first and records the answer.
#                    ACP_REPLIES_BY_PROMPT (a JSON object) answers a prompt
#                    containing one of its keys with that key's text first,
#                    for runs whose agents are separate processes.
#
# Records, each written when the variable is set:
#   ACP_PERMISSION          the `result` of the permission answer, as JSON
#   ACP_AUTH_RECORD         the `methodId` the client authenticated with
#   ACP_ENV_RECORD          the agent's values of ACP_ENV_RECORD_KEYS, as JSON
#   ACP_SESSION_NEW_PARAMS  the `session/new` params, as JSON
#   ACP_WRITE_PATH          the file the edit tool writes (default hello.txt)
#   ACP_PROMPTS_RECORD      every prompt's text, one JSON string per line
#
# With ACP_ECHO_SESSION_NEW set, the agent also prints the `session/new`
# params on its stderr, as an agent that logs its configuration would:
# Petri masks the secrets in them.
#
# ACP_MCP_CAPABILITIES (a JSON object, such as {"http": true}) is what
# `initialize` advertises as `agentCapabilities.mcpCapabilities`; unset, the
# agent advertises none (stdio only).
#
# Model and effort selection, in any mode:
#   ACP_CONFIG_OPTIONS    a JSON list returned as `configOptions` by
#                         `session/new`, as written: `select` options with a
#                         flat `options` list or groups of them.
#                         `session/set_config_option` sets an option's
#                         `currentValue` to a value it offers and answers the
#                         whole list; a value it does not offer, or an
#                         unknown `configId`, is a JSON-RPC error.
#   ACP_EFFORTS_BY_MODEL  a JSON object from a model value to the `options`
#                         the effort option (category `thought_level`) offers
#                         once that model is set: its current value moves to
#                         the first of them when it is no longer offered.
#   ACP_CONFIG_UPDATE     a JSON list sent as a `config_option_update`
#                         `session/update` right after `session/new`
#                         answers, replacing the options.
#   ACP_MODELS            a JSON object returned as the legacy `models` by
#                         `session/new` (`availableModels`,
#                         `currentModelId`). `session/set_model` sets
#                         `currentModelId` to a model it lists and answers
#                         `{}`; any other id is a JSON-RPC error.
#   ACP_SET_ERROR         a message: every `session/set_config_option` and
#                         `session/set_model` is answered with that error.
#   ACP_SET_RECORD        a file each set request is appended to, one JSON
#                         object (`method`, `params`) per line.
# Without ACP_CONFIG_OPTIONS (or ACP_MODELS) the matching set method is not
# found, as on an agent that offers no selection.
import json
import os
import sys

session_id = "sess-1"
authenticated = False

if os.environ.get("ACP_ENV_RECORD"):
    keys = [
        key.strip()
        for key in os.environ.get(
            "ACP_ENV_RECORD_KEYS",
            "ANTHROPIC_API_KEY,GEMINI_API_KEY,OPENAI_API_KEY,AGENT_KEY",
        ).split(",")
        if key.strip()
    ]
    snapshot = {key: os.environ[key] for key in keys if key in os.environ}
    with open(os.environ["ACP_ENV_RECORD"], "w", encoding="utf-8") as record:
        record.write(json.dumps(snapshot, sort_keys=True))
    # The value reaches the agent's own output too: Petri masks it there.
    for key, value in snapshot.items():
        print(f"{key}={value}", file=sys.stderr, flush=True)


def send(message):
    print(json.dumps(message), flush=True)


def respond(message, result):
    send({"jsonrpc": "2.0", "id": message["id"], "result": result})


def update(body):
    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": body},
    })


def text_chunk(kind, text):
    update({"sessionUpdate": kind, "content": {"type": "text", "text": text}})


def record(variable, value):
    if os.environ.get(variable):
        with open(os.environ[variable], "w", encoding="utf-8") as file:
            file.write(value)


def fail(message, code, text):
    send({"jsonrpc": "2.0", "id": message["id"], "error": {"code": code, "message": text}})


config_options = json.loads(os.environ.get("ACP_CONFIG_OPTIONS", "null"))
legacy_models = json.loads(os.environ.get("ACP_MODELS", "null"))


def offered_values(option):
    values = []
    for entry in option.get("options", []):
        if "options" in entry:
            values.extend(inner["value"] for inner in entry["options"])
        else:
            values.append(entry["value"])
    return values


def record_set(message):
    if os.environ.get("ACP_SET_RECORD"):
        with open(os.environ["ACP_SET_RECORD"], "a", encoding="utf-8") as file:
            file.write(json.dumps(
                {"method": message["method"], "params": message.get("params", {})},
                sort_keys=True,
            ) + "\n")


def set_config_option(message):
    params = message.get("params", {})
    option = next((o for o in config_options if o.get("id") == params.get("configId")), None)
    if option is None:
        fail(message, -32602, f"unknown config option: {params.get('configId')}")
        return
    value = params.get("value")
    if value not in offered_values(option):
        fail(message, -32602, f"unknown value for {option['id']}: {value}")
        return
    option["currentValue"] = value
    efforts = json.loads(os.environ.get("ACP_EFFORTS_BY_MODEL", "{}"))
    if option.get("category") == "model" and value in efforts:
        for other in config_options:
            if other.get("category") == "thought_level":
                other["options"] = efforts[value]
                if other.get("currentValue") not in offered_values(other):
                    other["currentValue"] = offered_values(other)[0]
    respond(message, {"configOptions": config_options})


def set_model(message):
    model = message.get("params", {}).get("modelId")
    if model not in [m["modelId"] for m in legacy_models.get("availableModels", [])]:
        fail(message, -32602, f"unknown model: {model}")
        return
    legacy_models["currentModelId"] = model
    respond(message, {})


def tools_turn(message):
    text_chunk("agent_thought_chunk", "I should write the file, then read the readme.")
    update({
        "sessionUpdate": "plan",
        "entries": [
            {"content": "Write hello.txt", "priority": "high", "status": "in_progress"},
            {"content": "Read README", "priority": "low", "status": "pending"},
        ],
    })
    path = os.environ.get("ACP_WRITE_PATH", "hello.txt")
    content = "hello from acp\n"
    update({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-1",
        "title": "Write hello.txt",
        "kind": "edit",
        "status": "pending",
        "rawInput": {"path": path, "content": content},
    })
    send({
        "jsonrpc": "2.0",
        "id": "permission-1",
        "method": "session/request_permission",
        "params": {
            "sessionId": session_id,
            "toolCall": {"toolCallId": "call-1", "title": "Write hello.txt", "kind": "edit"},
            "options": [
                {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "always", "name": "Allow always", "kind": "allow_always"},
            ],
        },
    })
    answer = json.loads(sys.stdin.readline())
    result = answer.get("result", {})
    record("ACP_PERMISSION", json.dumps(result, separators=(",", ":")))
    outcome = result.get("outcome", {})
    allowed = outcome.get("outcome") == "selected" and outcome.get("optionId") in ("once", "always")
    if allowed:
        parent = os.path.dirname(path)
        if parent:
            os.makedirs(parent, exist_ok=True)
        with open(path, "w", encoding="utf-8") as file:
            file.write(content)
        update({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "completed",
            "content": [{"type": "content", "content": {"type": "text", "text": f"wrote {path}"}}],
            "rawOutput": {"bytes": len(content)},
        })
    else:
        update({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "failed",
            "rawOutput": "permission denied",
        })
    # A read the agent treats as safe: it runs without asking.
    update({
        "sessionUpdate": "tool_call",
        "toolCallId": "call-2",
        "title": "Read README",
        "kind": "read",
        "status": "in_progress",
    })
    update({
        "sessionUpdate": "tool_call_update",
        "toolCallId": "call-2",
        "status": "completed",
        "rawOutput": "# readme",
    })
    update({
        "sessionUpdate": "usage_update",
        "used": 1200,
        "size": 200000,
        "cost": {"amount": 0.0125, "currency": "USD"},
    })
    text_chunk("agent_message_chunk", "done")
    respond(message, {
        "stopReason": "end_turn",
        "usage": {
            "totalTokens": 182,
            "inputTokens": 100,
            "outputTokens": 50,
            "thoughtTokens": 5,
            "cachedReadTokens": 20,
            "cachedWriteTokens": 7,
        },
    })


replies_sent = 0


def replies_turn(message):
    global replies_sent
    prompt = message.get("params", {}).get("prompt", [])
    text = "".join(block.get("text", "") for block in prompt if isinstance(block, dict))
    if os.environ.get("ACP_PROMPTS_RECORD"):
        with open(os.environ["ACP_PROMPTS_RECORD"], "a", encoding="utf-8") as file:
            file.write(json.dumps(text) + "\n")
    if replies_sent == 0 and os.environ.get("ACP_ASK_PERMISSION"):
        update({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-1",
            "title": "Write hello.txt",
            "kind": "edit",
            "status": "pending",
        })
        send({
            "jsonrpc": "2.0",
            "id": "permission-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": {"toolCallId": "call-1", "title": "Write hello.txt", "kind": "edit"},
                "options": [
                    {"optionId": "once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "always", "name": "Allow always", "kind": "allow_always"},
                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
                ],
            },
        })
        answer = json.loads(sys.stdin.readline())
        record("ACP_PERMISSION", json.dumps(answer.get("result", {}), separators=(",", ":")))
        update({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": "failed",
            "rawOutput": "permission denied",
        })
    replies = json.loads(os.environ.get("ACP_REPLIES", '["ok"]'))
    reply = replies[min(replies_sent, len(replies) - 1)]
    by_prompt = json.loads(os.environ.get("ACP_REPLIES_BY_PROMPT", "{}"))
    for key, text_reply in by_prompt.items():
        if key in text:
            reply = text_reply
            break
    replies_sent += 1
    text_chunk("agent_message_chunk", reply)
    respond(message, {
        "stopReason": "end_turn",
        "usage": {"totalTokens": 15, "inputTokens": 10, "outputTokens": 5},
    })


def plain_turn(message):
    for text in ["hello ", "from acp"]:
        text_chunk("agent_message_chunk", text)
    respond(message, {"stopReason": "end_turn"})


mode = os.environ.get("ACP_MODE", "tools")

for line in sys.stdin:
    message = json.loads(line)
    method = message.get("method")
    if method == "initialize":
        result = {"protocolVersion": 1, "agentCapabilities": {}}
        if os.environ.get("ACP_MCP_CAPABILITIES"):
            result["agentCapabilities"]["mcpCapabilities"] = json.loads(
                os.environ["ACP_MCP_CAPABILITIES"]
            )
        if mode == "auth":
            result["authMethods"] = [
                {"id": "login", "name": "Log in"},
                {
                    "id": "scripted-api-key",
                    "name": "API key",
                    "_meta": {"api-key": {"provider": "scripted"}},
                },
            ]
        respond(message, result)
    elif method == "authenticate":
        method_id = message.get("params", {}).get("methodId")
        record("ACP_AUTH_RECORD", str(method_id))
        if method_id == "scripted-api-key" and os.environ.get("AGENT_KEY"):
            authenticated = True
            respond(message, {})
        else:
            send({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32000, "message": "no key for that method"},
            })
    elif method == "session/new":
        record("ACP_SESSION_NEW_PARAMS", json.dumps(message.get("params", {}), separators=(",", ":")))
        if os.environ.get("ACP_ECHO_SESSION_NEW"):
            print(json.dumps(message.get("params", {})), file=sys.stderr, flush=True)
        if mode == "auth" and not authenticated:
            send({
                "jsonrpc": "2.0",
                "id": message["id"],
                "error": {"code": -32000, "message": "Authentication required"},
            })
            continue
        opened = {"sessionId": session_id}
        if config_options is not None:
            opened["configOptions"] = config_options
        if legacy_models is not None:
            opened["models"] = legacy_models
        respond(message, opened)
        if os.environ.get("ACP_CONFIG_UPDATE"):
            config_options = json.loads(os.environ["ACP_CONFIG_UPDATE"])
            update({"sessionUpdate": "config_option_update", "configOptions": config_options})
    elif method in ("session/set_config_option", "session/set_model") and (
        config_options if method == "session/set_config_option" else legacy_models
    ) is not None:
        record_set(message)
        if os.environ.get("ACP_SET_ERROR"):
            fail(message, -32603, os.environ["ACP_SET_ERROR"])
        elif method == "session/set_config_option":
            set_config_option(message)
        else:
            set_model(message)
    elif method == "session/prompt":
        if mode == "replies":
            replies_turn(message)
            continue
        if mode == "tools":
            tools_turn(message)
        else:
            plain_turn(message)
        break
    elif method == "session/cancel":
        continue
    else:
        send({
            "jsonrpc": "2.0",
            "id": message.get("id"),
            "error": {"code": -32601, "message": "method not found"},
        })
