use super::*;
use emp_modules::team_hooks::CredentialSource;
use serde_json::json;

#[test]
fn catalog_keeps_only_usable_team_routes_and_leaves_personal_routes_alone() {
    use emp_modules::team_hooks::CatalogEntry;

    let snapshot = || CatalogSnapshot {
        entries: vec![
            CatalogEntry {
                id: "shared-account/demo".into(),
                source: CatalogSource::Account("team-shared".into()),
                owner: Some("team".into()),
            },
            CatalogEntry {
                id: "shared-provider/demo".into(),
                source: CatalogSource::Provider("team-shared".into()),
                owner: Some("team".into()),
            },
            CatalogEntry {
                id: "missing-account/demo".into(),
                source: CatalogSource::Account("team-missing".into()),
                owner: Some("team".into()),
            },
            CatalogEntry {
                id: "untracked-provider/demo".into(),
                source: CatalogSource::Provider("team-untracked".into()),
                owner: None,
            },
            CatalogEntry {
                id: "personal/demo".into(),
                source: CatalogSource::Account("personal".into()),
                owner: None,
            },
        ],
    };
    let mut active = profile("member", true);
    let only_missing = ["missing-account/demo"];
    let unavailable = [
        "shared-account/demo",
        "shared-provider/demo",
        "missing-account/demo",
    ];
    assert_eq!(project_catalog(&active, snapshot()).hide, only_missing);
    assert_eq!(
        project_catalog(&profile("member", false), snapshot()).hide,
        unavailable
    );
    let shared = active.imported.get_mut("team-shared").unwrap();
    shared.expires_at = None;
    assert_eq!(project_catalog(&active, snapshot()).hide, unavailable);
    let shared = active.imported.get_mut("team-shared").unwrap();
    shared.expires_at = Some(1);
    assert_eq!(project_catalog(&active, snapshot()).hide, unavailable);
    let shared = active.imported.get_mut("team-shared").unwrap();
    shared.expires_at = Some(253402300799);
    shared.available = false;
    assert_eq!(project_catalog(&active, snapshot()).hide, unavailable);
    let shared = active.imported.get_mut("team-shared").unwrap();
    shared.available = true;
    shared.workspace = "other".into();
    assert_eq!(project_catalog(&active, snapshot()).hide, unavailable);
    active.session = None;
    assert_eq!(project_catalog(&active, snapshot()).hide, unavailable);
}

fn profile(role: &str, sync: bool) -> Profile {
    let mut profile: Profile = serde_json::from_value(json!({
        "session":{"base":"https://workspace.example","token":"fixture","identity":{
            "workspace":{"id":"workspace"},"member":{"id":"member","role":role,"sync":sync},
            "native_usage":[{"share":"1234567890abcdef1234567890abcdef","account_identity":"native-user"}]
        }},
        "imported":{"team-shared":{"workspace":"workspace","share":"share","version":3,"available":true,
            "expires_at":253402300799i64,"account_identity":"shared-user"}}
    })).unwrap();
    profile.device = "device".into();
    profile
}

fn facts(
    operation: AccessOperation,
    id: &str,
    shared: bool,
    identity: Option<&str>,
    tier: Option<&str>,
) -> AccessFacts {
    serde_json::from_value(json!({
        "caller":null,"operation":operation,"route_source":"subscription_account","selected_account":"personal",
        "credential_source":CredentialSource {id:id.into(), shared, projected: shared, identity:identity.map(str::to_owned)},
        "model":"test","forwarded_tier":tier,"english":true
    })).unwrap()
}

#[test]
fn project_prefers_usable_later_expiry_and_only_admin_can_reset() {
    let snapshot = || {
        serde_json::from_value(json!({"accounts":{
        "personal":{"shared":false,"enabled":true,"invalid":false,"identity":"shared-user","expires_at":1},
        "unrelated":{"shared":false,"enabled":true,"invalid":true,"identity":"unrelated-user","expires_at":1},
        "team-shared":{"shared":true,"enabled":true,"invalid":false,"identity":"shared-user","expires_at":253402300799i64}
    }})).unwrap()
    };
    let member = project(&profile("member", true), snapshot());
    assert_eq!(
        member.credentials,
        BTreeMap::from([("personal".into(), "team-shared".into())])
    );
    assert!(member.permissions["team-shared"].available);
    assert!(!member.permissions["team-shared"].reset_allowed);
    let admin = project(&profile("team_admin", true), snapshot());
    assert!(admin.permissions["team-shared"].reset_allowed);
    let revoked = project(&profile("team_admin", false), snapshot());
    assert!(revoked.credentials.is_empty());
    assert!(!revoked.permissions["team-shared"].available);
}

#[test]
fn final_access_checks_actual_credential_and_tier_before_budget() {
    let profile = profile("member", true);
    for (tier, denied) in [("priority", Denied::Fast), ("ultrafast", Denied::Ultrafast)] {
        let projected = facts(
            AccessOperation::Responses,
            "team-shared",
            true,
            Some("shared-user"),
            Some(tier),
        );
        assert_eq!(
            decide(&profile, &projected, |_, _| panic!(
                "tier was denied before budget"
            ))
            .unwrap_err(),
            denied
        );
        let personal = facts(
            AccessOperation::Responses,
            "personal",
            false,
            Some("shared-user"),
            Some(tier),
        );
        assert!(
            decide(&profile, &personal, |_, _| panic!(
                "personal call has no budget"
            ))
            .unwrap()
            .is_none()
        );
    }
    let projected = facts(
        AccessOperation::Responses,
        "team-shared",
        true,
        Some("shared-user"),
        None,
    );
    let usage = decide(&profile, &projected, |_, _| Ok(()))
        .unwrap()
        .unwrap();
    assert_eq!(
        (usage.scope.as_str(), usage.share.as_str()),
        ("workspace:member:device", "share")
    );
}

#[test]
fn candidate_checks_share_but_never_queries_budget() {
    let candidate = facts(AccessOperation::Candidate, "team-shared", true, None, None);
    assert!(
        decide(&profile("member", true), &candidate, |_, _| panic!(
            "candidate budget"
        ))
        .unwrap()
        .is_none()
    );
    assert_eq!(
        decide(&profile("member", false), &candidate, |_, _| panic!(
            "revoked budget"
        ))
        .unwrap_err(),
        Denied::ShareUnavailable
    );
    let personal = facts(
        AccessOperation::Candidate,
        "personal",
        false,
        Some("native-user"),
        Some("fast"),
    );
    assert_eq!(
        decide(&profile("member", true), &personal, |_, _| panic!(
            "candidate budget"
        ))
        .unwrap_err(),
        Denied::Fast,
    );
}

#[test]
fn native_grant_budgets_search_and_realtime_without_tier_gate() {
    let profile = profile("member", true);
    for operation in [AccessOperation::Search, AccessOperation::Realtime] {
        let facts = facts(
            operation,
            "codex-native",
            false,
            Some("native-user"),
            Some("priority"),
        );
        let usage = decide(&profile, &facts, |_, _| Ok(())).unwrap().unwrap();
        assert_eq!(usage.share, "1234567890abcdef1234567890abcdef");
        assert_eq!(
            decide(&profile, &facts, |_, _| Err(Denied::WeeklyBudgetReached)).unwrap_err(),
            Denied::WeeklyBudgetReached
        );
    }
}

#[test]
fn implicit_native_keeps_the_budget_but_skips_the_tier_gate() {
    let profile = profile("member", true);
    let mut implicit = facts(
        AccessOperation::Responses,
        "codex-native",
        false,
        Some("native-user"),
        Some("priority"),
    );
    implicit.route_source = RouteSource::ImplicitNative;
    let usage = decide(&profile, &implicit, |_, _| Ok(())).unwrap().unwrap();
    assert_eq!(usage.share, "1234567890abcdef1234567890abcdef");
    assert_eq!(
        decide(&profile, &implicit, |_, _| Err(Denied::WeeklyBudgetReached)).unwrap_err(),
        Denied::WeeklyBudgetReached
    );
    implicit.route_source = RouteSource::SubscriptionAccount;
    assert_eq!(
        decide(&profile, &implicit, |_, _| panic!(
            "tier was denied before budget"
        ))
        .unwrap_err(),
        Denied::Fast
    );
}

#[test]
fn reset_and_migration_keep_administrator_and_online_authority() {
    let profile_admin = profile("vps_admin", true);
    for operation in [AccessOperation::Reset, AccessOperation::Migration] {
        let facts = facts(operation, "team-shared", true, None, None);
        assert!(
            decide(&profile("member", true), &facts, |_, _| panic!(
                "non-admin authority"
            ))
            .is_err()
        );
        assert_eq!(
            decide(&profile_admin, &facts, |_, _| Err(Denied::ShareUnavailable)).unwrap_err(),
            Denied::ShareUnavailable
        );
        assert!(
            decide(&profile_admin, &facts, |actual, _| {
                match (actual, operation) {
                    (RemoteCheck::Reset(record), AccessOperation::Reset) => {
                        assert_eq!((&*record.share, record.version), ("share", 3));
                    }
                    (RemoteCheck::Migration, AccessOperation::Migration) => {}
                    _ => panic!("unexpected remote authorization"),
                }
                Ok(())
            })
            .unwrap()
            .is_none()
        );
    }
}
