//! The application resolves request-local credential ownership; this layer never reads credentials
//! or uses the caller's bearer to select an account.

use crate::{EMP_VERSION, RouterError, RouterErrorKind};
use emp_transport::FailureClass;
use std::collections::BTreeMap;

/// The application resolves credentials; `Implicit(None)` uses incoming auth without a native login.
/// `Implicit(Some(empty))` deliberately does not fall back.
pub enum NativeAuth<'a> {
    Forward,
    Implicit(Option<&'a BTreeMap<String, String>>),
    Account(&'a BTreeMap<String, String>),
}

const CONTEXT_HEADERS: &[(&str, &str)] = &[
    ("openai-beta", "OpenAI-Beta"),
    ("originator", "originator"),
    ("session-id", "session-id"),
    ("thread-id", "thread-id"),
    ("x-client-request-id", "x-client-request-id"),
    ("x-codex-beta-features", "x-codex-beta-features"),
    ("x-codex-installation-id", "x-codex-installation-id"),
    ("x-codex-image-turn-id", "x-codex-image-turn-id"),
    ("x-codex-parent-thread-id", "x-codex-parent-thread-id"),
    ("x-codex-routing-hint", "x-codex-routing-hint"),
    ("x-codex-turn-state", "x-codex-turn-state"),
    ("x-codex-turn-metadata", "x-codex-turn-metadata"),
    ("x-codex-window-id", "x-codex-window-id"),
    ("x-openai-memgen-request", "x-openai-memgen-request"),
    (
        "x-openai-internal-codex-responses-lite",
        "x-openai-internal-codex-responses-lite",
    ),
    ("x-openai-subagent", "x-openai-subagent"),
    (
        "x-responsesapi-include-timing-metrics",
        "x-responsesapi-include-timing-metrics",
    ),
];

/// Forward allowed native headers while preserving resolved credential precedence.
pub fn request_headers(
    auth: NativeAuth<'_>,
    incoming: &BTreeMap<String, String>,
    stream: bool,
) -> Result<BTreeMap<String, String>, RouterError> {
    let mut headers = BTreeMap::from([
        ("Content-Type".to_owned(), "application/json".to_owned()),
        (
            "Accept".to_owned(),
            if stream {
                "text/event-stream"
            } else {
                "application/json"
            }
            .to_owned(),
        ),
        ("User-Agent".to_owned(), format!("EMP/{EMP_VERSION}")),
    ]);
    let lower: BTreeMap<_, _> = incoming
        .iter()
        .map(|(name, value)| (name.to_lowercase(), value))
        .collect();
    match auth {
        NativeAuth::Account(selected) | NativeAuth::Implicit(Some(selected)) => {
            headers.extend(selected.clone())
        }
        NativeAuth::Forward | NativeAuth::Implicit(None) => {
            for (source, target) in [
                ("authorization", "Authorization"),
                ("chatgpt-account-id", "chatgpt-account-id"),
            ] {
                if let Some(value) = lower.get(source).filter(|value| {
                    !value.is_empty()
                        && !emp_transport::bearer_token(value)
                            .is_some_and(|token| token.starts_with("emp-local-"))
                }) {
                    headers.insert(target.to_owned(), (*value).clone());
                }
            }
            if !headers.contains_key("Authorization") {
                return Err(RouterError::new(
                    RouterErrorKind::MissingCredential,
                    401,
                    FailureClass::RouterError,
                    None,
                    None,
                    if matches!(auth, NativeAuth::Forward) {
                        "forward provider requires an incoming Authorization header"
                    } else {
                        "native Codex login credentials are unavailable"
                    },
                ));
            }
        }
    }
    let same_identity = matches!(auth, NativeAuth::Implicit(_))
        && headers.contains_key("Authorization")
        && lower.get("authorization").copied() == headers.get("Authorization")
        && lower.get("chatgpt-account-id").copied() == headers.get("chatgpt-account-id");
    if same_identity {
        for (source, target) in [
            ("user-agent", "User-Agent"),
            ("x-oai-attestation", "x-oai-attestation"),
        ] {
            if let Some(value) = lower.get(source).filter(|value| !value.is_empty()) {
                headers.insert(target.into(), (*value).clone());
            }
        }
    }
    if matches!(auth, NativeAuth::Account(_)) || headers.contains_key("chatgpt-account-id") {
        for name in ["x-codex-exclude", "x-codex-exclude-stream-fields"] {
            if let Some(value) = lower.get(name) {
                headers.insert(name.into(), (*value).clone());
            }
        }
    }
    for (source, target) in CONTEXT_HEADERS {
        if let Some(value) = lower.get(*source).filter(|value| !value.is_empty()) {
            headers.insert((*target).to_owned(), (*value).clone());
        }
    }
    Ok(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_selection_keeps_context_without_forwarding_caller_credentials() {
        let selected = BTreeMap::from([
            ("Authorization".to_owned(), "Bearer selected".to_owned()),
            ("chatgpt-account-id".to_owned(), "selected-owner".to_owned()),
        ]);
        let incoming = BTreeMap::from([
            ("Authorization".to_owned(), "Bearer caller".to_owned()),
            ("chatgpt-account-id".to_owned(), "caller-owner".to_owned()),
            ("Thread-ID".to_owned(), "thread".to_owned()),
            ("Cookie".to_owned(), "private".to_owned()),
        ]);
        let headers = request_headers(NativeAuth::Account(&selected), &incoming, true).unwrap();
        assert_eq!(headers["Authorization"], "Bearer selected");
        assert_eq!(headers["chatgpt-account-id"], "selected-owner");
        assert_eq!(headers["thread-id"], "thread");
        assert_eq!(headers["Accept"], "text/event-stream");
        assert!(!headers.contains_key("Cookie"));
    }

    #[test]
    fn native_subscription_keeps_response_exclusions_without_changing_identity() {
        let mut incoming = BTreeMap::from([
            ("Authorization".into(), "Bearer fixture-native".into()),
            ("chatgpt-account-id".into(), "fixture-native-owner".into()),
            ("User-Agent".into(), "fixture-codex".into()),
            ("version".into(), "fixture-version".into()),
        ]);
        let plain = request_headers(NativeAuth::Forward, &incoming, true).unwrap();
        assert!(!plain.contains_key("x-codex-exclude"));
        assert!(!plain.contains_key("x-codex-exclude-stream-fields"));
        incoming.insert("X-Codex-Exclude".into(), "tools,usage.attribution".into());
        incoming.insert(
            "x-codex-exclude-stream-fields".into(),
            "delta.sequence_number,reasoning.added.encrypted_content".into(),
        );
        let imported = BTreeMap::from([
            ("Authorization".into(), "Bearer fixture-import".into()),
            ("chatgpt-account-id".into(), "fixture-import-owner".into()),
        ]);
        let key = BTreeMap::from([("Authorization".into(), "Bearer fixture-api-key".into())]);
        for (auth, credential, expected) in [
            (NativeAuth::Forward, "Bearer fixture-native", true),
            (
                NativeAuth::Account(&imported),
                "Bearer fixture-import",
                true,
            ),
            (
                NativeAuth::Implicit(Some(&key)),
                "Bearer fixture-api-key",
                false,
            ),
        ] {
            let headers = request_headers(auth, &incoming, true).unwrap();
            assert_eq!(headers["Authorization"], credential);
            assert!(headers["User-Agent"].starts_with("EMP/"));
            assert!(!headers.contains_key("version"));
            for (name, value) in [
                ("x-codex-exclude", "tools,usage.attribution"),
                (
                    "x-codex-exclude-stream-fields",
                    "delta.sequence_number,reasoning.added.encrypted_content",
                ),
            ] {
                assert_eq!(
                    headers.get(name).map(String::as_str),
                    expected.then_some(value)
                );
            }
        }
        let matched = request_headers(NativeAuth::Implicit(None), &incoming, false).unwrap();
        assert_eq!(matched["User-Agent"], "fixture-codex");
        assert_eq!(matched["x-codex-exclude"], "tools,usage.attribution");
    }
}
