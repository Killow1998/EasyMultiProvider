mod api;
mod app;
mod cli;
mod error;
mod http;
mod lifecycle;
pub mod modules;
mod process_tree;
mod proxy {
    pub(crate) mod workflow;
}
mod server;
mod services;
mod skill;
mod startup_recovery;
mod tray;
mod util;
mod web;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub use web::WEB_INDEX_BYTES;

pub fn run() -> Result<std::process::ExitCode, String> {
    cli::run()
}

#[cfg(test)]
mod tests;
