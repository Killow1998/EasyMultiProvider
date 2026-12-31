use super::super::ObservedWebSocket;
use super::NativeSession;
use crate::app::ServerState;
use crate::services::native_connections::RouteKey;
use crate::services::observation::continuation::{
    ContinuationReason, NativeContinuation, UpstreamClosePhase,
};
use emp_router::native_http::NativeWebSocketPlan;
use emp_router::native_metadata::native_response_headers;
use emp_transport::{AsyncClientWebSocket, MAX_RESPONSES_WEBSOCKET_BYTES, WebSocketError};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

fn native_websocket_identity_headers(
    headers: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    headers
        .iter()
        .filter(|(name, _)| {
            matches!(
                name.to_ascii_lowercase().as_str(),
                "authorization" | "chatgpt-account-id"
            )
        })
        .map(|(name, value)| (name.to_ascii_lowercase(), value.clone()))
        .collect()
}

pub(super) struct NativeUpstreamConnection {
    route: RouteKey,
    plaintext_collaboration: bool,
    pub(super) native: bool,
    pub(super) client: AsyncClientWebSocket,
    pub(super) stateless: bool,
    pub(super) last_response: Option<LastResponse>,
}

pub(super) struct LastResponse {
    pub(super) id: String,
    pub(super) scope: (Option<String>, Option<String>),
    pub(super) prewarm: bool,
    pub(super) continued: bool,
}

impl NativeSession {
    pub(in crate::api::websocket) fn check_scope(
        &self,
        stateful: bool,
        native_generation: bool,
        scope: &(Option<String>, Option<String>),
        previous: Option<&Value>,
        facts: &mut NativeContinuation,
    ) -> Option<ContinuationReason> {
        let last_response = self
            .upstream
            .as_ref()
            .and_then(|socket| socket.last_response.as_ref());
        facts.has_prior = previous.is_some_and(|id| !id.is_null());
        facts.local_prior_matches = previous
            .and_then(Value::as_str)
            .map(|id| last_response.is_some_and(|response| response.id == id));
        facts.prior_was_prewarm = last_response
            .filter(|_| facts.local_prior_matches == Some(true))
            .map(|response| response.prewarm);
        facts.upstream_connection_available = Some(self.upstream.is_some());
        facts.scope_matches = last_response.map(|response| scope == &response.scope);
        facts.thread_matches = last_response.map(|response| scope.0 == response.scope.0);
        facts.window_matches = last_response.map(|response| scope.1 == response.scope.1);
        let restored_after_prewarm = native_generation
            && self.upstream.as_ref().is_some_and(|socket| socket.native)
            && facts.prior_was_prewarm == Some(true)
            && facts.thread_matches == Some(true)
            && scope.0.as_deref().is_some_and(|id| !id.is_empty())
            && scope.1.as_deref().is_some_and(|id| !id.is_empty())
            && last_response.is_some_and(|response| {
                !response.continued && response.scope.1.as_deref().is_some_and(|id| !id.is_empty())
            });
        let reason = if facts.has_prior && !stateful {
            Some(ContinuationReason::UnsupportedDialect)
        } else if facts.has_prior && facts.local_prior_matches.is_none() {
            Some(ContinuationReason::PriorResponseMismatch)
        } else if facts.has_prior && facts.scope_matches == Some(false) && !restored_after_prewarm {
            Some(ContinuationReason::ScopeMismatch)
        } else {
            None
        };
        facts.reason = reason;
        reason
    }

    pub(super) async fn prepare_connection(
        &mut self,
        state: &ServerState,
        plan: &NativeWebSocketPlan,
        native: bool,
        previous: Option<&str>,
        facts: &mut NativeContinuation,
    ) -> Result<(RouteKey, bool), ContinuationReason> {
        let proxy = state
            .backend
            .transport
            .client
            .websocket_proxy_for(&plan.url);
        let route_key = RouteKey {
            provider: plan.provider_id.clone(),
            endpoint: plan.url.clone(),
            proxy: proxy.as_ref().ok().cloned().flatten(),
            identity: native_websocket_identity_headers(&plan.headers),
        };
        let endpoint_matches = self.upstream.as_ref().map(|upstream| {
            upstream.route.provider == route_key.provider
                && upstream.route.endpoint == route_key.endpoint
                && upstream.plaintext_collaboration == plan.plaintext_collaboration
                && proxy.is_ok()
                && upstream.route.proxy == route_key.proxy
        });
        let identity_matches = self
            .upstream
            .as_ref()
            .map(|upstream| upstream.route.identity == route_key.identity);
        let route_matches = endpoint_matches == Some(true) && identity_matches == Some(true);
        facts.route_matches = endpoint_matches;
        facts.identity_matches = identity_matches;
        facts.connection_reused = Some(false);
        let (missing_reason, peer_close) = self
            .missing_connection
            .as_mut()
            .map(|(reason, code)| (*reason, code.take()))
            .unwrap_or((ContinuationReason::PriorResponseMismatch, None));
        if let Some(id) = previous {
            let reason = if self.upstream.is_none() {
                facts.peer_close(peer_close);
                if peer_close.is_some() {
                    facts.upstream_close_phase = Some(UpstreamClosePhase::BeforeUpload);
                }
                missing_reason
            } else if endpoint_matches == Some(false) {
                ContinuationReason::RouteMismatch
            } else if identity_matches == Some(false) {
                ContinuationReason::IdentityMismatch
            } else if self
                .upstream
                .as_ref()
                .and_then(|socket| socket.last_response.as_ref())
                .is_some_and(|response| response.id == id)
            {
                return Ok((route_key, false));
            } else {
                ContinuationReason::PriorResponseMismatch
            };
            facts.reason = Some(reason);
            return Err(reason);
        }
        let stateless = self
            .upstream
            .as_ref()
            .is_some_and(|socket| socket.stateless);
        let can_reuse_for_full_input = native || stateless;
        if route_matches && can_reuse_for_full_input {
            return Ok((route_key, false));
        }
        NativeUpstreamConnection::close(&mut self.upstream).await;
        let native_connections = &state.backend.native_websocket_connections;
        if !self.http_only_routes.contains(&route_key)
            && let Ok(selected_proxy) = &proxy
        {
            facts.connect_attempts += 1;
            match AsyncClientWebSocket::connect_with_proxy_observed(
                &plan.url,
                &plan.headers,
                Duration::from_secs(15),
                selected_proxy.as_deref(),
                facts
                    .upstream_handshake
                    .get_or_insert_with(Default::default),
            )
            .await
            .and_then(|mut client| {
                client.set_max_message_bytes(MAX_RESPONSES_WEBSOCKET_BYTES)?;
                Ok(client)
            }) {
                Ok(client) => {
                    facts.connections_opened += 1;
                    facts.handshake_status = Some(101);
                    self.missing_connection =
                        Some((ContinuationReason::UpstreamDisconnected, None));
                    self.upstream = Some(NativeUpstreamConnection {
                        route: route_key.clone(),
                        plaintext_collaboration: plan.plaintext_collaboration,
                        native,
                        client,
                        stateless: native_connections.requires_full_history(&route_key),
                        last_response: None,
                    });
                    return Ok((route_key, true));
                }
                Err(error) => {
                    facts.transport_error = Some(error.to_string());
                    if error.is_upgrade_rejection() {
                        facts.handshake_status = Some(error.status());
                        if matches!(error.status(), 400 | 404 | 405 | 415 | 426 | 501) {
                            self.http_only_routes.insert(route_key.clone());
                        }
                    }
                }
            }
        }
        Ok((route_key, false))
    }
}

impl NativeUpstreamConnection {
    pub(super) async fn close(upstream: &mut Option<Self>) {
        if let Some(mut upstream) = upstream.take() {
            upstream.client.close(1000, "").await;
        }
    }

    pub(super) async fn metadata(
        &mut self,
        plan: &NativeWebSocketPlan,
        connected_now: bool,
        websocket: &mut ObservedWebSocket<'_>,
    ) -> Result<(), WebSocketError> {
        let selected = native_response_headers(
            &serde_json::json!({"headers":self.client.response_headers()}),
            &plan.requested_model,
            &plan.upstream_model,
        );
        let state_headers = selected
            .into_iter()
            .filter(|(name, _)| {
                !name.eq_ignore_ascii_case("x-models-etag")
                    && (connected_now
                        || name.eq_ignore_ascii_case("openai-model")
                        || name.eq_ignore_ascii_case("x-openai-model"))
            })
            .collect::<serde_json::Map<_, _>>();
        if !state_headers.is_empty() {
            websocket
                .send_json(&serde_json::json!({"type":"response.metadata","headers":state_headers}))
                .await?;
        }
        Ok(())
    }
}
