mod api2;
mod check;
mod ci;
mod cross_check;
mod loc;
mod module_e2e;
mod package;
mod release;
mod server_bench;
mod smoke;
mod windows;

use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

pub type Result<T = ()> = std::result::Result<T, String>;

/// The source version every package and release tag must carry.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const PRODUCT_NAME: &str = "EMP";

const USAGE: &str = "usage: cargo xtask <command>

commands:
  check                            check architecture, module versions, tests, docs and CI
  ci <profile>|--list              run or list CI test profiles
  package [--skip-service-smoke]   build and smoke-test this platform's native package
  package-server [--output DIR]     build the standalone EMPT server and its checksum
  package-module ID [--host-api 3] [--output DIR]
                                   build one official module and its checksum
  module-e2e [--skip-aero | --aero-only | --package-aero DIR]
             [--aero-api2 PATH] [--aero-api3 PATH] [--aero-test NAME_PREFIX]
                                   use local Aero executables; filter Aero tests with --aero-only
  cross-check [windows|macos]      clippy the workspace for Windows and macOS from Linux
  loc BASE HEAD [--subtract-merge COMMIT]... [--prefix PATH]...
  core-budget --base REV [--head REV]
  server-bench --bin PATH [--label NAME] [--out JSON]
  server-bench --compare BASELINE.json CANDIDATE.json
  package-smoke [--legacy-core PACKAGE --legacy-sha256 SHA256]
                                   run update/install smoke tests against artifacts/
  validate-release --tag TAG --artifacts DIR [--matrix DIR] [--public-manifest FILE]
  release-notes TAG                print this version's CHANGELOG section";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match dispatch(&args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if std::env::var("GITHUB_ACTIONS").as_deref() == Ok("true") {
                let escaped = error
                    .replace('%', "%25")
                    .replace('\r', "%0D")
                    .replace('\n', "%0A");
                eprintln!("::error title=xtask failed::{escaped}");
            }
            eprintln!("xtask: {error}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(args: &[String]) -> Result {
    let command = args.first().map(String::as_str);
    let rest = args.get(1..).unwrap_or_default();
    #[cfg(unix)]
    if matches!(command, Some("package" | "package-module" | "module-e2e")) {
        package::reclaim_probe_on_job_signals().map_err(|error| error.to_string())?;
    }
    match command {
        Some("check") => check::run(rest),
        Some("ci") => ci::run(rest),
        Some("package") => package::run(rest),
        Some("package-server") => package::run_server(rest),
        Some("package-module") => package::run_module(rest),
        Some("module-e2e") => module_e2e::run(rest),
        Some("cross-check") => cross_check::run(rest),
        Some("loc") => loc::run(rest),
        Some("core-budget") => loc::core_budget(rest),
        Some("server-bench") => server_bench::run(rest),
        Some("package-smoke") => smoke::run(rest),
        Some("validate-release") => release::validate_command(rest),
        Some("release-notes") => release::notes_command(rest),
        _ => Err(USAGE.to_owned()),
    }
}

pub fn project_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask lives inside the workspace")
        .to_owned()
}

pub fn sha256_file(path: &Path) -> Result<String> {
    let mut hasher = Sha256::new();
    let mut file = File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    io::copy(&mut file, &mut hasher).map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(format!("{:x}", hasher.finalize()))
}

pub fn run_command(command: &mut Command) -> Result {
    let status = command
        .status()
        .map_err(|error| format!("could not run {:?}: {error}", command.get_program()))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{:?} failed with {status}", command.get_program()))
    }
}

pub fn copy(from: &Path, to: &Path) -> Result {
    fs::copy(from, to)
        .map(drop)
        .map_err(|error| format!("copy {} -> {}: {error}", from.display(), to.display()))
}

#[cfg(unix)]
pub fn make_executable(path: &Path) -> Result {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o755))
        .map_err(|error| format!("chmod {}: {error}", path.display()))
}

#[cfg(not(unix))]
pub fn make_executable(_path: &Path) -> Result {
    Ok(())
}

/// Resolve symlink components on Unix so EMP can accept key paths, including macOS temporary paths.
/// Windows keeps the plain absolute form rather than a `\\?\` path.
pub fn physical(path: &Path) -> Result<PathBuf> {
    let resolved = if cfg!(windows) {
        std::path::absolute(path)
    } else {
        path.canonicalize()
    };
    resolved.map_err(|error| format!("{}: {error}", path.display()))
}

pub fn temporary_directory(prefix: &str) -> Result<tempfile::TempDir> {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|error| format!("temporary directory: {error}"))
}
