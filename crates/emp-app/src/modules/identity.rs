use crate::services::{connection_admission::ConnectionSlot, updates::RequestPermit};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Caller {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(skip)]
    pub(crate) used_device_key: bool,
}

impl Caller {
    pub(crate) fn forwards_authorization(&self) -> bool {
        !self.used_device_key
    }
}

#[derive(Clone)]
pub(crate) struct CallerDelegation {
    pub(crate) caller: Caller,
    pub(crate) authorization: Option<String>,
}

#[derive(Clone)]
pub(crate) struct CallLease {
    pub(crate) connection: Arc<ConnectionSlot>,
    pub(crate) work: Arc<RequestPermit>,
}
