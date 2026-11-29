use super::{super::runtime::V2Handle, Command, Failure};
use crate::{app::ServerState, server::http::error::JsonReply};
use serde_json::Value;

pub(in crate::modules::legacy_v2) fn read(state: &ServerState, _worker: &V2Handle) -> JsonReply {
    render(state.backend.team.legacy_team_state.local_status())
}

pub(in crate::modules::legacy_v2) fn notices(state: &ServerState, _worker: &V2Handle) -> JsonReply {
    render(Ok(state.backend.team.legacy_team_state.notices()))
}

pub(in crate::modules::legacy_v2) fn command(
    state: &ServerState,
    path: &str,
    body: Value,
    worker: &V2Handle,
) -> JsonReply {
    let command = Command::parse(
        path.strip_prefix("/api/team/").expect("team write path"),
        body,
    );
    render(
        state
            .backend
            .team
            .legacy_team_state
            .command(state, command, worker),
    )
}

fn render(result: Result<Value, Failure>) -> JsonReply {
    match result {
        Ok(payload) => JsonReply::new(
            200,
            serde_json::to_vec(&payload).expect("workspace payload"),
        ),
        Err(Failure(status, code)) => JsonReply::error(
            status,
            "Workspace request could not be completed",
            Some(&code),
        ),
    }
    .with_header("Cache-Control", "no-store")
}
