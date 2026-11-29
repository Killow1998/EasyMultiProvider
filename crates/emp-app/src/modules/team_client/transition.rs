use super::{ActiveModule, DRAIN, Value, uses_team_routes};

pub(crate) fn drain(
    active: &ActiveModule,
    probes: &crate::server::ModuleHooks,
) -> std::result::Result<(), &'static str> {
    active.team_client.admissions().stopping = true;
    probes.team_draining();
    if uses_team_routes(active) {
        match active
            .connection
            .start_request(DRAIN, Value::Null)
            .and_then(|pending| pending.wait_until(None))
        {
            Ok(_)
            | Err(
                emp_modules::peer::CallError::Disconnected
                | emp_modules::peer::CallError::RequestNotSent,
            ) => {}
            Err(_) => return Err("module_unavailable"),
        }
    }
    let client = &active.team_client;
    drop(
        client
            .completed
            .wait_while(client.admissions(), |admissions| {
                admissions
                    .operations
                    .values()
                    .any(|operation| operation.lease.is_some())
            })
            .expect("Team management operations"),
    );
    probes.finish_team_drain()
}
