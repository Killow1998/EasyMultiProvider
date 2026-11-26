use crate::{
    app::ServerState, modules::callbacks::CallbackCancel, server::http::error::EntryError,
    services::request_outcome::RequestGuard,
};
use emp_modules::{
    host::{
        Account, AccountSnapshot, DECISION_CONTEXT_HEADERS, DecisionApi, UpstreamCall,
        UpstreamMethod, UpstreamReply,
    },
    manifest::RouteAuth,
};
use emp_transport::HttpMethod;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::OnceLock};
use url::Url;

const ACCOUNT_DENIED: EntryError = EntryError::Json(
    403,
    "module account is unavailable for this operation",
    None,
);
const NETWORK_ERROR: EntryError = EntryError::Json(
    503,
    "Cannot connect to the decision service",
    Some("network_error"),
);
const BODY_ERROR: EntryError = EntryError::Json(
    502,
    "Decisions response is incomplete or too large",
    Some("protocol_error"),
);

pub(crate) struct AccountOperation {
    pub(super) reference: String,
    pub(super) scope: AccountScope,
    pub(super) accounts: OnceLock<Result<OperationAccounts, ()>>,
}

pub(crate) struct AccountScope {
    pub(crate) auth: RouteAuth,
    pub(crate) incoming: BTreeMap<String, String>,
}

pub(super) struct OperationAccounts {
    snapshot: AccountSnapshot,
    providers: BTreeMap<String, Value>,
}

impl AccountOperation {
    pub(crate) fn snapshot(&self, state: &ServerState) -> Result<&AccountSnapshot, EntryError> {
        let accounts = self.accounts.get_or_init(|| {
            let config = state.backend.configuration.read()?;
            let mut providers = BTreeMap::new();
            let accounts = config["providers"]
                .as_array()
                .expect("normalized providers")
                .iter()
                .map(|provider| {
                    let id = provider["id"].as_str().expect("normalized provider ID");
                    let reference =
                        format!("{:x}", Sha256::digest(format!("{}:{id}", self.reference)));
                    let base_url = provider["base_url"].as_str().unwrap_or_default();
                    let auth_mode = provider["auth_mode"]
                        .as_str()
                        .expect("normalized auth mode");
                    let execution_backend = provider["execution_backend"].as_str();
                    let enabled = provider["enabled"] != false;
                    if enabled
                        && auth_mode == "api_key"
                        && execution_backend != Some("claude_cli")
                        && !crate::modules::legacy_policy(state).shared_subscription(id)
                    {
                        providers.insert(reference.clone(), provider.clone());
                    }
                    Account {
                        id: id.into(),
                        reference,
                        enabled,
                        auth_mode: auth_mode.into(),
                        execution_backend: execution_backend.map(str::to_owned),
                        base_url: base_url.into(),
                        decision_api: provider["decision_api"].as_object().map(|api| DecisionApi {
                            protocol: api["protocol"]
                                .as_str()
                                .expect("normalized decision protocol")
                                .into(),
                            model: api["model"]
                                .as_str()
                                .expect("normalized decision model")
                                .into(),
                        }),
                    }
                })
                .collect();
            Ok(OperationAccounts {
                snapshot: AccountSnapshot { accounts },
                providers,
            })
        });
        accounts
            .as_ref()
            .map(|accounts| &accounts.snapshot)
            .map_err(|_| EntryError::internal())
    }

    pub(crate) fn call(
        &self,
        state: &ServerState,
        call: UpstreamCall,
        cancellation: &CallbackCancel,
        request_id: Option<String>,
    ) -> Result<UpstreamReply, EntryError> {
        let provider = self
            .accounts
            .get()
            .and_then(|accounts| accounts.as_ref().ok())
            .and_then(|accounts| accounts.providers.get(&call.account))
            .ok_or(ACCOUNT_DENIED)?;
        let target = Url::parse(&call.target)
            .ok()
            .filter(|target| {
                Url::parse(provider["base_url"].as_str().expect("configured base URL"))
                    .is_ok_and(|base| base.origin() == target.origin())
            })
            .ok_or(EntryError::Json(
                403,
                "module upstream target is outside the account origin",
                None,
            ))?;
        let mut headers = call.headers;
        if headers.keys().any(|name| {
            !DECISION_CONTEXT_HEADERS
                .iter()
                .any(|allowed| name.eq_ignore_ascii_case(allowed))
        }) {
            return Err(EntryError::Json(
                403,
                "module upstream header is not allowed",
                None,
            ));
        }
        let (method, limit) = match (self.scope.auth, call.method, call.body.as_ref()) {
            (RouteAuth::Proxy, UpstreamMethod::Post, Some(_)) => {
                (HttpMethod::Post, emp_transport::MAX_PROXY_REQUEST_BYTES)
            }
            (RouteAuth::Management, UpstreamMethod::Get, None) => (
                HttpMethod::Get,
                emp_router::discovery::MAX_DISCOVERY_BODY_BYTES,
            ),
            _ => {
                return Err(EntryError::Json(
                    400,
                    "invalid module upstream method or body",
                    None,
                ));
            }
        };
        let key = emp_state::provider_api_key(provider, &state.backend.configuration.vault);
        if key.is_empty() {
            return Err(EntryError::Json(
                503,
                "Decision service API key is unavailable",
                None,
            ));
        }
        headers.insert("Authorization".into(), format!("Bearer {key}"));
        headers.insert("Accept".into(), "application/json".into());
        let mut outcome = if let Some(body) = &call.body {
            let model = body["model"]
                .as_str()
                .filter(|model| !model.trim().is_empty())
                .ok_or(EntryError::Json(
                    400,
                    "A decision model is required in the request or Settings",
                    None,
                ))?;
            let route = emp_domain::resolved_route_from_parts(
                model,
                provider.as_object().expect("configured provider").clone(),
                serde_json::from_value(json!({"id":model,"upstream_id":model}))
                    .expect("model object"),
                emp_domain::RouteSource::ExplicitModel,
            )
            .map_err(|_| EntryError::Json(503, "Decision route is unavailable", None))?;
            headers.insert("Content-Type".into(), "application/json".into());
            let mut incoming = self.scope.incoming.clone();
            if let Some(request_id) = request_id {
                incoming.insert("X-EMP-Request-ID".into(), request_id);
            }
            Some(RequestGuard::new(
                state,
                &route,
                body,
                &incoming,
                None,
                "decisions",
            ))
        } else {
            None
        };
        let transport = &state.backend.transport;
        transport.runtime.block_on(async {
            let exchange = async {
                if let Some(outcome) = &mut outcome {
                    outcome.dispatch();
                }
                let response = transport
                    .client
                    .open(
                        method,
                        target.as_str(),
                        headers,
                        call.body
                            .map(|body| serde_json::to_vec(&body).expect("JSON request")),
                        false,
                    )
                    .await
                    .map_err(|_| NETWORK_ERROR)?;
                let status = response.status();
                let headers = ["content-type", "retry-after"]
                    .into_iter()
                    .filter_map(|name| {
                        response
                            .header(name)
                            .map(|value| (name.into(), value.into()))
                    })
                    .collect();
                let body = response.read_limited(limit).await.map_err(|_| BODY_ERROR)?;
                Ok::<_, EntryError>(UpstreamReply {
                    status,
                    headers,
                    body,
                })
            };
            let result = tokio::select! {
                biased;
                _ = cancellation.cancelled() => None,
                result = exchange => Some(result),
            };
            if let Some(outcome) = &mut outcome {
                match &result {
                    Some(Ok(reply)) => outcome.observe_decision_reply(reply.status, &reply.body),
                    Some(Err(EntryError::Json(status, _, Some(code)))) => {
                        outcome.status(*status, code)
                    }
                    None => outcome.disconnected(),
                    _ => unreachable!("upstream exchange error"),
                }
            }
            result.unwrap_or(Err(EntryError::Json(
                503,
                "module upstream call was cancelled",
                None,
            )))
        })
    }
}
