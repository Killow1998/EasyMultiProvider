//! Request gates shared by every Team write route.

use super::*;
use emp_modules::Module;

pub(crate) async fn assert_team_write_gate_errors(server: &crate::lifecycle::ServerHandle) {
    let address = server.local_addr();
    let port = address.port();
    let session = format!("X-EMP-Session: {}", server.session_token());
    let path = "/api/team/members";
    let cases = [
        (json_request(port, path, &[], b"{"), 401, None),
        (
            json_request(port, path, &["Origin: https://foreign.invalid"], b"["),
            401,
            None,
        ),
        (json_request(port, path, &[&session], b"[]"), 400, None),
        (json_request(port, path, &[&session], b"{"), 400, None),
        (
            request(
                port,
                "POST",
                path,
                &[
                    &session,
                    "Content-Type: application/json",
                    "Content-Length: 5242881",
                ],
                b"",
            ),
            413,
            Some("request_too_large"),
        ),
    ];
    for (wire, status, code) in cases {
        let reply = json_body(&assert_wire(address, &wire, false, status).await);
        assert_eq!(reply["error"]["code"].as_str(), code, "{reply}");
    }
    assert!(
        server
            .state
            .lifecycle
            .updates()
            .drain_for_test(wire_timeout())
            .await
    );
    let bad = json_request(port, path, &[], b"{");
    let updating = json_body(&assert_wire(address, &bad, false, 503).await);
    assert_eq!(updating["error"]["code"], "updating");
    let modules = server.state.backend.modules.clone();
    tokio::task::spawn_blocking(move || modules.mark_unavailable(Module::Team, "fixture-disabled"))
        .await
        .unwrap();
    let disabled = json_body(&assert_wire(address, &bad, false, 404).await);
    assert_eq!(disabled["error"]["code"], "module_disabled");
}
