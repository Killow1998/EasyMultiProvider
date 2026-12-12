use super::deadline;
use crate::support::http;
use serde_json::{Value, json};
use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpStream},
    os::fd::OwnedFd,
    path::Path,
    process::{Command, Stdio},
};

pub(super) const PORT: &str = "EMP_E2E_CLAUDE_PORT";
pub(super) const TEST: &str = "e2e::aero::claude::fake_claude::child_process";

fn gate(port: u16, event: Value) -> BufReader<TcpStream> {
    let mut socket = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
    writeln!(socket, "{event}").unwrap();
    BufReader::new(socket)
}

fn receive(side: &mut BufReader<TcpStream>) -> Value {
    let mut line = String::new();
    side.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn remain_until_terminated() -> ! {
    loop {
        std::thread::park();
    }
}

#[test]
fn child_process() {
    let Ok(port) = env::var(PORT) else { return };
    let args: Vec<_> = env::args().skip_while(|arg| arg != "--").skip(1).collect();
    if args == ["descendant"] {
        let mut socket = fs::File::from(rustix::io::dup(io::stdin()).unwrap());
        let event = json!({"phase":"tree", "child":std::process::id()});
        writeln!(socket, "{event}").unwrap();
        let _ = socket.read(&mut [0]).unwrap();
        return;
    }
    let port = port.parse().unwrap();
    let output = fs::OpenOptions::new()
        .write(true)
        .open("/dev/fd/3")
        .unwrap();
    if args.ends_with(&["auth".into(), "status".into(), "--json".into()]) {
        if env::current_dir()
            .unwrap()
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|name| name.to_string_lossy().starts_with("emp-claude-turn-"))
        {
            assert_eq!(
                receive(&mut gate(port, json!({"phase":"auth"}))),
                "continue"
            );
        }
        writeln!(
            &output,
            "{}",
            json!({"loggedIn":true, "authMethod":"claude.ai",
            "apiProvider":"firstParty", "email":"fixture@example.invalid"})
        )
        .unwrap();
        return;
    }
    if !args.iter().any(|arg| arg == "--mcp-config") {
        std::process::exit(2);
    }
    let arg = |name| args.windows(2).find(|pair| pair[0] == name).unwrap()[1].as_str();
    let mcp: Value = serde_json::from_slice(&fs::read(arg("--mcp-config")).unwrap()).unwrap();
    let mcp = &mcp["mcpServers"]["emp_codex"];
    let url = url::Url::parse(mcp["url"].as_str().unwrap()).unwrap();
    assert_eq!(url.host_str(), Some("127.0.0.1"));
    let mut headers = vec![("Content-Type", "application/json")];
    headers.extend(
        mcp["headers"]
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str().unwrap())),
    );
    let call = |method, params| {
        let body = json!({"jsonrpc":"2.0", "id":1, "method":method, "params":params});
        let reply = http::http_before(
            url.port().unwrap(),
            "POST",
            url.path(),
            &headers,
            body.to_string().as_bytes(),
            &deadline(),
        );
        assert_eq!(reply.status, 200, "{}", reply.text());
        reply
            .json()
            .as_object_mut()
            .unwrap()
            .remove("result")
            .unwrap()
    };
    let model = arg("--model");
    let mut side = gate(
        port,
        json!({"phase":"turn", "model":model,
        "context":call("prompts/get", json!({"name":"context"})),
        "system_prompt":fs::read_to_string(arg("--system-prompt-file")).unwrap()}),
    );
    let mut action = receive(&mut side);
    if action.get("hold_tree").is_some() {
        let socket = OwnedFd::from(side.get_ref().try_clone().unwrap());
        let mut child = Command::new("/bin/sh");
        child
            .args(["-c", "trap '' HUP; exec \"$@\"", "fixture"])
            .arg(env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture", "--", "descendant"])
            .stdin(Stdio::from(socket));
        let mut child = child.spawn().unwrap();
        child.wait().unwrap();
        remain_until_terminated();
    }
    if let Some(tool) = action.get("tool") {
        let result = call(
            "tools/call",
            json!({"name":"codex", "arguments":{
                "answer":"", "tool_calls":[{"type":"function_call", "name":tool[0],
                    "namespace":"", "arguments":tool[1], "input":""}]
            }}),
        );
        writeln!(
            side.get_mut(),
            "{}",
            json!({"phase":"tool_result", "result":result})
        )
        .unwrap();
        action = receive(&mut side);
    }
    let config = Path::new(&env::var_os("CLAUDE_CONFIG_DIR").unwrap()).join("projects/fixture");
    fs::create_dir_all(&config).unwrap();
    let transcript = json!({"type":"assistant", "message":{"role":"assistant", "id":"fixture-result",
        "model":model, "usage":{"input_tokens":4, "output_tokens":3},
        "content":[{"type":"text", "text":action["finish"]}]}});
    fs::write(
        config.join(format!("{}.jsonl", arg("--session-id"))),
        format!("{transcript}\n"),
    )
    .unwrap();
    let settings: Value = serde_json::from_str(arg("--settings")).unwrap();
    let hook = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap();
    assert!(
        Command::new("/bin/sh")
            .args(["-c", hook])
            .stdout(output)
            .status()
            .unwrap()
            .success()
    );
    remain_until_terminated();
}
