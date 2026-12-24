use super::{
    Error, Feedback, now,
    store::{DAY, Store, decode, encode, meta, set_meta},
};
use emp_transport::{HttpClient, HttpMethod};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, io::Write, time::Duration};
use url::Url;
use uuid::Uuid;

const RESPONSE_LIMIT: usize = 4096;
const CIPHERTEXT_LIMIT: usize = 2 * 1024 * 1024;
const OFFLINE_RETRY: i64 = 60;
const SHANGHAI_OFFSET: i64 = 8 * 60 * 60;

pub(super) struct Endpoint {
    base: String,
    recipient: age::x25519::Recipient,
    revision: String,
}

impl Endpoint {
    pub fn configured() -> Option<Self> {
        let runtime = std::env::var("EMP_FEEDBACK_URL")
            .ok()
            .zip(std::env::var("EMP_FEEDBACK_RECIPIENT").ok());
        match runtime {
            Some((root, recipient)) => Self::new(&root, &recipient),
            None => Self::new(
                option_env!("EMP_FEEDBACK_URL")?,
                option_env!("EMP_FEEDBACK_RECIPIENT")?,
            ),
        }
    }

    pub fn new(root: &str, recipient: &str) -> Option<Self> {
        let url = Url::parse(root).ok()?;
        let local = cfg!(debug_assertions)
            && url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "localhost"));
        if !(url.scheme() == "https" || local)
            || url.host().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let base = url.as_str().trim_end_matches('/').to_owned();
        let revision = format!(
            "{:x}",
            Sha256::digest(format!("{base}\n{recipient}").as_bytes())
        );
        Some(Self {
            base,
            recipient: recipient.parse().ok()?,
            revision,
        })
    }

    pub fn destination(&self) -> &str {
        &self.base
    }

    fn encrypt(&self, zip: &[u8]) -> Result<Vec<u8>, Error> {
        let encryptor = age::Encryptor::with_recipients(std::iter::once(
            &self.recipient as &dyn age::Recipient,
        ))
        .map_err(|_| Error::InvalidReport)?;
        let mut output = encryptor
            .wrap_output(Vec::new())
            .map_err(|_| Error::InvalidReport)?;
        output.write_all(zip).map_err(|_| Error::InvalidReport)?;
        let bytes = output.finish().map_err(|_| Error::InvalidReport)?;
        if bytes.len() > CIPHERTEXT_LIMIT {
            return Err(Error::InvalidReport);
        }
        Ok(bytes)
    }

    async fn send(
        &self,
        client: &HttpClient,
        install: &str,
        id: Uuid,
        bytes: Vec<u8>,
    ) -> ResultState {
        self.request(client, "/reports", install, id, Some(bytes))
            .await
    }

    async fn check(&self, client: &HttpClient, install: &str, id: Uuid) -> ResultState {
        self.request(client, "/reports/receipt", install, id, None)
            .await
    }

    async fn request(
        &self,
        client: &HttpClient,
        path: &str,
        install: &str,
        id: Uuid,
        bytes: Option<Vec<u8>>,
    ) -> ResultState {
        let mut headers = BTreeMap::from([
            ("X-EMP-Installation".into(), install.into()),
            ("Idempotency-Key".into(), id.to_string()),
        ]);
        let method = if bytes.is_some() {
            headers.insert("Content-Type".into(), "application/octet-stream".into());
            HttpMethod::Post
        } else {
            HttpMethod::Get
        };
        let outcome = tokio::time::timeout(Duration::from_secs(20), async {
            let response = match client
                .open_status(
                    method,
                    &format!("{}{path}", self.base),
                    headers,
                    bytes,
                    false,
                )
                .await
            {
                Ok(response) => response,
                Err(error) if !error.may_have_dispatched() => return ResultState::Offline,
                Err(_) => return ResultState::Pending,
            };
            let status = response.status();
            if method == HttpMethod::Get {
                return match status {
                    200 => receipt(response).await,
                    404 => ResultState::NotFound,
                    _ => ResultState::Pending,
                };
            }
            match status {
                200 | 201 => receipt(response).await,
                429 => {
                    let limit = response
                        .read_limited(RESPONSE_LIMIT)
                        .await
                        .ok()
                        .and_then(|bytes| serde_json::from_slice::<Limit>(&bytes).ok());
                    match limit {
                        Some(Limit {
                            error,
                            remaining: 0,
                            reset_at,
                        }) if error == "daily_limit" && reset_at > now() => {
                            ResultState::Limited { reset_at }
                        }
                        _ => ResultState::Pending,
                    }
                }
                400 | 401 | 403 | 404 | 405 | 411 | 413 | 415 | 422 => ResultState::Rejected,
                _ => ResultState::Pending,
            }
        })
        .await;
        outcome.unwrap_or(ResultState::Pending)
    }
}

#[derive(Deserialize)]
struct Limit {
    error: String,
    remaining: u8,
    reset_at: i64,
}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Receipt {
    id: Uuid,
    remaining: u8,
    reset_at: i64,
}

async fn receipt(response: emp_transport::HttpResponse) -> ResultState {
    match response
        .read_limited(RESPONSE_LIMIT)
        .await
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Receipt>(&bytes).ok())
    {
        Some(receipt) if receipt.remaining <= 3 && receipt.reset_at > 0 => {
            ResultState::Sent { receipt }
        }
        _ => ResultState::Pending,
    }
}

#[derive(Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(super) enum ResultState {
    Queued,
    Pending,
    Sent { receipt: Receipt },
    NotFound,
    Offline,
    Limited { reset_at: i64 },
    Rejected,
}

#[derive(Serialize)]
pub(super) struct Delivery {
    pub id: Uuid,
    pub phase: String,
    pub created_at: i64,
    pub receipt: Option<Receipt>,
    pub automatic: bool,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Quota {
    pub remaining: u8,
    pub reset_at: i64,
}

impl Quota {
    fn fresh(current: i64) -> Self {
        let reset_at = (current + SHANGHAI_OFFSET).div_euclid(DAY) * DAY + DAY - SHANGHAI_OFFSET;
        Self {
            remaining: 3,
            reset_at,
        }
    }
}

impl Store {
    fn delivery(&mut self, id: Uuid, endpoint: &Endpoint) -> Result<Option<Delivery>, Error> {
        let columns: Option<(String, i64, Option<Vec<u8>>, bool)> = self.db()?.query_row(
            "SELECT phase, created, receipt, automatic FROM deliveries WHERE id = ?1 AND revision = ?2",
            params![id.to_string(), endpoint.revision],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        ).optional()?;
        columns
            .map(|(phase, created_at, receipt, automatic)| {
                Ok(Delivery {
                    id,
                    phase,
                    created_at,
                    receipt: receipt.as_deref().map(decode).transpose()?,
                    automatic,
                })
            })
            .transpose()
    }

    pub fn deliveries(&mut self) -> Result<Vec<Delivery>, Error> {
        if !self.existing() {
            return Ok(Vec::new());
        }
        let mut statement = self.db()?.prepare(
            "SELECT id, phase, created, receipt, automatic FROM deliveries ORDER BY created DESC LIMIT 100",
        )?;
        statement
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, Option<Vec<u8>>>(3)?,
                    row.get(4)?,
                ))
            })?
            .map(|row| {
                let (id, phase, created_at, receipt, automatic) = row?;
                let id = id.parse().map_err(|_| Error::Storage)?;
                Ok(Delivery {
                    id,
                    phase,
                    created_at,
                    receipt: receipt.as_deref().map(decode).transpose()?,
                    automatic,
                })
            })
            .collect()
    }

    pub fn quota(&mut self, endpoint: &Endpoint, current: i64) -> Result<Quota, Error> {
        if !self.existing() {
            return Ok(Quota::fresh(current));
        }
        let key = format!("quota:{}", endpoint.revision);
        let value = meta(self.db()?, &key)?;
        Ok(value
            .as_deref()
            .map(|value| decode::<Quota>(value.as_bytes()))
            .transpose()?
            .filter(|quota| quota.reset_at > current)
            .unwrap_or_else(|| Quota::fresh(current)))
    }

    fn refresh_quota(&mut self, endpoint: &Endpoint, quota: Quota) -> Result<(), Error> {
        let key = format!("quota:{}", endpoint.revision);
        let quota = serde_json::to_string(&quota).map_err(|_| Error::Storage)?;
        set_meta(self.db()?, &key, &quota)
    }

    fn save_delivery(
        &mut self,
        endpoint: &Endpoint,
        delivery: &Delivery,
        retry_at: i64,
        ciphertext: Option<&[u8]>,
    ) -> Result<(), Error> {
        self.db()?.execute(
            "INSERT INTO deliveries (id, phase, created, retry_at, revision, receipt, ciphertext, automatic)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(id) DO UPDATE SET phase = excluded.phase, retry_at = excluded.retry_at,
             receipt = excluded.receipt, ciphertext = excluded.ciphertext, automatic = excluded.automatic",
            params![delivery.id.to_string(), delivery.phase, delivery.created_at, retry_at, endpoint.revision,
                delivery.receipt.as_ref().map(encode).transpose()?, ciphertext, delivery.automatic],
        )?;
        Ok(())
    }
}

type Submission = (u64, String, Vec<u8>, Delivery);

impl Feedback {
    pub(super) fn enqueue(&self, id: Uuid) -> Result<ResultState, Error> {
        let endpoint = self.endpoint.as_ref().ok_or(Error::Unavailable)?;
        let mut store = self.participating()?;
        let current = now();
        store.prune(current)?;
        let Some(offline_at) = store.offline.get(&id).copied() else {
            return Err(Error::NotOffline);
        };
        let draft = store.drafts.get(&id).ok_or(Error::NotFound)?;
        let ciphertext = endpoint.encrypt(&draft.zip)?;
        let delivery = Delivery {
            id,
            phase: "queued".into(),
            created_at: current,
            receipt: None,
            automatic: true,
        };
        let retry_at = current.max(offline_at + OFFLINE_RETRY);
        store.save_delivery(endpoint, &delivery, retry_at, Some(&ciphertext))?;
        store.offline.remove(&id);
        self.wake.notify_one();
        Ok(ResultState::Queued)
    }

    pub(super) async fn send(&self, id: Uuid, client: &HttpClient) -> Result<ResultState, Error> {
        let endpoint = self.endpoint.as_ref().ok_or(Error::Unavailable)?;
        let _transmission = self.transmission.try_lock().map_err(|_| Error::Busy)?;
        let (epoch, installation, ciphertext, delivery) = {
            let mut store = self.participating()?;
            let epoch = self.epoch().ok_or(Error::Disabled)?;
            let current = now();
            store.prune(current)?;
            if let Some(existing) = store.delivery(id, endpoint)? {
                match existing.phase.as_str() {
                    "sent" => {
                        return Ok(ResultState::Sent {
                            receipt: existing.receipt.ok_or(Error::Storage)?,
                        });
                    }
                    "pending" => return Ok(ResultState::Pending),
                    "queued" => return Ok(ResultState::Queued),
                    _ => {}
                }
            }
            let quota = store.quota(endpoint, current)?;
            if quota.remaining == 0 {
                return Ok(ResultState::Limited {
                    reset_at: quota.reset_at,
                });
            }
            let draft = store.drafts.get(&id).ok_or(Error::NotFound)?;
            let ciphertext = endpoint.encrypt(&draft.zip)?;
            let installation = store.installation()?;
            let delivery = Delivery {
                id,
                phase: "pending".into(),
                created_at: current,
                receipt: None,
                automatic: false,
            };
            store.offline.remove(&id);
            store.save_delivery(endpoint, &delivery, 0, None)?;
            (epoch, installation, ciphertext, delivery)
        };
        let result = endpoint.send(client, &installation, id, ciphertext).await;
        self.settle(endpoint, delivery, result, None, epoch)
    }

    pub(super) async fn check(&self, id: Uuid, client: &HttpClient) -> Result<ResultState, Error> {
        let endpoint = self.endpoint.as_ref().ok_or(Error::Unavailable)?;
        let _transmission = self.transmission.try_lock().map_err(|_| Error::Busy)?;
        let (epoch, installation, delivery) = {
            let mut store = self.participating()?;
            let epoch = self.epoch().ok_or(Error::Disabled)?;
            store.prune(now())?;
            let existing = store.delivery(id, endpoint)?.ok_or(Error::NotFound)?;
            match existing.phase.as_str() {
                "sent" => {
                    return Ok(ResultState::Sent {
                        receipt: existing.receipt.ok_or(Error::Storage)?,
                    });
                }
                "not_found" => return Ok(ResultState::NotFound),
                "pending" => {}
                _ => return Err(Error::NotFound),
            }
            (epoch, store.installation()?, existing)
        };
        let result = endpoint.check(client, &installation, id).await;
        let result = if matches!(result, ResultState::Offline) {
            ResultState::Pending
        } else {
            result
        };
        self.settle(endpoint, delivery, result, None, epoch)
    }

    pub(super) fn cancel(&self, id: Uuid) -> Result<(), Error> {
        let mut store = self.participating()?;
        let removed = store.db()?.execute(
            "DELETE FROM deliveries WHERE id = ?1 AND phase = 'queued'",
            [id.to_string()],
        )?;
        if removed == 0 {
            return Err(Error::NotFound);
        }
        self.wake.notify_one();
        Ok(())
    }

    pub(super) fn acknowledge(&self, id: Uuid) -> Result<(), Error> {
        self.participating()?.db()?.execute(
            "UPDATE deliveries SET automatic = 0 WHERE id = ?1 AND phase = 'sent'",
            [id.to_string()],
        )?;
        Ok(())
    }

    fn settle(
        &self,
        endpoint: &Endpoint,
        mut delivery: Delivery,
        result: ResultState,
        retry: Option<&[u8]>,
        epoch: u64,
    ) -> Result<ResultState, Error> {
        let mut store = self.lock()?;
        let current = now();
        let enabled = self.is_current(epoch);
        let id = delivery.id;
        match &result {
            ResultState::Sent { receipt } => {
                delivery.phase = "sent".into();
                delivery.receipt = Some(receipt.clone());
                store.save_delivery(endpoint, &delivery, 0, None)?;
                store.refresh_quota(
                    endpoint,
                    Quota {
                        remaining: receipt.remaining,
                        reset_at: receipt.reset_at,
                    },
                )?;
                store.drafts.remove(&id);
            }
            ResultState::Offline | ResultState::Limited { .. } if retry.is_some() && enabled => {
                let retry_at = match result {
                    ResultState::Limited { reset_at } => {
                        store.refresh_quota(
                            endpoint,
                            Quota {
                                remaining: 0,
                                reset_at,
                            },
                        )?;
                        reset_at
                    }
                    _ => current + OFFLINE_RETRY,
                };
                delivery.phase = "queued".into();
                store.save_delivery(endpoint, &delivery, retry_at, retry)?;
                return Ok(ResultState::Queued);
            }
            ResultState::Offline | ResultState::Rejected | ResultState::Limited { .. } => {
                store
                    .db()?
                    .execute("DELETE FROM deliveries WHERE id = ?1", [id.to_string()])?;
                match result {
                    ResultState::Offline if enabled => {
                        store.offline.insert(id, current);
                    }
                    ResultState::Limited { reset_at } => {
                        store.refresh_quota(
                            endpoint,
                            Quota {
                                remaining: 0,
                                reset_at,
                            },
                        )?;
                    }
                    _ => {}
                }
            }
            ResultState::NotFound => {
                delivery.phase = "not_found".into();
                store.save_delivery(endpoint, &delivery, 0, None)?;
            }
            ResultState::Pending | ResultState::Queued => {}
        }
        Ok(result)
    }

    fn next_submission(&self, endpoint: &Endpoint) -> Result<Option<Submission>, Error> {
        let mut store = self.participating()?;
        let epoch = self.epoch().ok_or(Error::Disabled)?;
        let current = now();
        store.prune(current)?;
        if !store.existing() {
            return Ok(None);
        }
        let quota = store.quota(endpoint, current)?;
        if quota.remaining == 0 {
            return Ok(None);
        }
        let row: Option<(String, Vec<u8>, i64)> = store.db()?.query_row(
            "SELECT id, ciphertext, created FROM deliveries
             WHERE phase = 'queued' AND revision = ?1 AND retry_at <= ?2 ORDER BY created, rowid LIMIT 1",
            params![endpoint.revision, current],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional()?;
        let Some((id, ciphertext, created_at)) = row else {
            return Ok(None);
        };
        let id = id.parse().map_err(|_| Error::Storage)?;
        let installation = store.installation()?;
        let delivery = Delivery {
            id,
            phase: "pending".into(),
            created_at,
            receipt: None,
            automatic: true,
        };
        store.save_delivery(endpoint, &delivery, 0, None)?;
        Ok(Some((epoch, installation, ciphertext, delivery)))
    }

    fn next_wake(&self, endpoint: &Endpoint) -> Result<Duration, Error> {
        let mut store = self.participating()?;
        let current = now();
        let min: Option<i64> = store.db()?.query_row(
            "SELECT min(retry_at) FROM deliveries WHERE revision = ?1 AND phase = 'queued'",
            [&endpoint.revision],
            |row| row.get(0),
        )?;
        let quota = store.quota(endpoint, current)?;
        let scheduled = min.map(|at| {
            if quota.remaining == 0 {
                at.max(quota.reset_at)
            } else {
                at
            }
        });
        let seconds = scheduled.map_or(3600, |at| (at - current).clamp(1, 3600));
        Ok(Duration::from_secs(seconds as u64))
    }

    pub(crate) async fn run(&self, client: &HttpClient, stop: crate::server::ShutdownSignal) {
        let stopped = stop.wait();
        tokio::pin!(stopped);
        loop {
            let changed = self.wake.notified();
            let cycle = async {
                let maintenance = self
                    .lock()
                    .ok()
                    .and_then(|mut store| {
                        let current = now();
                        store.prune(current).ok()?;
                        store.next_expiry(current).ok()
                    })
                    .unwrap_or(Duration::from_secs(3600));
                let Some(endpoint) = &self.endpoint else {
                    return maintenance;
                };
                let _transmission = self.transmission.lock().await;
                if let Ok(Some((epoch, installation, ciphertext, delivery))) =
                    self.next_submission(endpoint)
                {
                    let result = endpoint
                        .send(client, &installation, delivery.id, ciphertext.clone())
                        .await;
                    let _ = self.settle(endpoint, delivery, result, Some(&ciphertext), epoch);
                }
                self.next_wake(endpoint)
                    .map_or(maintenance, |scheduled| scheduled.min(maintenance))
            };
            let delay = tokio::select! {
                _ = &mut stopped => return,
                delay = cycle => delay,
            };
            tokio::select! {
                _ = &mut stopped => return,
                _ = changed => {},
                _ = tokio::time::sleep(delay) => {},
            }
        }
    }
}
