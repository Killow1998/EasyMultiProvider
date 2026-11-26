use super::*;

#[test]
fn weekly_budget_supersedes_daily_and_limit_is_inclusive() {
    let enforce = |value| serde_json::from_value::<Budgets>(value).unwrap().enforce();
    assert_eq!(
        enforce(json!({"day":1,"used":2,"limit":2})),
        Err(Denied::DailyBudgetReached)
    );
    assert_eq!(
        enforce(
            json!({"day":1,"used":2,"limit":2,"weekly":{"day":1,"used":2,"limit":3,"kind":"weekly_usd"}})
        ),
        Ok(())
    );
    assert_eq!(
        enforce(
            json!({"day":1,"used":0,"limit":2,"weekly":{"day":1,"used":3,"limit":3,"kind":"weekly_usd"}})
        ),
        Err(Denied::WeeklyBudgetReached)
    );
}

#[test]
fn budget_maps_workspace_permission_failures_separately_from_network_failures() {
    for status in [401, 403] {
        assert_eq!(
            budget_failure(failure(status, "fixture")),
            Denied::ShareUnavailable
        );
    }
    assert_eq!(
        budget_failure(failure(503, "fixture")),
        Denied::BudgetUnavailable
    );
}
