//! Native endpoint contracts grouped by transport and retry behavior.
use super::*;
use emp_transport::decode_content;
use std::sync::mpsc;

mod continuation;
mod history;
mod http;
pub(in crate::tests) mod images;
mod incremental;
mod installed_catalog;
mod installed_codex;
mod installed_tool_search;
mod installed_tool_updates;
mod interrupt;
mod interrupt_http;
mod memory;
mod oversized;
mod sse;
mod support;
mod vertex;
#[cfg(unix)]
pub(crate) use vertex::{VertexFixture, fixture_tls};
mod websocket;
