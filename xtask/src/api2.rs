//! Frozen API2 module assets. Core no longer hosts API2 modules, but each Core
//! release still ships the byte-frozen API2 builds so that Cores predating the
//! dual-protocol release can update; the current Core pauses those artifacts and
//! migrates them to API3. Nothing outside release packaging and its smoke checks
//! may depend on this module.
use crate::Result;
use emp_modules::Module;
use serde::Deserialize;
use std::path::Path;
use std::process::{Command, Stdio};

/// The handshake version of the API2 wire protocol.
pub(crate) const PROTOCOL: u8 = 1;
/// The host API major that API2 modules declare.
pub(crate) const HOST_API: u8 = 2;

/// Modules with a frozen API2 asset in every Core release.
pub(crate) const STANDARD: [Module; 4] = [
    Module::Decision,
    Module::Gateway,
    Module::Aggregate,
    Module::Team,
];

/// The API2 asset name on the current platform.
pub(crate) fn asset(module: Module) -> String {
    asset_for(module, std::env::consts::OS, std::env::consts::ARCH)
}

pub(crate) fn asset_for(module: Module, os: &str, arch: &str) -> String {
    let suffix = if os == "windows" { ".exe" } else { "" };
    format!("EMP-mod-{}-{os}-{arch}{suffix}", module.id())
}

/// The first line an API2 module writes to stdout.
#[derive(Deserialize)]
pub(crate) struct Hello {
    pub(crate) module: Module,
    pub(crate) version: String,
    #[serde(default)]
    pub(crate) module_version: Option<String>,
    pub(crate) protocol: u8,
    #[serde(default)]
    pub(crate) host_api: Option<u8>,
}

/// Runs a frozen API2 artifact and returns its Core and module versions.
pub(crate) fn probe(binary: &Path, module: Module) -> Result<(String, String)> {
    let handshake = Command::new(crate::physical(binary)?)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{}: {error}", binary.display()))?;
    let hello: Hello = serde_json::from_slice(&handshake.stdout)
        .map_err(|_| format!("Invalid module handshake for {}", module.id()))?;
    if !handshake.status.success()
        || hello.module != module
        || hello.protocol != PROTOCOL
        || hello.host_api != Some(HOST_API)
    {
        return Err(format!("Invalid module handshake for {}", module.id()));
    }
    let version = hello
        .module_version
        .filter(|version| !version.is_empty())
        .ok_or_else(|| format!("Missing API2 module version for {}", module.id()))?;
    Ok((hello.version, version))
}
