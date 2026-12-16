use serde_json::Value;
use std::collections::BTreeSet;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Endpoint<'a> {
    Call(&'static str, &'a str),
    Output(&'static str, &'a str),
}

fn hosted_search(kind: &str, item: &Value) -> bool {
    matches!(kind, "tool_search_call" | "tool_search_output") && item["execution"] == "server"
}

impl<'a> Endpoint<'a> {
    fn from_type(kind: &str, id: &'a str) -> Option<Self> {
        Some(match kind {
            "function_call" | "tool_call" => Self::Call("function_call_output", id),
            "function_call_output" | "tool_result" | "tool_output" | "mcp_tool_result" => {
                Self::Output("function_call_output", id)
            }
            "custom_tool_call" => Self::Call("custom_tool_call_output", id),
            "custom_tool_call_output" => Self::Output("custom_tool_call_output", id),
            "tool_search_call" => Self::Call("tool_search_output", id),
            "tool_search_output" => Self::Output("tool_search_output", id),
            _ => return None,
        })
    }

    pub(crate) fn from_wire(item: &'a Value) -> Option<Self> {
        let kind = item["type"].as_str()?;
        if hosted_search(kind, item) {
            return None;
        }
        let id = item
            .get("call_id")
            .or_else(|| item.get("callId"))?
            .as_str()?;
        Self::from_type(kind, id)
    }

    fn counterpart(self) -> Self {
        match self {
            Self::Call(kind, id) => Self::Output(kind, id),
            Self::Output(kind, id) => Self::Call(kind, id),
        }
    }
}

pub(super) fn project_unpaired_tools(items: &mut [Value]) {
    let endpoints: BTreeSet<_> = items.iter().filter_map(Endpoint::from_wire).collect();
    let unpaired: Vec<_> = items
        .iter()
        .enumerate()
        .filter_map(|(i, item)| {
            let endpoint = Endpoint::from_wire(item)?;
            (!endpoints.contains(&endpoint.counterpart())).then_some(i)
        })
        .collect();
    for index in unpaired {
        items[index] = crate::wire::tool_message(items[index].take());
    }
}
