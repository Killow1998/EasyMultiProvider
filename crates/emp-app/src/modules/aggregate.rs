use super::{
    module_policy,
    planner::{self, Planner},
};
use crate::{
    app::ServerState,
    services::{accounts, catalog, current_headroom, request_preparation::RequestPreparationError},
};
use emp_domain::{ResolvedRoute, RouteResolutionError, RouteSource, resolve_route};
use emp_modules::{
    Module,
    aggregate_plan::{BindingPlan, Candidate, PLAN, Policy, Request, Source},
    peer::{CallError, PeerHandle},
};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
pub(crate) struct AggregateAvailability {
    cooldowns: Mutex<BTreeMap<String, Instant>>,
}

impl AggregateAvailability {
    fn cooling(&self) -> BTreeSet<String> {
        let now = Instant::now();
        self.cooldowns
            .lock()
            .map(|cooldowns| {
                cooldowns
                    .iter()
                    .filter(|(_, until)| **until > now)
                    .map(|(account, _)| account.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn clear(&self, account: &str) {
        if let Ok(mut cooldowns) = self.cooldowns.lock() {
            cooldowns.remove(account);
        }
    }

    pub(crate) fn record_source_result(
        &self,
        account: &str,
        success: bool,
        reason: &str,
        error: &str,
    ) {
        if success {
            self.clear(account);
            return;
        }
        let unavailable = matches!(
            reason,
            "quota_exhausted" | "rate_limited" | "payment_required" | "auth_rejected"
        ) || matches!(error, "rate_limit" | "auth");
        if unavailable && let Ok(mut cooldowns) = self.cooldowns.lock() {
            cooldowns.insert(
                account.to_owned(),
                Instant::now() + Duration::from_secs(300),
            );
        }
    }
}

pub(super) fn probe(peer: &PeerHandle) -> Result<(), CallError> {
    let candidate: Candidate = Candidate {
        id: "probe/model".into(),
        owner_id: "o0".into(),
        source: Source::Provider,
        cooling_down: false,
        headroom: None,
        subscription_plan: None,
    };
    planner::probe(
        peer,
        PLAN,
        Request {
            policy: Policy::Priority,
            candidates: vec![candidate],
        },
        |reply: Result<BindingPlan, String>| matches!(reply, Ok(plan) if plan.candidate_ids == ["probe/model"] && !plan.rotate),
    )
}

pub(super) fn resolve(
    state: &ServerState,
    config: &Value,
    body: &serde_json::Map<String, Value>,
    mut context: super::AccessContext<'_, '_>,
    catalog: Option<&Value>,
    prior: Option<&Value>,
) -> Option<Result<ResolvedRoute, RequestPreparationError>> {
    let empty = BTreeMap::new();
    let incoming = context.incoming.unwrap_or(&empty);
    let requested = body["model"].as_str()?;
    let group = config["model_groups"]
        .as_array()?
        .iter()
        .find(|group| group["id"] == requested)?;
    let Some(planner) = Planner::active(&state.backend.modules, Module::Aggregate, false) else {
        return Some(Err(RequestPreparationError::Route(
            RouteResolutionError::ProviderUnavailable(format!(
                "{requested}: Aggregate Routing is disabled"
            )),
        )));
    };
    Some((|| {
        let route_unavailable = |message| {
            RequestPreparationError::Route(RouteResolutionError::ProviderUnavailable(message))
        };
        let unavailable = || route_unavailable(requested.into());
        let original_unavailable = || {
            route_unavailable(format!(
                "{requested}: Auto Review requires the conversation's original aggregate source"
            ))
        };
        let header = |name: &str| {
            incoming
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        };
        let anchor = emp_context::request_history_anchor(body, incoming).ok();
        let guardian = crate::services::auto_review::is_guardian_request(incoming);
        let thread = guardian
            .then(|| header("x-codex-parent-thread-id"))
            .flatten()
            .or_else(|| {
                anchor
                    .as_ref()
                    .and_then(|anchor| anchor.thread_id.as_deref())
                    .or_else(|| header("session-id"))
            })
            .ok_or_else(|| {
                route_unavailable(format!(
                    "{requested}: send thread-id or session-id to keep the account fixed"
                ))
            })?;
        let caller = header("x-emp-caller-id").unwrap_or("local");
        let ledger = &state.backend.usage.ledger;
        let binding = if guardian {
            Some(
                ledger
                    .aggregate_binding(caller, thread, requested)
                    .map_err(|_| unavailable())?
                    .ok_or_else(original_unavailable)?,
            )
        } else {
            None
        };
        let original_owner = binding.as_ref().map(|binding| binding.owner.as_str());
        let prior_source = prior
            .and_then(|call| call["aggregate_source"].as_str())
            .or_else(|| binding.as_ref()?.source.as_deref());
        let policy = group["policy"]
            .as_str()
            .and_then(Policy::parse)
            .ok_or_else(unavailable)?;
        let mut routes = BTreeMap::new();
        let mut candidates = Vec::new();
        let mut owner_ids = BTreeMap::new();
        let cooling = state.backend.aggregate_availability.cooling();
        let native_quota = state.backend.quota.with_native_quota(Value::clone);
        let tier = body.get("service_tier").and_then(Value::as_str);
        let modules = module_policy(state);
        let vault = &state.backend.configuration.vault;
        let mut original_denial = None;
        let mut originals = Vec::new();
        for source in group["sources"].as_array().expect("normalized sources") {
            let source = source.as_str().expect("normalized source");
            if prior_source.is_some_and(|prior| prior != source) {
                continue;
            }
            let resolve = |config: &Value| {
                resolve_route(config, source, |config, slug, account| {
                    catalog::subscription_model(state, config, slug, account)
                })
            };
            let route = match resolve(config) {
                Ok(route) => route,
                Err(error) => {
                    if let Some(original) = original_owner {
                        original_denial = original_denial.or_else(|| {
                            modules.projected_route_denial(config, &error, |config| {
                                let route = resolve(config)?;
                                let account = &route.provider.value()["account"];
                                let identity = super::team::stored_identity(vault, account);
                                if identity
                                    .as_deref()
                                    .or_else(|| account["retained_identity"].as_str())
                                    == Some(original)
                                {
                                    Ok(route)
                                } else {
                                    Err(error.clone())
                                }
                            })
                        });
                    }
                    continue;
                }
            };
            if original_owner.is_none()
                && !modules.route_candidate(&route, tier, context.reborrow())
            {
                continue;
            }
            let (owner, quota, kind) = match route.source {
                RouteSource::ImplicitNative => {
                    let Some(auth) = accounts::native_auth_document(&state.backend.codex.auth_path)
                    else {
                        continue;
                    };
                    if let Some(key) = auth["OPENAI_API_KEY"]
                        .as_str()
                        .filter(|key| !key.is_empty())
                    {
                        let source = if emp_codex::configuration::local_auth::is_local(&auth) {
                            Source::LocalNativeApiKey
                        } else {
                            Source::NativeApiKey
                        };
                        (
                            emp_state::usage::identity_hash(&json!({"native_api_key":key})),
                            None,
                            source,
                        )
                    } else if emp_state::accounts::validate_auth_json(&auth)
                        .ok()
                        .and_then(|auth| emp_codex::account_auth_headers(&auth))
                        .is_some()
                    {
                        (
                            emp_state::accounts::account_auth_identity(&auth),
                            native_quota.as_ref(),
                            Source::Subscription,
                        )
                    } else {
                        continue;
                    }
                }
                RouteSource::SubscriptionAccount => {
                    let account = &route.provider.value()["account"];
                    let Some(owner) = (account["credential_status"] != "invalid")
                        .then(|| super::team::stored_identity(vault, account))
                        .flatten()
                    else {
                        let revoked_original_share = original_owner.is_some()
                            && account["retained_identity"].as_str() == original_owner;
                        if revoked_original_share {
                            let budget_owner = context.budget_owner(state);
                            original_denial = original_denial
                                .or_else(|| modules.check_route(&route, tier, &budget_owner).err());
                        }
                        continue;
                    };
                    let quota = config["accounts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|item| item["id"] == account["id"])
                        .and_then(|account| account.get("quota"));
                    (owner, quota, Source::Subscription)
                }
                _ => (
                    format!("provider:{}:{}", route.provider_id, route.upstream_model),
                    None,
                    Source::Provider,
                ),
            };
            if let Some(original) = original_owner {
                if owner == original {
                    originals.push((source, route, owner));
                }
                continue;
            }
            let next_owner_id = owner_ids.len();
            let owner_id = *owner_ids.entry(owner.clone()).or_insert(next_owner_id);
            candidates.push(Candidate {
                id: source.into(),
                owner_id: format!("o{owner_id}"),
                source: kind,
                cooling_down: cooling.contains(&owner),
                headroom: current_headroom(quota),
                subscription_plan: quota
                    .and_then(|quota| quota["plan_type"].as_str())
                    .map(str::to_owned),
            });
            routes.insert(source, (route, owner));
        }
        let (mut route, owner) = if original_owner.is_some() {
            if originals.is_empty() {
                return Err(original_denial
                    .map_or_else(original_unavailable, RequestPreparationError::TeamAccess));
            }
            let index = if originals.len() == 1 {
                0
            } else {
                let parent = crate::services::auto_review::conversation_route(state, incoming)
                    .map_err(RequestPreparationError::Route)?;
                originals
                    .iter()
                    .position(|(source, ..)| parent["aggregate_source"] == *source)
                    .ok_or_else(original_unavailable)?
            };
            let (_, route, owner) = originals.swap_remove(index);
            (route, owner)
        } else {
            let (plan, bindings) = planner
                .call_until::<Result<BindingPlan, String>, _>(
                    PLAN,
                    Request { policy, candidates },
                    context.deadline,
                )
                .and_then(std::convert::identity)
                .and_then(|plan| {
                    let mut seen_owners = BTreeSet::new();
                    let bindings = plan
                        .candidate_ids
                        .iter()
                        .map(|id| {
                            let (route, owner) = routes.get(id.as_str())?;
                            seen_owners
                                .insert(owner.as_str())
                                .then_some((owner.as_str(), route.requested_model.as_str()))
                        })
                        .collect::<Option<Vec<_>>>()
                        .filter(|bindings| !bindings.is_empty())
                        .ok_or("invalid_module_reply")?;
                    Ok((plan, bindings))
                })
                .map_err(|error| {
                    if error == "mixed_subscription_plans" {
                        route_unavailable(format!(
                            "{requested}: quota balance requires accounts on the same subscription plan"
                        ))
                    } else {
                        unavailable()
                    }
                })?;
            let index = ledger
                .bind_aggregate(caller, thread, requested, &bindings, plan.rotate)
                .map_err(|_| unavailable())?;
            routes
                .remove(plan.candidate_ids[index].as_str())
                .expect("validated candidate")
        };
        let source = route.requested_model.clone();
        route.requested_model = requested.into();
        let mut model = route.model.value().clone();
        model.insert("_emp_aggregate_source".into(), json!(source));
        model.insert("_emp_aggregate_owner".into(), json!(owner));
        let fallback;
        let catalog = match catalog {
            Some(catalog) => catalog,
            None => {
                let policy = module_policy(state);
                let hooks = context.captured_hooks(state);
                fallback = policy
                    .execution_catalog(
                        config,
                        state.lifecycle.test_hooks.catalog_now(),
                        Some(&hooks),
                        context.deadline,
                    )
                    .0;
                &fallback
            }
        };
        if let Some(entry) = catalog["models"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|entry| entry["slug"] == requested)
        {
            for field in [
                "context_window",
                "max_context_window",
                "auto_compact_token_limit",
            ] {
                if let Some(value) = entry.get(field) {
                    model.insert(field.into(), value.clone());
                }
            }
        }
        route.model = emp_domain::OpaqueJson::new(model).map_err(|_| unavailable())?;
        Ok(route)
    })())
}
