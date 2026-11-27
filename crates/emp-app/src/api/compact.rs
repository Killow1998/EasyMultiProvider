use crate::api::history_response::{PreparationOutput, prepare_http_error};
use crate::app::ServerState;
use crate::http::request::Request;
use crate::modules::{AccessContext, legacy_policy};
use crate::proxy::workflow::{self, ContextPreparation};
use crate::server::http::stream::BodyOutput;
use crate::server::http::{error::HttpReply, inference::InferenceOutcome};
use crate::services::compaction::external_compaction_response;
use crate::services::native;
use crate::services::observation::request::{Phase, RequestObservation};
use crate::services::providers::save_learned_protocol;
use crate::services::request_preparation::{PreparedRequest, RequestOperation};
use crate::util::projection_ids;
use emp_state::{config::LearnedProtocol, observed_at_now};

pub(crate) fn execute(
    downstream: &mut BodyOutput,
    request: Request<'_>,
    body: serde_json::Value,
    state: &ServerState,
    observation: &mut RequestObservation,
) -> InferenceOutcome {
    observation.body(
        body.get("reasoning"),
        body.get("input"),
        body.get("client_metadata"),
        body.get("stream"),
    );
    observation.phase(Phase::ResolveRoute);
    let incoming = observation.headers(request.incoming());
    if let Some(aero) = crate::modules::aero_callback(state).route(&body) {
        if downstream.callback_cancel().is_some() {
            return crate::api::responses::recursive_callback();
        }
        return match aero {
            Ok(route) => route.relay(downstream, &body, (request, &incoming), observation, true),
            Err(unavailable) => unavailable.reply(&body, (request, &incoming), observation),
        };
    }
    let hooks = legacy_policy(state).call_hooks_for(&incoming);
    let PreparedRequest {
        config,
        route,
        body,
    } = match workflow::resolve(
        state,
        body,
        RequestOperation::Compact,
        AccessContext::new(&incoming, downstream.buffered_cancel().as_mut())
            .with_hooks(state, &hooks),
        observation,
    ) {
        Ok(prepared) => prepared,
        Err(error) => {
            return prepare_http_error(state, error, observation, PreparationOutput::Compact);
        }
    };
    if downstream.callback_cancel().is_some() && crate::services::claude_cli::selected(&route) {
        return crate::api::responses::unsupported_callback_backend();
    }
    let body = match ContextPreparation::begin(state, &route, &incoming, observation).prepare(
        body,
        observation,
        || downstream.upstream_cancel(),
    ) {
        Ok(body) => body,
        Err(error) => {
            return prepare_http_error(state, error, observation, PreparationOutput::Compact);
        }
    };
    observation.phase(Phase::Execute);
    if route.dialect == emp_domain::Dialect::CodexNative {
        let mut monitor = downstream.buffered_cancel();
        return native::buffered(
            state,
            &route,
            &config,
            &body,
            (&incoming, &hooks),
            true,
            monitor.as_mut(),
        )
        .map_or(InferenceOutcome::Closed, |result| {
            crate::api::native_response::complete_response(result).into()
        });
    }
    let ids = match projection_ids() {
        Ok(ids) => ids,
        Err(_) => {
            return InferenceOutcome::Buffered(HttpReply::error(
                500,
                "internal server error",
                None,
            ));
        }
    };
    let mut usage = crate::services::request_outcome::RequestGuard::deferred_with_hooks(
        state,
        &route,
        &body,
        &incoming,
        None,
        "compact",
        Some(&hooks),
    );
    let mut monitor = downstream.upstream_cancel();
    let (compacted, candidate) = match external_compaction_response(
        state,
        &route,
        &body,
        &incoming,
        &ids,
        monitor.as_mut(),
        &mut usage,
    ) {
        Ok(result) => result,
        Err(error) => return crate::api::history_response::compaction_error_response(error).into(),
    };
    let learned = LearnedProtocol::from_route(&route, candidate.protocol, observed_at_now());
    usage.observe(&compacted);
    save_learned_protocol(state, learned);
    match serde_json::to_vec(&compacted) {
        Ok(body) => HttpReply::new(200, body),
        Err(_) => HttpReply::error(500, "internal server error", None),
    }
    .into()
}
