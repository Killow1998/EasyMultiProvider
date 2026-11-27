import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
from urllib.parse import urlsplit


if sys.argv[1] == "descendant":
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    with socket.socket(fileno=int(sys.argv[2])) as side:
        side.sendall(json.dumps({"phase": "tree", "child": os.getpid()}).encode() + b"\n")
        side.recv(1)
    sys.exit()

FIXTURE_PORT = int(sys.argv[1])
args = sys.argv[2:]


def arg(name):
    return args[args.index(name) + 1]


def gate(phase, **fields):
    side = socket.create_connection(("127.0.0.1", FIXTURE_PORT))
    side.sendall(json.dumps({"phase": phase, **fields}).encode() + b"\n")
    return side, side.makefile("rb")


def receive(reader):
    return json.loads(reader.readline())


if args[-3:] == ["auth", "status", "--json"]:
    if Path.cwd().parent.name.startswith("emp-claude-turn-"):
        side, reader = gate("auth")
        assert receive(reader) == "continue"
        reader.close()
        side.close()
    print(json.dumps({"loggedIn": True, "authMethod": "claude.ai",
                      "apiProvider": "firstParty", "email": "fixture@example.invalid"}))
    sys.exit()

if "--mcp-config" not in args:
    sys.exit(2)

mcp = json.loads(Path(arg("--mcp-config")).read_bytes())["mcpServers"]["emp_codex"]
url = urlsplit(mcp["url"])


def call(method, params):
    with_connection = http.client.HTTPConnection(url.hostname, url.port)
    with_connection.request("POST", url.path, json.dumps({
        "jsonrpc": "2.0", "id": 1, "method": method, "params": params,
    }), {**mcp["headers"], "Content-Type": "application/json"})
    response = with_connection.getresponse()
    assert response.status == 200, response.status
    result = json.load(response)["result"]
    with_connection.close()
    return result


context = call("prompts/get", {"name": "context"})
model = arg("--model")
system_prompt = Path(arg("--system-prompt-file")).read_text()
side, reader = gate("turn", model=model, context=context, system_prompt=system_prompt)
action = receive(reader)
if "hold_tree" in action:
    subprocess.Popen(
        [sys.executable, __file__, "descendant", str(side.fileno())],
        pass_fds=[side.fileno()],
    )
    signal.pause()
if "tool" in action:
    name, arguments = action["tool"]
    result = call("tools/call", {"name": "codex", "arguments": {
        "answer": "", "tool_calls": [{"type": "function_call", "name": name,
                                    "namespace": "", "arguments": arguments, "input": ""}],
    }})
    side.sendall(json.dumps({"phase": "tool_result", "result": result}).encode() + b"\n")
    action = receive(reader)
config = Path(os.environ["CLAUDE_CONFIG_DIR"]) / "projects" / "fixture"
config.mkdir(parents=True, exist_ok=True)
(config / (arg("--session-id") + ".jsonl")).write_text(json.dumps({
    "type": "assistant", "message": {"role": "assistant", "id": "fixture-result",
                                   "model": model, "usage": {"input_tokens": 4, "output_tokens": 3},
                                   "content": [{"type": "text", "text": action["finish"]}]},
}) + "\n")
command = json.loads(arg("--settings"))["hooks"]["Stop"][0]["hooks"][0]["command"]
subprocess.run(command, shell=True, check=True)
signal.pause()
