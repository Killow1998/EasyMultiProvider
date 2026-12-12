use super::{ActiveModule, DRAIN, Value};

pub(crate) fn drain(
    active: &ActiveModule,
    probes: &crate::server::ModuleHooks,
) -> std::result::Result<(), &'static str> {
    active.admission.pause(None).finish();
    active.team_client.cancel_queued();
    probes.team_draining();
    if active.team_management {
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
    probes.finish_team_drain()
}
