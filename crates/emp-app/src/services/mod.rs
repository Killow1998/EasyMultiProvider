pub(crate) mod accounts;
pub(crate) mod activity;
pub(crate) mod app_icon;
pub(crate) mod auto_review;
pub(crate) mod catalog;
pub(crate) mod claude_cli;
pub(crate) mod collaboration;
pub(crate) mod compaction;
pub(crate) mod configuration;
pub(crate) mod connection_admission;
pub(crate) mod cpa_quota;
pub(crate) mod events;
pub(crate) mod external;
pub(crate) mod external_management;
pub(crate) mod failure_feedback;
pub(crate) mod feedback;
pub(crate) mod guide_assets;
pub(crate) mod history;
pub(crate) mod integration;
pub(crate) mod management_events;
pub(crate) mod management_grants;
pub(crate) mod memory_routing;
pub(crate) mod modules;
pub(crate) mod native;
pub(crate) mod native_login;
pub(crate) mod provider_balance;
pub(crate) mod providers;
pub(crate) mod quota;
pub(crate) mod runtime;
mod subscription_quota;
pub(crate) use subscription_quota::current_headroom;

pub(crate) mod native_connections;

pub(crate) mod context;
pub(crate) use crate::server::disconnect;
pub(crate) mod error_origin;

pub(crate) mod startup;
pub(crate) mod storage;

pub(crate) mod updates;
pub(crate) mod usage;

pub(crate) mod migration;
pub(crate) mod network_evidence;
pub(crate) mod observation;
mod request_facts;
pub(crate) mod request_outcome;
pub(crate) mod request_preparation;
pub(crate) mod shutdown;

pub(crate) mod error_presentation;
