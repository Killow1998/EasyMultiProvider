use crate::http::{auth::SESSION_HEADER, response::HEALTH_JSON_BYTES};
use crate::lifecycle::instance::{CHALLENGE, PROOF, proof};
use crate::util::{random_hex, system_now};
use emp_transport::{HttpClient, HttpClientPolicy, HttpMethod, ProxyPolicy, TimeoutPolicy};
use serde_json::Value;
use std::{path::Path, time::Duration};

pub(super) struct LocalCore {
    runtime: tokio::runtime::Runtime,
    client: HttpClient,
    origin: String,
}

#[derive(Debug)]
pub(super) enum Error {
    Configuration,
    Unavailable,
    WrongInstance,
    Session,
    InvalidReply,
    Http(u16),
}

impl Error {
    pub(super) fn message(&self) -> String {
        match self {
            Self::Configuration => "Cannot read EMP configuration. Check --config.",
            Self::Unavailable => {
                "Cannot reach the local EMP service. Check that EMP is running and verify --port."
            }
            Self::WrongInstance => {
                "Could not verify EMP for this configuration. Check --config and --port."
            }
            Self::Session => {
                "No valid local management session. Check that EMP is running for this configuration."
            }
            Self::InvalidReply => "Invalid reply from the EMP management API.",
            Self::Http(404) => {
                "This EMP service does not support the requested API. Check the running version."
            }
            Self::Http(status) => return format!("EMP management request failed (HTTP {status})."),
        }
        .into()
    }
}

impl LocalCore {
    pub(super) fn connect(config: &Path, port: u16) -> Result<Self, Error> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|_| Error::Unavailable)?;
        let origin = format!("http://127.0.0.1:{port}");
        let client = runtime.block_on(async {
            let client = HttpClient::new(HttpClientPolicy::new(
                ProxyPolicy::explicit(None),
                TimeoutPolicy::default(),
            ))
            .map_err(|_| Error::Unavailable)?;
            let challenge = random_hex(16).map_err(|_| Error::Unavailable)?;
            let verify = async {
                let response = client
                    .open(
                        HttpMethod::Get,
                        &format!("{origin}/healthz"),
                        [(CHALLENGE.to_owned(), challenge.clone())].into(),
                        None,
                        false,
                    )
                    .await
                    .map_err(|_| Error::Unavailable)?;
                let root = config.parent().ok_or(Error::Configuration)?;
                let key = emp_state::gateway_key::read(&root.join("state/gateway-key"))
                    .map_err(|_| Error::WrongInstance)?;
                let expected = proof(config, &key, &challenge).ok_or(Error::WrongInstance)?;
                if response.status() != 200
                    || response.header(PROOF) != Some(expected.as_str())
                    || response
                        .read_limited(HEALTH_JSON_BYTES.len())
                        .await
                        .map_err(|_| Error::WrongInstance)?
                        != HEALTH_JSON_BYTES
                {
                    return Err(Error::WrongInstance);
                }
                Ok(())
            };
            tokio::time::timeout(Duration::from_secs(2), verify)
                .await
                .map_err(|_| Error::Unavailable)??;
            Ok(client)
        })?;
        Ok(Self {
            runtime,
            client,
            origin,
        })
    }

    pub(super) fn get(&self, path: &str, config: Option<&Path>) -> Result<Value, Error> {
        self.request(HttpMethod::Get, path, config, None)
    }

    pub(super) fn session(&self, config: &Path) -> Result<Value, Error> {
        let now = system_now();
        let session = read_session(config, now)?;
        Ok(serde_json::json!({
            "origin":self.origin,
            "session":session.token(),
            "expires_in":session.remaining_seconds_at(now),
        }))
    }

    pub(super) fn open_management(&self, config: &Path) -> Result<bool, Error> {
        let reply = self.request(
            HttpMethod::Post,
            "/api/management/open",
            Some(config),
            Some(b"{}".to_vec()),
        )?;
        reply["opened"].as_bool().ok_or(Error::InvalidReply)
    }

    fn request(
        &self,
        method: HttpMethod,
        path: &str,
        config: Option<&Path>,
        body: Option<Vec<u8>>,
    ) -> Result<Value, Error> {
        let mut headers = std::collections::BTreeMap::new();
        if body.is_some() {
            headers.insert("Content-Type".into(), "application/json".into());
        }
        if let Some(config) = config {
            let session = read_session(config, system_now())?;
            headers.insert(SESSION_HEADER.to_owned(), session.token().to_owned());
        }
        self.runtime.block_on(async {
            let response = self
                .client
                .open(
                    method,
                    &format!("{}{path}", self.origin),
                    headers,
                    body,
                    false,
                )
                .await
                .map_err(|_| Error::Unavailable)?;
            match response.status() {
                200 => {}
                401 => return Err(Error::Session),
                code => return Err(Error::Http(code)),
            }
            let bytes = response.read_all().await.map_err(|_| Error::InvalidReply)?;
            serde_json::from_slice(&bytes).map_err(|_| Error::InvalidReply)
        })
    }
}

fn read_session(config: &Path, now: f64) -> Result<emp_state::WebSession, Error> {
    let path = emp_state::web_session_path(config).map_err(|_| Error::Session)?;
    emp_state::web_session::load_web_session(&path, now)
        .map_err(|_| Error::Session)?
        .ok_or(Error::Session)
}
