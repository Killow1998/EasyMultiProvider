use emp_modules::team_host::{
    BudgetKind, BudgetNotice, BudgetOccurrence, BudgetStatus, Endpoint, Method, Operation,
};
use url::Url;

pub(super) fn endpoint(mut origin: Url, operation: Operation) -> Endpoint {
    use Method::{Get, Post};
    use Operation::*;

    let announcement_origin = (matches!(operation, IssueInvite) && origin.scheme() == "https")
        .then(|| origin.to_string());
    let (path, method) = match operation {
        Login => ("login", Post),
        Join => ("join", Post),
        JoinCode => ("join-code", Get),
        IssueInvite => ("join-code", Post),
        Status => ("status", Get),
        Members => ("members", Post),
        ListMembers => ("members", Get),
        MemberAccess => ("member-access", Post),
        RejectMember => ("reject-member", Post),
        RemoveMember => ("remove-member", Post),
        MemberTiers => ("member-tiers", Post),
        Budget => ("budget", Post),
        WeeklyBudget => ("weekly-budget", Post),
        BudgetStatus => ("budget-status", Get),
        Profiles => ("profiles", Get),
        Profile => ("profile", Post),
        ProfileVisibility => ("profile-visibility", Post),
        Heartbeat => ("heartbeat", Get),
        Subscriptions => ("subscriptions", Get),
        SubscriptionReminder => ("subscription-reminder", Post),
        Shares => ("shares", Get),
        Publish => ("publish", Post),
        PublishVersion => ("publish-version", Get),
        SharedServices => ("shared-services", Get),
        ReviewService => ("review-service", Post),
        RemoveService => ("remove-service", Post),
        ResetAuthority => ("reset-authority", Post),
        Usage => ("usage", Get),
        UsageFiltered => ("usage", Post),
        Report => ("report", Post),
        Overview => ("overview", Get),
        Audit => ("audit", Post),
        Handover => ("handover", Post),
        Backup => ("backup", Get),
        Logout => ("logout", Post),
    };
    origin.set_path(&format!("/workspace/v1/{path}"));
    Endpoint {
        url: origin.into(),
        method,
        announcement_origin,
    }
}

pub(super) fn workspace_origin(base: &str) -> Result<Url, &'static str> {
    let address = if base.contains("://") {
        base.to_owned()
    } else {
        format!("https://{base}")
    };
    let url = Url::parse(&address).map_err(|_| "invalid_team_url")?;
    let loopback = matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    if (url.scheme() != "https" && !(url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err("invalid_team_url");
    }
    Ok(url)
}

pub(super) fn identifier(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn budget_notice(
    status: BudgetStatus,
    previous: &[BudgetOccurrence],
    english: bool,
) -> Option<BudgetNotice> {
    let BudgetStatus {
        day,
        used,
        limit,
        kind,
    } = status;
    let (used, limit) = (used?, limit?);
    let reached = used >= limit;
    if (!reached && i128::from(used) * 10 < i128::from(limit) * 9)
        || previous
            .iter()
            .any(|entry| entry.day == day && (entry.reached || !reached))
    {
        return None;
    }
    let remaining = limit.saturating_sub(used).max(0);
    let title = if english {
        "EMP · Team budget"
    } else {
        "EMP · 团队预算"
    };
    let dollars = remaining as f64 / 1e9;
    let message = match (kind, english, reached) {
        (BudgetKind::DailyUsd, true, true) => "Daily team budget reached.".to_owned(),
        (BudgetKind::DailyUsd, true, false) => {
            format!("Approaching the daily team budget. US${dollars:.2} remaining.")
        }
        (BudgetKind::DailyUsd, false, true) => "已达到团队每日预算。".to_owned(),
        (BudgetKind::DailyUsd, false, false) => format!("接近团队每日预算，剩余 US${dollars:.2}。"),
        (BudgetKind::WeeklyUsd, true, true) => "Weekly team budget reached.".to_owned(),
        (BudgetKind::WeeklyUsd, true, false) => {
            format!("Approaching the weekly team budget. US${dollars:.2} remaining.")
        }
        (BudgetKind::WeeklyUsd, false, true) => "已达到团队每周预算。".to_owned(),
        (BudgetKind::WeeklyUsd, false, false) => {
            format!("接近团队每周预算，剩余 US${dollars:.2}。")
        }
    };
    Some(BudgetNotice {
        day,
        reached,
        used,
        limit,
        title: title.into(),
        message,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vps_origins_reject_nonlocal_http_and_url_components() {
        for base in [
            "http://workspace.example",
            "https://name:password@workspace.example",
            "https://workspace.example/nested",
            "https://workspace.example/?q=value",
            "https://workspace.example/#fragment",
            "ftp://workspace.example",
        ] {
            assert_eq!(workspace_origin(base), Err("invalid_team_url"), "{base}");
        }
        for (base, expected) in [
            ("workspace.example", "https://workspace.example/"),
            ("http://127.0.0.1:1234", "http://127.0.0.1:1234/"),
            ("http://[::1]:1234", "http://[::1]:1234/"),
        ] {
            assert_eq!(workspace_origin(base).unwrap().as_str(), expected);
        }
    }

    #[test]
    fn workspace_routes_preserve_vps_method_and_announcement_scope() {
        let origin = workspace_origin("workspace.example").unwrap();
        let issue = endpoint(origin.clone(), Operation::IssueInvite);
        assert_eq!(
            issue.url,
            "https://workspace.example/workspace/v1/join-code"
        );
        assert!(matches!(issue.method, Method::Post));
        assert_eq!(issue.announcement_origin.as_deref(), Some(origin.as_str()));
        let lookup = endpoint(origin.clone(), Operation::JoinCode);
        assert!(matches!(lookup.method, Method::Get));
        assert!(lookup.announcement_origin.is_none());
        let report = endpoint(origin.clone(), Operation::Report);
        assert_eq!(report.url, "https://workspace.example/workspace/v1/report");
        assert!(matches!(report.method, Method::Post));
        let backup = endpoint(origin, Operation::Backup);
        assert_eq!(backup.url, "https://workspace.example/workspace/v1/backup");
        assert!(matches!(backup.method, Method::Get));
    }

    #[test]
    fn budget_notices_warn_once_per_period_then_allow_a_reached_notice() {
        let weekly = |used| BudgetStatus {
            day: 17,
            used: Some(used),
            limit: Some(1_000_000_000),
            kind: BudgetKind::WeeklyUsd,
        };
        assert!(budget_notice(weekly(899_999_999), &[], true).is_none());
        let near = budget_notice(weekly(900_000_000), &[], true).unwrap();
        assert_eq!(
            near.message,
            "Approaching the weekly team budget. US$0.10 remaining."
        );
        let previous = [BudgetOccurrence {
            day: 17,
            reached: false,
        }];
        assert!(budget_notice(weekly(999_999_999), &previous, true).is_none());
        let reached = budget_notice(weekly(1_000_000_000), &previous, false).unwrap();
        assert_eq!(reached.message, "已达到团队每周预算。");
        assert!(
            budget_notice(
                weekly(1_100_000_000),
                &[BudgetOccurrence {
                    day: 17,
                    reached: true
                }],
                false
            )
            .is_none()
        );
    }
}
