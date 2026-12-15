use super::{Error, Role, items};
use emp_mod_aero_api3::store::python_json;
use serde_json::{Value, json, value::to_raw_value};
use std::collections::BTreeSet;

pub const EXIT: &str = "exit_plan_mode";
pub const ENTER: &str = "enter_plan_mode";

fn function(name: &str, description: &str, properties: Value) -> Value {
    let required: Vec<_> = properties.as_object().unwrap().keys().collect();
    json!({"type":"function", "name":name, "description":description, "parameters":{
        "type":"object", "required":required, "additionalProperties":false, "properties":properties
    }})
}

pub fn offered(role: Role, review: bool, tools: &[Value]) -> Vec<Value> {
    let string = json!({"type":"string"});
    match role {
        Role::Planner => vec![
            function(
                "aero_read_file",
                "Read a text file through Codex, with one-based offset and at most 400 lines.",
                json!({
                    "path":string, "offset":{"type":"integer","minimum":1},
                    "limit":{"type":"integer","minimum":1,"maximum":400}
                }),
            ),
            function(
                "aero_list_files",
                "List files under a directory through Codex using ripgrep.",
                json!({"path":string}),
            ),
            function(
                "aero_search",
                "Search a directory or file through Codex with a ripgrep expression.",
                json!({"pattern":string,"path":string}),
            ),
            function(
                EXIT,
                "Hand the shared conversation and complete plan to the executor.",
                json!({"plan":string}),
            ),
        ],
        Role::Executor => {
            let mut tools = if review { Vec::new() } else { tools.to_vec() };
            tools.push(function(
                ENTER,
                "Hand back to the planner with verified progress, issues and remaining work.",
                json!({"reason":string}),
            ));
            tools
        }
    }
}

pub fn leaf(name: &str) -> &str {
    name.rsplit('.').next().unwrap()
}

pub fn filtered(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            if matches!(
                leaf(tool["name"].as_str().unwrap_or_default()),
                "collaboration"
                    | "multi_agent_v1"
                    | "multi_agent_v2"
                    | "spawn_agent"
                    | "spawn_agents_on_csv"
                    | "send_message_to_thread"
                    | "create_thread"
            ) {
                return None;
            }
            let mut tool = tool.clone();
            if tool["type"] == "namespace" {
                let children = filtered(items(&tool["tools"]));
                if children.is_empty() {
                    return None;
                }
                tool["tools"] = json!(children);
            }
            Some(tool)
        })
        .collect()
}

fn insert(names: &mut BTreeSet<String>, tools: &[Value], prefix: &str) {
    for tool in tools {
        let name = tool["name"].as_str().unwrap_or("tool_search");
        if tool["type"] == "namespace" {
            insert(names, items(&tool["tools"]), &format!("{prefix}{name}."));
        } else if tool["name"].is_string() || tool["type"] == "tool_search" {
            names.insert(format!("{prefix}{name}"));
        }
    }
}

pub fn names(tools: &[Value], history: &[Value]) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    insert(&mut names, tools, "");
    for item in history {
        if matches!(
            item["type"].as_str(),
            Some("additional_tools" | "tool_search_output")
        ) {
            for tool in items(&item["tools"]) {
                if tool["type"] == "namespace"
                    && let Some(name) = tool["name"].as_str()
                {
                    names.retain(|current| {
                        !current
                            .strip_prefix(name)
                            .is_some_and(|suffix| suffix.starts_with('.'))
                    });
                }
            }
            insert(&mut names, &filtered(items(&item["tools"])), "");
        } else if item["role"] == "developer" {
            for part in items(&item["content"]) {
                let text = part["text"].as_str().unwrap_or_default();
                let removed: Option<Vec<Vec<&str>>> = text.split("\n\n").map(|section| {
                    let (header, lines) = section.split_once('\n')?;
                    if !matches!(header, "The following tools are no longer available. Do not call them:" |
                        "The following namespaces are no longer available. Do not call tools in them unless those tools are declared in a later update:") {
                        return None;
                    }
                    lines.lines().map(|line| line.strip_prefix("- ").filter(|name| !name.is_empty())).collect()
                }).collect();
                if part["type"] == "input_text"
                    && let Some(removed) = removed
                {
                    names.retain(|current| {
                        !removed.iter().flatten().any(|old| {
                            current
                                .strip_prefix(old)
                                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with('.'))
                        })
                    });
                }
            }
        }
    }
    names
}

pub fn call_name(call: &Value) -> String {
    let name = call["name"]
        .as_str()
        .unwrap_or(if call["type"] == "tool_search_call" {
            "tool_search"
        } else {
            ""
        });
    match call["namespace"].as_str().filter(|name| !name.is_empty()) {
        Some(namespace) => format!("{namespace}.{name}"),
        None => name.to_owned(),
    }
}

pub fn arguments(call: &Value) -> Value {
    serde_json::from_str(call["arguments"].as_str().unwrap_or_default()).unwrap_or(Value::Null)
}

pub fn translate(call: &Value, names: &BTreeSet<String>) -> Result<Value, Error> {
    let args = arguments(call);
    let quote = |field| {
        args[field]
            .as_str()
            .and_then(|text| shlex::try_quote(text).ok())
            .ok_or_else(|| {
                Error::aero(
                    400,
                    "file path or search pattern must be a string without NUL",
                )
            })
    };
    let path = quote("path")?;
    let command = match call["name"].as_str() {
        Some("aero_read_file") => {
            let (Some(offset), Some(limit)) = (args["offset"].as_u64(), args["limit"].as_u64())
            else {
                return Err(Error::aero(400, "read offset and limit must be integers"));
            };
            if offset == 0 || !(1..=400).contains(&limit) {
                return Err(Error::aero(
                    400,
                    "read offset must be positive and limit must be 1..400",
                ));
            }
            format!(
                "sed -n '{offset},{}p' -- {path}",
                u128::from(offset) + u128::from(limit) - 1
            )
        }
        Some("aero_list_files") => format!("rg --files --hidden -g '!.git' -- {path}"),
        _ => format!("rg -n --max-count 100 -- {} {path}", quote("pattern")?),
    };
    for shell in ["exec_command", "shell_command", "shell", "exec"] {
        if let Some(name) = names.iter().find(|name| leaf(name) == shell) {
            let args = match shell {
                "exec_command" | "exec" => json!({"cmd":command,"max_output_tokens":6000}),
                "shell_command" => json!({"command":command,"timeout_ms":10000}),
                _ => json!({"command":["bash","-c",command],"timeout_ms":10000}),
            };
            let args = python_json(&to_raw_value(&args)?)?;
            return Ok(if shell == "exec" {
                json!({"type":"custom_tool_call","call_id":call["call_id"],"name":name,
                    "input":format!("text(await tools.exec_command({args}));")})
            } else {
                json!({"type":"function_call","call_id":call["call_id"],"name":name,"arguments":args})
            });
        }
    }
    Err(Error::aero(
        400,
        "Codex must expose a shell tool or Code Mode for file reads",
    ))
}
