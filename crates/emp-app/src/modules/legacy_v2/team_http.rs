use super::runtime::V2Handle;
use crate::{
    app::ServerState,
    modules::legacy_v2::team::{Command, Failure},
    server::http::error::JsonReply,
};
use serde_json::Value;

pub(super) fn read(state: &ServerState, _worker: &V2Handle) -> JsonReply {
    render(state.backend.team.0.local_status())
}

pub(super) fn notices(state: &ServerState, _worker: &V2Handle) -> JsonReply {
    render(Ok(state.backend.team.0.notices()))
}

pub(super) fn command(
    state: &ServerState,
    path: &str,
    body: Value,
    _worker: &V2Handle,
) -> JsonReply {
    let command = Command::parse(
        path.strip_prefix("/api/team/").expect("team write path"),
        body,
    );
    render(state.backend.team.0.command(state, command))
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
