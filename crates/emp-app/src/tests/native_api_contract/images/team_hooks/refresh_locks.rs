//! Quota refreshes of a projected account wait in the credential migration lock order.
use super::*;
use crate::services::accounts::{edit_account_credentials, quota_refresh_lock};
use crate::services::quota::{commands, refresh_account_serialized};
use std::sync::Arc;

#[cfg(unix)]
#[test]
fn replacement_quota_refresh_waits_in_migration_lock_order() {
    let directory = emp_test_support::fixture_dir().unwrap();
    let root = directory.path().canonicalize().unwrap();
    let vault = emp_state::VaultStore::from_sources(None, &root.join("state/master.key")).unwrap();
    let auth = json!({"tokens":{"access_token":"fixture-token","account_id":"fixture-upstream"}});
    let personal = "z-local";
    let shared = SHARED;
    let store = root.join("state/accounts");
    let personal_auth = store.join(personal).join("auth.json.enc");
    let shared_auth = store.join(shared).join("auth.json.enc");
    for path in [&personal_auth, &shared_auth] {
        vault.write_encrypted_json(path, &auth).unwrap();
    }
    let config = root.join("config.json");
    std::fs::write(&config, json!({
        "codex_base_url":"http://127.0.0.1:9/v1","account_store_path":store,
        "accounts":[
            {"id":personal,"name":"Local","prefix":personal,"auth_file":personal_auth,"credential_status":"invalid"},
            {"id":shared,"name":"Shared","prefix":"shared","auth_file":shared_auth,"workspace_shared":true},
        ],
    }).to_string()).unwrap();
    let server = ServerHandle::start_with_config_options(
        std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
        0,
        &config,
        "/bin/false",
        root.join("codex/auth.json"),
    )
    .unwrap();
    let team = install_hooks(
        &server,
        &root,
        "team",
        project(json!({(personal):shared})),
        allow(),
        |_| Ok(Value::Null),
    );
    let state = &server.state;
    assert_eq!(
        crate::modules::module_policy(state)
            .refresh_target(personal)
            .unwrap()
            .replacement
            .as_deref(),
        Some(shared)
    );
    let personal_lock = quota_refresh_lock(state, personal).unwrap();
    let shared_lock = quota_refresh_lock(state, shared).unwrap();

    for manual in [false, true] {
        let shared_guard = shared_lock.lock().unwrap();
        let shared_count = Arc::strong_count(&shared_lock);
        let state = Arc::clone(state);
        let (done_tx, done_rx) = mpsc::channel();
        let refresh = std::thread::spawn(move || {
            if manual {
                let _ = commands::execute(None, &state, personal, commands::QuotaCommand::Refresh);
            } else {
                let _ = refresh_account_serialized(&state, personal);
            }
            done_tx.send(()).unwrap();
        });
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        while Arc::strong_count(&shared_lock) == shared_count && !deadline.is_expired() {
            #[expect(
                clippy::disallowed_methods,
                reason = "配置锁占用没有通知接口，以固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(5));
        }
        let queued_for_shared =
            !deadline.is_expired() && Arc::strong_count(&shared_lock) > shared_count;
        let personal_is_free = personal_lock.try_lock().is_ok();
        drop(shared_guard);
        done_rx.recv_timeout(Duration::from_secs(15)).unwrap();
        refresh.join().unwrap();
        assert!(queued_for_shared);
        assert!(
            personal_is_free,
            "the refresh acquired the later lock first"
        );
    }

    assert_eq!(
        edit_account_credentials(state, |_| true, |_| true),
        Some(true)
    );
    server.shutdown().unwrap();
    drop(team);
}
