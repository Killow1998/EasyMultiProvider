use crate::{
    PRODUCT_NAME, Result, VERSION, copy, make_executable, project_root, run_command, windows,
};
use emp_modules::{
    Module,
    legacy_v2::{self, Hello},
};
use emp_modules::{
    handshake::{Capabilities, INITIALIZE, Initialize, Initialized},
    manifest::{
        ApiRequirement, Contribution, HOST_API_V3, HookPhase, ModuleManifest, PanelRead,
        READ_PANEL, SettingsSection,
        panel::{Panel, PanelFormat, PanelKind, PanelRequest, PanelUses, ToolbarSlot},
    },
    peer::{Handlers, Peer, Side},
};
use emp_process::OwnedProcessTree;
use emp_updater::worker::{MACOS_BUNDLE_BINARY, MACOS_LEGACY_BINARY};
use flate2::Compression;
use flate2::write::GzEncoder;
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Mutex;
#[cfg(unix)]
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const RUST_TOOLCHAIN: &str = "1.93.1";
const RELEASE_DOCUMENTS: [&str; 4] = [
    "README.md",
    "README.zh-CN.md",
    "LICENSE",
    "THIRD_PARTY_NOTICES.md",
];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Windows,
    Linux,
    Macos,
}

#[derive(Clone, Copy)]
pub struct Target {
    pub os: Os,
    pub arch: &'static str,
}

impl Target {
    pub fn current() -> Result<Self> {
        let arch = match std::env::consts::ARCH {
            "x86_64" => "x86_64",
            "aarch64" => "arm64",
            other => return Err(format!("unsupported packaging architecture: {other}")),
        };
        let os = match (std::env::consts::OS, arch) {
            ("windows", "x86_64") => Os::Windows,
            ("linux", _) => Os::Linux,
            ("macos", _) => Os::Macos,
            (os, arch) => return Err(format!("unsupported packaging target: {os}/{arch}")),
        };
        Ok(Self { os, arch })
    }

    pub fn identity(self) -> String {
        let os = match self.os {
            Os::Windows => "windows",
            Os::Linux => "linux",
            Os::Macos => "macos",
        };
        format!("{os}-{}", self.arch)
    }

    pub fn executable_suffix(self) -> &'static str {
        if self.os == Os::Windows { ".exe" } else { "" }
    }

    /// File name shared by the raw executable and its archives.
    pub fn artifact_base(self) -> String {
        if self.os == Os::Windows {
            PRODUCT_NAME.to_owned()
        } else {
            format!("{PRODUCT_NAME}-{}", self.identity())
        }
    }

    /// The package the in-app updater downloads for this platform.
    pub fn update_package(self) -> String {
        let base = self.artifact_base();
        match self.os {
            Os::Windows => format!("{base}.exe"),
            Os::Linux => format!("{base}.tar.gz"),
            Os::Macos => format!("{base}.dmg"),
        }
    }
}

pub fn run(args: &[String]) -> Result {
    let skip_service_smoke = match args {
        [] => false,
        [flag] if flag == "--skip-service-smoke" => true,
        _ => return Err("usage: cargo xtask package [--skip-service-smoke]".to_owned()),
    };
    let root = project_root();
    for artifact in build(&root, skip_service_smoke)? {
        println!(
            "{}",
            artifact.strip_prefix(&root).unwrap_or(&artifact).display()
        );
    }
    Ok(())
}

pub(crate) fn artifacts(root: &Path) -> PathBuf {
    std::env::var_os("EMP_PACKAGE_OUTPUT_DIR")
        .map_or_else(|| root.join("artifacts"), |path| root.join(path))
}

fn build(root: &Path, skip_service_smoke: bool) -> Result<Vec<PathBuf>> {
    let target = Target::current()?;
    let source = frozen_source(root)?;
    let build_root = root.join("build/standalone").join(target.identity());
    let artifacts = artifacts(root);
    if build_root.exists() {
        fs::remove_dir_all(&build_root).map_err(|error| format!("clean build root: {error}"))?;
    }
    fs::create_dir_all(&build_root).map_err(|error| format!("create build root: {error}"))?;
    fs::create_dir_all(&artifacts).map_err(|error| format!("create artifacts: {error}"))?;

    let base = target.artifact_base();
    let mut suffixes = vec![target.executable_suffix()];
    suffixes.push(if target.os == Os::Windows {
        ".zip"
    } else {
        ".tar.gz"
    });
    match target.os {
        Os::Linux => suffixes.extend(["-install.sh", ".deb"]),
        Os::Macos => suffixes.push(".dmg"),
        Os::Windows => {}
    }
    for suffix in suffixes {
        for stale in [format!("{base}{suffix}"), format!("{base}{suffix}.sha256")] {
            let _ = fs::remove_file(artifacts.join(stale));
        }
    }

    let icons = root.join("assets/branding/native");
    let resource = if target.os == Os::Windows {
        let script = windows::write_resource_script(
            &build_root.join("windows-resources"),
            &icons.join("easy-multi-provider.ico"),
            VERSION,
        )?;
        Some(windows::compile_resource(&script)?)
    } else {
        None
    };
    let manifest = build_root.join("transition.rs");
    let build_targets = build_root.join("target");
    fs::create_dir(&build_targets).map_err(|error| error.to_string())?;
    let frozen_target = tempfile::tempdir_in(build_targets).map_err(|error| error.to_string())?;
    let modules = build_frozen_modules(source.path(), frozen_target.path(), &artifacts, &manifest)?;
    let executable = build_binary(root, target, resource.as_deref(), &manifest)?;
    if target.os == Os::Windows {
        windows::validate_executable(&executable, VERSION)?;
    }
    probe_version(&executable)?;
    if !skip_service_smoke {
        smoke_service(root, &executable, target)?;
    }

    let raw = artifacts.join(format!("{base}{}", target.executable_suffix()));
    copy(&executable, &raw)?;
    make_executable(&raw)?;
    let mut outputs = vec![raw];
    if target.os == Os::Windows {
        let archive = artifacts.join(format!("{base}.zip"));
        write_zip(&build_root, &archive, &executable, target)?;
        outputs.push(archive);
    } else {
        let archive = artifacts.join(format!("{base}.tar.gz"));
        write_tar(&build_root, &archive, &executable, target)?;
        if target.os == Os::Linux {
            validate_linux_archive(&archive, &executable)?;
        }
        outputs.push(archive);
    }
    if target.os == Os::Linux {
        let installer = artifacts.join(format!("{base}-install.sh"));
        copy(&root.join("packaging/install-linux.sh"), &installer)?;
        make_executable(&installer)?;
        outputs.push(installer);
    }
    if target.os == Os::Macos {
        let dmg = artifacts.join(format!("{base}.dmg"));
        write_dmg(
            root,
            &build_root,
            &dmg,
            &executable,
            &icons.join("easy-multi-provider.icns"),
        )?;
        outputs.push(dmg);
    }
    outputs.extend(modules);
    let mut checksums = Vec::new();
    for artifact in &outputs {
        checksums.push(write_checksum(artifact)?);
    }
    outputs.extend(checksums);
    Ok(outputs)
}

pub fn run_module(args: &[String]) -> Result {
    let usage = || {
        "usage: cargo xtask package-module <decision|gateway|aggregate|team|aero> [--host-api 3] [--output DIR]"
            .to_owned()
    };
    let (id, api3, output) = match args {
        [id] => (id, false, project_root().join("artifacts")),
        [id, flag, path] if flag == "--output" => (id, false, PathBuf::from(path)),
        [id, flag, api] if flag == "--host-api" && api == "3" => {
            (id, true, project_root().join("artifacts/3"))
        }
        [id, flag, api, out, path] if flag == "--host-api" && api == "3" && out == "--output" => {
            (id, true, PathBuf::from(path))
        }
        _ => return Err(usage()),
    };
    let module = Module::ALL
        .into_iter()
        .find(|module| module.id() == id)
        .ok_or_else(usage)?;
    let root = project_root();
    let asset = if module == Module::Aero {
        build_aero(&output, api3)?
    } else {
        fs::create_dir_all(&output)
            .map_err(|error| format!("create {}: {error}", output.display()))?;
        let build = if api3 {
            ModuleBuild::Api3
        } else {
            ModuleBuild::StandaloneV2
        };
        build_modules(&root, &output, &[module], build)?.remove(0)
    };
    if api3 {
        let asset = crate::physical(&asset)?;
        println!(
            "{}",
            serde_json::json!({
                "asset": asset,
                "checksum": asset.with_added_extension("sha256"),
                "version": crate::release::api3_version(&root, module)?,
            }),
        );
    } else if module != Module::Aero {
        let checksum = write_checksum(&asset)?;
        println!("{}\n{}", asset.display(), checksum.display());
    }
    Ok(())
}

pub(crate) fn build_aero(output: &Path, api3: bool) -> Result<PathBuf> {
    if !api3 {
        return build_aero_binary(output, false);
    }
    package_api3(
        output,
        Module::Aero,
        |stage| build_aero_binary(stage, true),
        |binary| probe_aero_api3(Command::new(crate::physical(binary)?), binary),
    )
}

fn build_aero_binary(output: &Path, api3: bool) -> Result<PathBuf> {
    let python = std::env::var_os("EMP_AERO_PYTHON")
        .unwrap_or_else(|| if cfg!(windows) { "python" } else { "python3" }.into());
    let root = project_root();
    let aero = root.join("modules/aero");
    let mut build = Command::new(&python);
    build.arg("-B").arg(aero.join("build.py")).arg("--output");
    if api3 {
        run_command(
            Command::new(&python)
                .arg("-B")
                .arg(root.join("xtask/aero/peer_fixture.py"))
                .env("PYTHONPATH", &aero)
                .env_remove("PYTHONOPTIMIZE"),
        )?;
        run_command(
            build
                .arg(output)
                .args(["--host-api", "3"])
                .stdout(Stdio::from(io::stderr())),
        )?;
        return Ok(output.join(Module::Aero.asset()));
    }
    let staging = crate::temporary_directory("emp-aero-api2-package-")?;
    let built = build
        .arg(staging.path())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("could not run {python:?}: {error}"))?;
    if !built.status.success() {
        return Err(format!("{python:?} failed with {}", built.status));
    }
    let mut report: serde_json::Value = serde_json::from_slice(&built.stdout)
        .map_err(|error| format!("Aero build report: {error}"))?;
    let candidate = PathBuf::from(
        report["asset"]
            .as_str()
            .ok_or("Aero build report has no asset path")?,
    );
    let asset = output.join(
        candidate
            .file_name()
            .ok_or("Aero build report asset has no file name")?,
    );
    run_command(
        Command::new(&python)
            .arg("-B")
            .arg(aero.join("verify_worker.py"))
            .arg("--binary")
            .arg(&candidate)
            .env_remove("PYTHONOPTIMIZE")
            .stdout(Stdio::from(io::stderr())),
    )?;
    fs::create_dir_all(output).map_err(|error| format!("{}: {error}", output.display()))?;
    copy(&candidate, &asset)?;
    let checksum = asset.with_added_extension("sha256");
    copy(&candidate.with_added_extension("sha256"), &checksum)?;
    report["asset"] = serde_json::json!(crate::physical(&asset)?);
    report["checksum"] = serde_json::json!(crate::physical(&checksum)?);
    println!("{report}");
    Ok(asset)
}

type PackageProbe = (ModuleManifest, Capabilities);

fn probe_aero_api3(command: Command, executable: &Path) -> Result<PackageProbe> {
    probe_api3(command, executable, true, |manifest| {
        let entry = "panel.js";
        let expected = [
            Contribution::InferenceBackend {
                id: Module::Aero.id().into(),
                responses: "/v1/responses".into(),
                compact: "/v1/responses/compact".into(),
            },
            Contribution::ClaudeCliCallbacks {},
            Contribution::Catalog,
            Contribution::Hook {
                phase: HookPhase::ProjectCatalog,
            },
            Contribution::SettingsSection {
                section: SettingsSection::AeroProfiles,
            },
            Contribution::EsmPanel(Panel {
                kind: PanelKind::Panel,
                id: "settings".into(),
                entry: entry.into(),
                revision: "1".into(),
                format: PanelFormat::Esm,
                uses: PanelUses {
                    settings: true,
                    toolbar: Some(ToolbarSlot::ModelRoutes),
                    catalog_edit: true,
                    background: false,
                },
                requests: vec![
                    PanelRequest::SettingsRead,
                    PanelRequest::SettingsWrite,
                    PanelRequest::NotificationShow,
                ],
            }),
        ];
        let version = crate::release::api3_version(&project_root(), Module::Aero)?;
        if manifest.id != Module::Aero.id()
            || manifest.module_version != version
            || manifest.host_api
                != (ApiRequirement {
                    major: 3,
                    min_minor: 0,
                })
            || manifest.contributions.len() != expected.len()
            || !expected
                .iter()
                .all(|entry| manifest.contributions.contains(entry))
            || manifest.validate(HOST_API_V3).is_err()
        {
            return Err("invalid Aero API3 package manifest".into());
        }
        Ok(Some((
            entry.into(),
            include_str!("../../modules/aero/web-api3/panel.js")
                .replace("\r\n", "\n")
                .into_bytes(),
        )))
    })
}

fn rust_panel_contract(module: Module, version: &str) -> Result<(Contribution, Panel)> {
    let (expected, requests) = match module {
        Module::Gateway => (
            Contribution::GatewayPlan {},
            ["connection", "clients", "usage"]
                .map(|operation| PanelRequest::ManagementRead {
                    operation: format!("gateway.{operation}"),
                })
                .into_iter()
                .chain(
                    ["create_client", "rotate_client", "revoke_client"].map(|operation| {
                        PanelRequest::ManagementWrite {
                            operation: format!("gateway.{operation}"),
                        }
                    }),
                )
                .chain([PanelRequest::NotificationShow])
                .collect(),
        ),
        Module::Decision => (
            Contribution::DecisionPlan {},
            vec![
                PanelRequest::SettingsRead,
                PanelRequest::SettingsWrite,
                PanelRequest::ManagementRead {
                    operation: "decision.models".into(),
                },
                PanelRequest::NavigationOpen,
            ],
        ),
        Module::Aggregate => (
            Contribution::AggregatePlan {},
            vec![
                PanelRequest::SettingsRead,
                PanelRequest::SettingsWrite,
                PanelRequest::NotificationShow,
            ],
        ),
        _ => return Err("unexpected API3 package module".into()),
    };
    let mut panel = Panel::settings("panel.js", version, requests);
    if module == Module::Aggregate {
        panel.uses.toolbar = Some(ToolbarSlot::ModelRoutes);
    }
    Ok((expected, panel))
}

fn probe_rust_api3(
    module: Module,
    crate_root: &Path,
    version: &str,
    command: Command,
    binary: &Path,
) -> Result<PackageProbe> {
    if module == Module::Team {
        return probe_api3(command, binary, true, |manifest| {
            if manifest.id != module.id()
                || manifest.module_version != version
                || manifest.validate_for_activation(HOST_API_V3).is_err()
            {
                return Err("invalid Team API3 package manifest".into());
            }
            Ok(None)
        });
    }
    let (expected, panel) = rust_panel_contract(module, version)?;
    let source =
        fs::read(crate_root.join("web").join(&panel.entry)).map_err(|error| error.to_string())?;
    let entry = panel.entry.clone();
    probe_api3(command, binary, false, |manifest| {
        let matches_panel = manifest.contributions.iter().any(|entry| {
            let Contribution::EsmPanel(declaration) = entry else {
                return false;
            };
            let mut declaration = declaration.clone();
            declaration.requests.sort_by_key(|request| {
                panel
                    .requests
                    .iter()
                    .position(|required| required == request)
            });
            declaration == panel
        });
        if manifest.id != module.id()
            || manifest.module_version != version
            || manifest.validate(HOST_API_V3).is_err()
            || manifest.contributions.len() != 2
            || !manifest.contributions.contains(&expected)
            || !matches_panel
        {
            return Err("invalid API3 package manifest".into());
        }
        Ok(Some((entry, source)))
    })
}

#[cfg(unix)]
static ACTIVE_PROBE: OnceLock<Mutex<Option<OwnedProcessTree>>> = OnceLock::new();

#[cfg(unix)]
pub(crate) fn reclaim_probe_on_job_signals() -> io::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .build()?;
    let mut signals = {
        let _entered = runtime.enter();
        [
            (SignalKind::interrupt(), 130),
            (SignalKind::terminate(), 143),
            (SignalKind::hangup(), 129),
        ]
        .into_iter()
        .map(|(kind, status)| Ok((signal(kind)?, status)))
        .collect::<io::Result<Vec<_>>>()?
    };
    let active = ACTIVE_PROBE.get_or_init(Mutex::default);
    std::thread::Builder::new().spawn(move || {
        let status = runtime.block_on(std::future::poll_fn(|context| {
            signals
                .iter_mut()
                .find_map(|(signal, status)| {
                    signal.poll_recv(context).is_ready().then_some(*status)
                })
                .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
        }));
        let mut active = active.lock().unwrap();
        drop(active.take());
        std::process::exit(status);
    })?;
    Ok(())
}

struct ProbeProcess<'a>(&'a Mutex<Option<OwnedProcessTree>>);

impl Drop for ProbeProcess<'_> {
    fn drop(&mut self) {
        drop(self.0.lock().unwrap().take());
    }
}

pub(crate) fn probe_aero_version(binary: &Path, api3: bool) -> Result<String> {
    if !api3 {
        return probe_api2(binary, Module::Aero).map(|(_, version)| version);
    }
    let (manifest, _) = probe_api3(Command::new(binary), binary, true, |manifest| {
        if manifest.id != Module::Aero.id() || manifest.validate(HOST_API_V3).is_err() {
            return Err("expected Aero API3 manifest".into());
        }
        Ok(None)
    })?;
    Ok(manifest.module_version)
}

fn probe_api3(
    mut command: Command,
    executable: &Path,
    has_data_port: bool,
    validate: impl FnOnce(&ModuleManifest) -> Result<Option<(String, Vec<u8>)>>,
) -> Result<PackageProbe> {
    let error = |error: &dyn std::fmt::Display| format!("{}: {error}", executable.display());
    let state = crate::temporary_directory("emp-api3-package-")?;
    let local = Mutex::default();
    #[cfg(unix)]
    let active = ACTIVE_PROBE.get().unwrap_or(&local);
    #[cfg(not(unix))]
    let active = &local;
    let child = ProbeProcess(active);
    let (input, output) = {
        let mut active = active.lock().unwrap();
        let process = active.insert(
            OwnedProcessTree::spawn(
                command.stdin(Stdio::piped()).stdout(Stdio::piped()),
                #[cfg(windows)]
                0,
            )
            .map_err(|cause| error(&cause))?,
        );
        (
            process.take_stdin().unwrap(),
            process.take_stdout().unwrap(),
        )
    };
    let peer = Peer::connect(
        Side::Host,
        BufReader::new(output),
        input,
        Handlers::default(),
    )
    .map_err(|cause| error(&cause))?;
    let bearer = ring::rand::generate::<[u8; 32]>(&ring::rand::SystemRandom::new())
        .map_err(|_| "could not generate API3 package probe bearer")?;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    let params = serde_json::to_value(Initialize {
        host_api: HOST_API_V3,
        state_dir: state.path().to_owned(),
        callback_port: None,
        module_bearer: URL_SAFE_NO_PAD.encode(bearer.expose()),
        core_bearer: String::new(),
    })
    .map_err(|cause| error(&cause))?;
    let handle = peer.handle();
    let reply = handle
        .call(INITIALIZE, params, Duration::from_secs(5))
        .map_err(|cause| error(&cause))?;
    let (
        Initialized {
            manifest,
            data_port,
        },
        capabilities,
    ) = Initialized::from_probe(reply).map_err(|cause| error(&cause))?;
    if let Some((entry, source)) = validate(&manifest).map_err(|cause| error(&cause))? {
        let panel: String = serde_json::from_value(
            handle
                .call(
                    READ_PANEL,
                    serde_json::to_value(PanelRead { entry }).map_err(|cause| error(&cause))?,
                    Duration::from_secs(5),
                )
                .map_err(|cause| error(&cause))?,
        )
        .map_err(|cause| error(&cause))?;
        if panel.as_bytes() != source {
            return Err(error(&"invalid API3 package panel resource"));
        }
    }
    if has_data_port != data_port.is_some() {
        return Err(error(&"unexpected API3 package data port"));
    }
    if let Some(port) = data_port {
        TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port.get())),
            Duration::from_secs(5),
        )
        .map_err(|cause| error(&cause))?;
    }
    handle.close_output();
    wait_for_api3_shutdown(
        || child.0.lock().unwrap().as_mut().unwrap().try_exit_success(),
        peer,
        Instant::now() + Duration::from_secs(5),
    )
    .map_err(|cause| error(&cause))?;
    Ok((manifest, capabilities))
}

fn wait_for_api3_shutdown(
    mut observe_exit: impl FnMut() -> io::Result<Option<bool>>,
    peer: Peer,
    deadline: Instant,
) -> io::Result<()> {
    let success = loop {
        if let Some(success) = observe_exit()? {
            break success;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "API3 package did not exit after stdin closed",
            ));
        }
        #[expect(clippy::disallowed_methods, reason = "按进程退出期限轮询制品进程")]
        std::thread::sleep(remaining.min(Duration::from_millis(10)));
    };
    if !success {
        return Err(io::Error::other("API3 package did not exit cleanly"));
    }
    peer.wait_until(deadline).map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "API3 package stdout did not close after stdin closed",
            )
        } else {
            error
        }
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ModuleBuild<'a> {
    StandaloneV2,
    BundledV2(&'a str),
    Api3,
}

fn module_build_command(
    root: &Path,
    modules: &[Module],
    build: ModuleBuild<'_>,
    target: Option<&Path>,
) -> Result<(Command, &'static str)> {
    let mut command = if matches!(build, ModuleBuild::BundledV2(_)) {
        let mut cargo = Command::new("cargo");
        cargo.env_remove("RUSTUP_TOOLCHAIN");
        cargo
    } else {
        Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
    };
    command
        .current_dir(root)
        .args(["build", "--locked", "--release", "--bins"]);
    let suffix = if build == ModuleBuild::Api3 {
        "-api3"
    } else {
        ""
    };
    for module in modules {
        command
            .arg("-p")
            .arg(format!("emp-mod-{}{suffix}", module.id()));
    }
    match build {
        ModuleBuild::BundledV2(version) => {
            command.env("EMP_LEGACY_CORE_VERSION", version);
        }
        ModuleBuild::StandaloneV2 | ModuleBuild::Api3 => {
            command.env_remove("EMP_LEGACY_CORE_VERSION");
        }
    }
    if let Some(path) = target {
        command.env("CARGO_TARGET_DIR", path);
    }
    append_package_path_remaps(&mut command, root, target)?;
    Ok((command, suffix))
}

fn build_modules(
    root: &Path,
    artifacts: &Path,
    modules: &[Module],
    build: ModuleBuild<'_>,
) -> Result<Vec<PathBuf>> {
    let api3 = build == ModuleBuild::Api3;
    let (mut command, suffix) = module_build_command(root, modules, build, None)?;
    if api3 {
        command.stdout(Stdio::from(io::stderr()));
    }
    run_command(&mut command)?;
    let target = std::env::var_os("CARGO_TARGET_DIR")
        .map_or_else(|| root.join("target"), |path| root.join(path))
        .join("release");
    modules
        .iter()
        .map(|module| {
            let binary = target.join(format!(
                "empmod-{}{suffix}{}",
                module.id(),
                std::env::consts::EXE_SUFFIX
            ));
            if api3 {
                let crate_root = root.join(format!("crates/emp-mod-{}{suffix}", module.id()));
                let version = crate::release::api3_version(root, *module)?;
                return package_api3(
                    artifacts,
                    *module,
                    |stage| {
                        let staged = stage.join(module.asset());
                        copy(&binary, &staged)?;
                        make_executable(&staged)?;
                        Ok(staged)
                    },
                    |staged| {
                        probe_rust_api3(
                            *module,
                            &crate_root,
                            &version,
                            Command::new(staged),
                            staged,
                        )
                    },
                );
            }
            probe_api2(&binary, *module)?;
            let artifact = artifacts.join(module.asset());
            copy(&binary, &artifact)?;
            make_executable(&artifact)?;
            Ok(artifact)
        })
        .collect()
}

fn frozen_source(root: &Path) -> Result<tempfile::TempDir> {
    let input = crate::release::FrozenApi2::read(root)?;
    let snapshot = crate::temporary_directory("emp-api2-source-")?;
    let archive = Command::new("git")
        .current_dir(root)
        .args([
            "archive",
            "--format=tar",
            &format!("{}^{{commit}}", input.commit),
        ])
        .output()
        .map_err(|error| format!("git archive API2 frozen commit {}: {error}", input.commit))?;
    if !archive.status.success() {
        return Err(format!(
            "cannot archive API2 frozen commit {}: {}",
            input.commit,
            String::from_utf8_lossy(&archive.stderr).trim()
        ));
    }
    tar::Archive::new(archive.stdout.as_slice())
        .unpack(snapshot.path())
        .map_err(|error| format!("extract API2 frozen commit {}: {error}", input.commit))?;
    Ok(snapshot)
}

pub(crate) fn probe_api2(binary: &Path, module: Module) -> Result<(String, String)> {
    let handshake = Command::new(crate::physical(binary)?)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("{}: {error}", binary.display()))?;
    let hello: Hello = serde_json::from_slice(&handshake.stdout)
        .map_err(|_| format!("Invalid module handshake for {}", module.id()))?;
    if !handshake.status.success()
        || hello.module != module
        || hello.protocol != legacy_v2::PROTOCOL
        || hello.host_api != Some(legacy_v2::HOST_API)
    {
        return Err(format!("Invalid module handshake for {}", module.id()));
    }
    let version = hello
        .module_version
        .filter(|version| !version.is_empty())
        .ok_or_else(|| format!("Missing API2 module version for {}", module.id()))?;
    Ok((hello.version, version))
}

fn build_frozen_modules(
    root: &Path,
    target: &Path,
    artifacts: &Path,
    manifest: &Path,
) -> Result<Vec<PathBuf>> {
    let version_at = |path: PathBuf, key| {
        let source =
            fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        crate::check::modules::version(&source, key)
            .map(str::to_owned)
            .ok_or_else(|| format!("{}: missing {key}", path.display()))
    };
    let core = version_at(root.join("Cargo.toml"), "workspace.version")?;
    let (mut command, _) = module_build_command(
        root,
        &Module::STANDARD,
        ModuleBuild::BundledV2(&core),
        Some(target),
    )?;
    run_command(&mut command)?;
    let mut verified = BTreeMap::new();
    for module in Module::STANDARD {
        let name = module.id();
        let binary = target
            .join("release")
            .join(format!("empmod-{name}{}", std::env::consts::EXE_SUFFIX));
        let asset = artifacts.join(module.asset());
        copy(&binary, &asset)?;
        make_executable(&asset)?;
        let (hello, version) = probe_api2(&asset, module)?;
        let expected = version_at(
            root.join(format!("crates/emp-mod-{name}/Cargo.toml")),
            "version",
        )?;
        if hello != core || version != expected.replace(".0-beta", "-beta") {
            return Err(format!(
                "Unexpected API2 {name} versions: Hello.version={hello}, module_version={version}; expected {core}, {expected}"
            ));
        }
        println!(
            "{} Hello.version={hello} module_version={version} size={} sha256={}",
            module.asset(),
            fs::metadata(&asset)
                .map_err(|error| error.to_string())?
                .len(),
            crate::sha256_file(&asset)?
        );
        verified.insert(module, (asset, version));
    }
    write_transition_manifest(manifest, |module| Ok(verified[&module].clone()))?;
    Ok(verified.into_values().map(|(asset, _)| asset).collect())
}

pub(crate) fn write_transition_manifest(
    manifest: &Path,
    payload: impl Fn(Module) -> Result<(PathBuf, String)>,
) -> Result {
    let mut entries = Vec::new();
    for module in [Module::Gateway, Module::Aggregate, Module::Decision] {
        let (path, version) = payload(module)?;
        entries.push(format!(
            "(Module::{module:?}, include_bytes!({path:?}), {:?}, {version:?})",
            crate::sha256_file(&path)?
        ));
    }
    fs::write(manifest, format!("&[{}]", entries.join(","))).map_err(|error| error.to_string())
}

fn build_binary(
    root: &Path,
    target: Target,
    resource: Option<&Path>,
    transition: &Path,
) -> Result<PathBuf> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let version = Command::new(&cargo)
        .arg("--version")
        .output()
        .map_err(|error| format!("Rust Cargo is required to build EMP: {error}"))?;
    if !String::from_utf8_lossy(&version.stdout).starts_with(&format!("cargo {RUST_TOOLCHAIN} ")) {
        return Err(format!(
            "Rust Cargo {RUST_TOOLCHAIN} is required to build EMP"
        ));
    }
    let mut command = Command::new(&cargo);
    command
        .current_dir(root)
        .env("EMP_TRANSITION_MANIFEST", transition);
    if std::env::var("CARGO_NET_OFFLINE")
        .is_ok_and(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        command.arg("--offline");
    }
    command.args([
        "build",
        "--locked",
        "--release",
        "--package",
        "emp-app",
        "--bin",
        PRODUCT_NAME,
    ]);
    if target.os == Os::Windows {
        let resource =
            resource.ok_or("Windows packaging requires compiled icon/version resources")?;
        command
            .env("EMP_PACKAGE_RESOURCE", resource)
            .env("EMP_REQUIRE_WINDOWS_RESOURCES", "1");
    }
    append_package_path_remaps(&mut command, root, None)?;
    run_command(&mut command)?;
    let target_root = std::env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .map_or_else(|| root.join("target"), |path| root.join(path));
    let executable = target_root
        .join("release")
        .join(format!("{PRODUCT_NAME}{}", target.executable_suffix()));
    if !executable.is_file() {
        return Err("Cargo did not produce the expected EMP executable".to_owned());
    }
    make_executable(&executable)?;
    Ok(executable)
}

fn append_package_path_remaps(command: &mut Command, root: &Path, target: Option<&Path>) -> Result {
    let mut package_flags = package_path_remap_flags(root, target)?;
    package_flags.extend(reproducible_link_flags(cfg!(windows)));
    let rustflags = merge_rustflags(
        std::env::var_os("CARGO_ENCODED_RUSTFLAGS").as_deref(),
        std::env::var_os("RUSTFLAGS").as_deref(),
        &package_flags,
    )?;
    command.env("CARGO_ENCODED_RUSTFLAGS", rustflags);
    Ok(())
}

fn reproducible_link_flags(windows_packages_link_with_msvc: bool) -> Vec<String> {
    windows_packages_link_with_msvc
        .then(|| "-Clink-arg=/Brepro".to_owned())
        .into_iter()
        .collect()
}

fn package_path_remap_flags(root: &Path, target: Option<&Path>) -> Result<Vec<String>> {
    let workspace = crate::physical(root)?;
    let home = user_home_directory();
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".cargo")));
    let rustup_home = std::env::var_os("RUSTUP_HOME")
        .map(PathBuf::from)
        .or_else(|| home.as_ref().map(|path| path.join(".rustup")));
    let target_dir = target
        .map(Path::to_owned)
        .or_else(|| std::env::var_os("CARGO_TARGET_DIR").map(PathBuf::from))
        .unwrap_or_else(|| workspace.join("target"));
    let roots = [
        (Some(workspace.clone()), "/workspace"),
        (Some(target_dir), "/build"),
        (cargo_home, "/cargo"),
        (rustup_home, "/rustup"),
        (home, "/user"),
    ];
    let mut remaps = Vec::new();
    for (path, destination) in roots {
        let Some(path) = path else {
            continue;
        };
        let path = if path.is_absolute() {
            path
        } else {
            workspace.join(path)
        };
        if !path.is_dir() {
            continue;
        }
        let path = crate::physical(&path)
            .map_err(|_| "could not resolve a package source directory for remapping".to_owned())?;
        if remaps.iter().any(|(existing, _)| existing == &path) {
            continue;
        }
        let source = path
            .to_str()
            .ok_or_else(|| "package source path remapping requires Unicode paths".to_owned())?
            .to_owned();
        remaps.push((path, format!("--remap-path-prefix={source}={destination}")));
    }
    remaps.sort_by(|(left, _), (right, _)| {
        left.components().count().cmp(&right.components().count())
    });
    Ok(remaps.into_iter().map(|(_, flag)| flag).collect())
}

#[cfg(windows)]
fn user_home_directory() -> Option<PathBuf> {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .or_else(|| {
            let mut home = std::env::var_os("HOMEDRIVE")?;
            home.push(std::env::var_os("HOMEPATH")?);
            Some(PathBuf::from(home))
        })
}

#[cfg(not(windows))]
fn user_home_directory() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

fn merge_rustflags(
    encoded: Option<&OsStr>,
    plain: Option<&OsStr>,
    additions: &[String],
) -> Result<OsString> {
    if let Some(encoded) = encoded {
        let mut merged = encoded.to_os_string();
        if !merged.is_empty() && !additions.is_empty() {
            merged.push("\u{1f}");
        }
        merged.push(additions.join("\u{1f}"));
        return Ok(merged);
    }
    if let Some(plain) = plain {
        let plain = plain.to_str().ok_or_else(|| {
            "RUSTFLAGS must be Unicode to preserve package path remapping".to_owned()
        })?;
        let mut flags = plain
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        flags.extend_from_slice(additions);
        return Ok(OsString::from(flags.join("\u{1f}")));
    }
    Ok(OsString::from(additions.join("\u{1f}")))
}

fn probe_version(executable: &Path) -> Result {
    let output = Command::new(executable)
        .arg("--version")
        .output()
        .map_err(|error| format!("packaged version probe failed: {error}"))?;
    let reported = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() || reported.trim() != format!("{PRODUCT_NAME} {VERSION}") {
        return Err(format!(
            "packaged version probe returned {:?}",
            reported.trim()
        ));
    }
    Ok(())
}

pub fn reserve_loopback_port() -> Result<u16> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|error| format!("reserve port: {error}"))?;
    Ok(listener
        .local_addr()
        .map_err(|error| format!("reserve port: {error}"))?
        .port())
}

fn smoke_service(root: &Path, executable: &Path, target: Target) -> Result {
    let temporary = crate::temporary_directory("emp-package-smoke-")?;
    let home = crate::physical(temporary.path())?;
    let codex_home = home.join("codex-home");
    fs::create_dir(&codex_home).map_err(|error| error.to_string())?;
    let port = reserve_loopback_port()?;
    let config = home.join("config.json");
    fs::write(
        &config,
        serde_json::json!({"host": "127.0.0.1", "port": port}).to_string(),
    )
    .map_err(|error| error.to_string())?;
    let output_path = home.join("service-output.txt");
    let output = File::create(&output_path).map_err(|error| error.to_string())?;
    let mut command = Command::new(executable);
    command
        .args(["serve", "--config"])
        .arg(&config)
        .args(["--port", &port.to_string()])
        .current_dir(&home)
        .env("CODEX_HOME", &codex_home)
        .env("EASY_MULTI_PROVIDER_MASTER_KEY", "")
        .env(
            "EASY_MULTI_PROVIDER_MASTER_KEY_FILE",
            home.join("state/master.key"),
        )
        .env_remove("EMP_UPDATE_READY")
        .env_remove("EMP_UPDATE_RESULT")
        .stdin(Stdio::null())
        .stdout(output.try_clone().map_err(|error| error.to_string())?)
        .stderr(output);
    match target.os {
        Os::Windows => command.env("LOCALAPPDATA", home.join("local-app-data")),
        Os::Macos => command.env("HOME", home.join("home")),
        Os::Linux => command.env("XDG_CONFIG_HOME", home.join("xdg-config")),
    };
    let mut service = KillOnDrop(
        command
            .spawn()
            .map_err(|error| format!("start packaged service: {error}"))?,
    );
    let expected_ui =
        fs::read(root.join("crates/emp-app/web/index.html")).map_err(|error| error.to_string())?;

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut last_error = String::from("no response");
    while Instant::now() < deadline {
        if let Ok(Some(status)) = service.0.try_wait() {
            let log = fs::read_to_string(&output_path).unwrap_or_default();
            return Err(format!(
                "packaged service exited ({status}) during smoke test: {}",
                log.trim()
            ));
        }
        let log = fs::read_to_string(&output_path).unwrap_or_default();
        let Some(bootstrap) = log
            .lines()
            .find_map(|line| line.strip_prefix("Open in browser: "))
            .and_then(|url| {
                url.split_once("bootstrap=")
                    .map(|(_, token)| token.split('&').next().unwrap_or("").trim().to_owned())
            })
        else {
            #[expect(
                clippy::disallowed_methods,
                reason = "启动地址由日志文件提供，以固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        match http(port, "GET", "/healthz", &[]) {
            Ok((200, _)) => {}
            Ok((status, _)) => {
                last_error = format!("health check returned HTTP {status}");
                #[expect(
                    clippy::disallowed_methods,
                    reason = "打包验收以固定间隔轮询服务健康状态"
                )]
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(error) => {
                last_error = error;
                #[expect(
                    clippy::disallowed_methods,
                    reason = "打包验收以固定间隔重试尚未就绪的 HTTP 服务"
                )]
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        }
        let (status, body) = http(port, "GET", "/", &[])?;
        if status != 200 {
            return Err(format!("packaged UI returned HTTP {status}"));
        }
        if body != expected_ui {
            return Err("packaged service did not serve the source Web UI bytes".to_owned());
        }
        let (status, body) = http(
            port,
            "POST",
            "/api/session",
            &[("X-EMP-Bootstrap", &bootstrap)],
        )?;
        let session = serde_json::from_slice::<serde_json::Value>(&body)
            .ok()
            .and_then(|value| value.get("session")?.as_str().map(str::to_owned))
            .filter(|session| status == 200 && !session.is_empty() && !bootstrap.is_empty())
            .ok_or("packaged service bootstrap did not establish a session")?;
        let (status, _) = http(port, "GET", "/api/config", &[("X-EMP-Session", &session)])?;
        if status != 200 {
            return Err(format!("packaged session was rejected with HTTP {status}"));
        }
        return Ok(());
    }
    Err(format!(
        "packaged service did not become ready: {last_error}"
    ))
}

pub struct KillOnDrop(pub Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// One HTTP/1.1 request on a fresh loopback connection; returns status and body.
pub fn http(
    port: u16,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> Result<(u16, Vec<u8>)> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(|error| error.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(2)))
        .map_err(|error| error.to_string())?;
    let body = if method == "POST" { "{}" } else { "" };
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request.push_str(body);
    stream
        .write_all(request.as_bytes())
        .map_err(|error| error.to_string())?;
    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|error| error.to_string())?;
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("incomplete HTTP response")?;
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    let status = head
        .split_whitespace()
        .nth(1)
        .and_then(|code| code.parse().ok())
        .ok_or("invalid HTTP status line")?;
    let body = response[split + 4..].to_vec();
    if head.contains("\r\ntransfer-encoding: chunked") {
        return Ok((status, dechunk(&body)?));
    }
    Ok((status, body))
}

fn dechunk(mut raw: &[u8]) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_end = raw
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or("invalid chunk")?;
        let size_text = String::from_utf8_lossy(&raw[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| "invalid chunk size")?;
        raw = &raw[line_end + 2..];
        if size == 0 {
            return Ok(body);
        }
        body.extend_from_slice(raw.get(..size).ok_or("truncated chunk")?);
        raw = raw.get(size + 2..).ok_or("truncated chunk")?;
    }
}

fn stage_release_files(
    root: &Path,
    destination: &Path,
    executable: &Path,
    target: Target,
) -> Result {
    fs::create_dir_all(destination).map_err(|error| error.to_string())?;
    let binary = destination.join(format!("{PRODUCT_NAME}{}", target.executable_suffix()));
    copy(executable, &binary)?;
    make_executable(&binary)?;
    for name in RELEASE_DOCUMENTS {
        copy(&root.join(name), &destination.join(name))?;
    }
    if target.os == Os::Linux {
        let installer = destination.join("install-user.sh");
        let script =
            fs::read(root.join("packaging/install-user.sh")).map_err(|error| error.to_string())?;
        fs::write(
            &installer,
            String::from_utf8_lossy(&script).replace("\r\n", "\n"),
        )
        .map_err(|error| error.to_string())?;
        make_executable(&installer)?;
        copy(
            &root.join("assets/branding/easy-multi-provider-icon.svg"),
            &destination.join("easy-multi-provider.svg"),
        )?;
    }
    Ok(())
}

fn write_zip(build_root: &Path, output: &Path, executable: &Path, target: Target) -> Result {
    let stage = build_root.join("zip-root");
    stage_release_files(
        &project_root(),
        &stage.join(PRODUCT_NAME),
        executable,
        target,
    )?;
    let system_root = std::env::var_os("SystemRoot").ok_or("SystemRoot is not set")?;
    run_command(
        Command::new(Path::new(&system_root).join("System32/tar.exe"))
            .current_dir(&stage)
            .args(["--format", "zip", "-cf"])
            .arg(output)
            .arg(PRODUCT_NAME),
    )
}

fn write_tar(build_root: &Path, output: &Path, executable: &Path, target: Target) -> Result {
    let stage = build_root.join("tar-root");
    stage_release_files(&project_root(), &stage, executable, target)?;
    let file = File::create(output).map_err(|error| error.to_string())?;
    let mut archive = tar::Builder::new(GzEncoder::new(file, Compression::default()));
    archive.mode(tar::HeaderMode::Deterministic);
    archive
        .append_dir_all(PRODUCT_NAME, &stage)
        .map_err(|error| format!("write {}: {error}", output.display()))?;
    archive
        .into_inner()
        .and_then(GzEncoder::finish)
        .map(drop)
        .map_err(|error| format!("write {}: {error}", output.display()))
}

fn validate_linux_archive(archive_path: &Path, executable: &Path) -> Result {
    let expected: BTreeSet<&str> = [
        "EMP",
        "EMP/EMP",
        "EMP/install-user.sh",
        "EMP/easy-multi-provider.svg",
        "EMP/README.md",
        "EMP/README.zh-CN.md",
        "EMP/LICENSE",
        "EMP/THIRD_PARTY_NOTICES.md",
    ]
    .into();
    let binary = fs::read(executable).map_err(|error| error.to_string())?;
    let file = File::open(archive_path).map_err(|error| error.to_string())?;
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(file));
    let mut seen = BTreeSet::new();
    for entry in archive.entries().map_err(|error| error.to_string())? {
        let mut entry = entry.map_err(|error| error.to_string())?;
        let path = entry
            .path()
            .map_err(|error| error.to_string())?
            .into_owned();
        let name = path.to_string_lossy().trim_end_matches('/').to_owned();
        if path.is_absolute()
            || path
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err("Linux archive contains an unsafe path".to_owned());
        }
        let kind = entry.header().entry_type();
        if (name == "EMP" && !kind.is_dir()) || (name != "EMP" && !kind.is_file()) {
            return Err("Linux archive may contain only regular files and its root".to_owned());
        }
        if name.ends_with(".py")
            || name.ends_with(".pyc")
            || name.to_ascii_lowercase().contains("python")
        {
            return Err("Linux archive must not contain a Python runtime".to_owned());
        }
        if name == "EMP/EMP" {
            if entry.header().mode().map_err(|error| error.to_string())? & 0o111 == 0 {
                return Err("Linux EMP executable is not marked executable".to_owned());
            }
            let mut bundled = Vec::new();
            entry
                .read_to_end(&mut bundled)
                .map_err(|error| error.to_string())?;
            if bundled != binary {
                return Err("Linux archive does not contain the Cargo-built EMP binary".to_owned());
            }
        }
        if !seen.insert(name) {
            return Err("Linux archive contains duplicate paths".to_owned());
        }
    }
    if seen.iter().map(String::as_str).collect::<BTreeSet<_>>() != expected {
        return Err("Linux archive layout differs from the updater contract".to_owned());
    }
    Ok(())
}

fn info_plist(version: &str) -> String {
    let bundle_version = version.split(['-', '+']).next().unwrap_or(version);
    let strings = [
        ("CFBundleDevelopmentRegion", "en"),
        ("CFBundleDisplayName", PRODUCT_NAME),
        ("CFBundleExecutable", PRODUCT_NAME),
        ("CFBundleIconFile", "easy-multi-provider.icns"),
        (
            "CFBundleIdentifier",
            "io.github.Killow1998.EasyMultiProvider",
        ),
        ("CFBundleInfoDictionaryVersion", "6.0"),
        ("CFBundleName", PRODUCT_NAME),
        ("CFBundlePackageType", "APPL"),
        ("CFBundleShortVersionString", bundle_version),
        ("CFBundleVersion", bundle_version),
    ];
    let mut plist = String::from(concat!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n",
        "<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n",
        "<plist version=\"1.0\">\n<dict>\n",
    ));
    for (key, value) in strings {
        plist.push_str(&format!("\t<key>{key}</key>\n\t<string>{value}</string>\n"));
    }
    plist.push_str("\t<key>LSUIElement</key>\n\t<true/>\n\t<key>NSHighResolutionCapable</key>\n\t<true/>\n</dict>\n</plist>\n");
    plist
}

fn write_macos_app(destination: &Path, executable: &Path, icon: &Path) -> Result {
    let contents = destination.join("Contents");
    let launchers = contents.join("MacOS");
    let resources = contents.join("Resources");
    for directory in [&launchers, &resources] {
        fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    }
    let main = destination.join(MACOS_BUNDLE_BINARY);
    copy(executable, &main)?;
    make_executable(&main)?;
    copy(icon, &resources.join("easy-multi-provider.icns"))?;
    let legacy = destination.join(MACOS_LEGACY_BINARY);
    fs::write(
        &legacy,
        "#!/bin/sh\nset -eu\ncontents_dir=$(CDPATH= cd \"$(dirname \"$0\")/..\" && pwd)\nexec \"$contents_dir/MacOS/EMP\" \"$@\"\n",
    )
    .map_err(|error| error.to_string())?;
    make_executable(&legacy)?;
    fs::write(contents.join("Info.plist"), info_plist(VERSION)).map_err(|error| error.to_string())
}

const HDIUTIL_CREATE_MAX_ATTEMPTS: usize = 3;
const HDIUTIL_CREATE_RETRY_DELAYS: [Duration; HDIUTIL_CREATE_MAX_ATTEMPTS - 1] =
    [Duration::from_millis(250), Duration::from_millis(750)];

fn is_hdiutil_resource_busy(stderr: &[u8]) -> bool {
    stderr.split(|byte| *byte == b'\n').any(|line| {
        line.strip_suffix(b"\r").unwrap_or(line) == b"hdiutil: create failed - Resource busy"
    })
}

fn run_hdiutil_create(command: &mut Command) -> Result {
    for attempt in 1..=HDIUTIL_CREATE_MAX_ATTEMPTS {
        let output = command
            .output()
            .map_err(|error| format!("could not run {:?}: {error}", command.get_program()))?;
        std::io::stdout()
            .write_all(&output.stdout)
            .map_err(|error| format!("could not write hdiutil stdout: {error}"))?;
        std::io::stderr()
            .write_all(&output.stderr)
            .map_err(|error| format!("could not write hdiutil stderr: {error}"))?;

        if output.status.success() {
            return Ok(());
        }
        if !is_hdiutil_resource_busy(&output.stderr) || attempt == HDIUTIL_CREATE_MAX_ATTEMPTS {
            return Err(format!(
                "{:?} failed with {}",
                command.get_program(),
                output.status
            ));
        }

        eprintln!(
            "hdiutil create reported transient Resource busy; retrying ({attempt}/{HDIUTIL_CREATE_MAX_ATTEMPTS})"
        );
        #[expect(
            clippy::disallowed_methods,
            reason = "hdiutil 返回 Resource busy 后按既有退避间隔重试"
        )]
        std::thread::sleep(HDIUTIL_CREATE_RETRY_DELAYS[attempt - 1]);
    }

    unreachable!("hdiutil create attempts are bounded")
}

fn write_dmg(
    root: &Path,
    build_root: &Path,
    output: &Path,
    executable: &Path,
    icon: &Path,
) -> Result {
    let stage = build_root.join("dmg-root");
    fs::create_dir_all(&stage).map_err(|error| error.to_string())?;
    write_macos_app(&stage.join(format!("{PRODUCT_NAME}.app")), executable, icon)?;
    for name in RELEASE_DOCUMENTS {
        copy(&root.join(name), &stage.join(name))?;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("/Applications", stage.join("Applications"))
        .map_err(|error| error.to_string())?;
    let mut command = Command::new("hdiutil");
    command
        .args(["create", "-volname", PRODUCT_NAME, "-srcfolder"])
        .arg(&stage)
        .args(["-ov", "-format", "UDZO"])
        .arg(output);
    run_hdiutil_create(&mut command)
}

pub(crate) fn write_team_package(binary: &Path, directory: &Path) -> Result {
    fs::create_dir_all(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let artifact = directory.join(Module::Team.asset());
    copy(binary, &artifact)?;
    make_executable(&artifact)?;
    write_checksum(&artifact)?;
    Ok(())
}

fn write_checksum(path: &Path) -> Result<PathBuf> {
    write_checksum_with_digest(path, &crate::sha256_file(path)?)
}

fn write_checksum_with_digest(path: &Path, digest: &str) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or("artifact has no file name")?
        .to_string_lossy();
    let checksum = path.with_added_extension("sha256");
    fs::write(&checksum, format!("{digest}  {name}\n")).map_err(|error| error.to_string())?;
    Ok(checksum)
}

fn package_api3(
    output: &Path,
    module: Module,
    prepare: impl FnOnce(&Path) -> Result<PathBuf>,
    probe: impl FnOnce(&Path) -> Result<PackageProbe>,
) -> Result<PathBuf> {
    let staging = crate::temporary_directory("emp-api3-package-")?;
    let binary = prepare(staging.path())?;
    let (manifest, capabilities) = probe(&binary)?;
    let os = std::env::consts::OS;
    let arch = std::env::consts::ARCH;
    let name = emp_updater::release::api3_asset(module.id(), os, arch);
    let probe =
        crate::release::ModuleAsset::from_probe(&binary, &name, os, arch, manifest, capabilities)?;
    publish_api3(output, &name, &probe, |asset| {
        copy(&binary, asset)?;
        make_executable(asset)
    })
}

fn publish_api3(
    output: &Path,
    name: &str,
    probe: &crate::release::ModuleAsset,
    install: impl FnOnce(&Path) -> Result,
) -> Result<PathBuf> {
    let asset = output.join(name);
    fs::create_dir_all(output).map_err(|error| format!("{}: {error}", output.display()))?;
    let report = output.join(format!("{name}.probe.json"));
    let mut file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&report)
        .map_err(|error| format!("{}: {error}", report.display()))?;
    let _delivery = file
        .try_clone()
        .and_then(emp_files::lock::FileLock::acquire)
        .map_err(|error| format!("{}: {error}", report.display()))?;
    install(&asset)?;
    write_checksum_with_digest(&asset, &probe.sha256)?;
    file.set_len(0)
        .map_err(|error| format!("{}: {error}", report.display()))?;
    serde_json::to_writer_pretty(&mut file, probe)
        .map_err(|error| format!("{}: {error}", report.display()))?;
    Ok(asset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn decision_probe_fixture() -> (tempfile::TempDir, emp_modules::manifest::ModuleManifest) {
        let dir = emp_test_support::fixture_dir().unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nversion = \"1.2.3\"\n",
        )
        .unwrap();
        fs::create_dir(dir.path().join("web")).unwrap();
        let manifest = emp_modules::manifest::ModuleManifest {
            id: "decision".into(),
            module_version: "1.2.3".into(),
            host_api: ApiRequirement {
                major: 3,
                min_minor: 0,
            },
            contributions: vec![
                Contribution::DecisionPlan {},
                Contribution::EsmPanel(Panel::settings(
                    "panel.js",
                    "1.2.3",
                    vec![
                        PanelRequest::SettingsRead,
                        PanelRequest::SettingsWrite,
                        PanelRequest::ManagementRead {
                            operation: "decision.models".into(),
                        },
                        PanelRequest::NavigationOpen,
                    ],
                )),
            ],
        };
        (dir, manifest)
    }

    #[cfg(unix)]
    fn run_decision_probe(
        root: &Path,
        manifest: &emp_modules::manifest::ModuleManifest,
        panel: &str,
    ) -> Result {
        let initialized = Initialized {
            manifest: manifest.clone(),
            data_port: None,
        }
        .with_capabilities(&[("lifecycle", 1)]);
        let source = fs::read_to_string(root.join("Cargo.toml")).unwrap();
        let version = crate::check::modules::version(&source, "version").unwrap();
        probe_rust_api3(
            Module::Decision,
            root,
            version,
            package_probe_worker(&initialized, panel),
            Path::new("probe-fixture"),
        )
        .map(drop)
    }

    #[test]
    fn frozen_package_reports_missing_input_invalid_sha_and_missing_commit() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let input = root.join("packaging/api2-freeze.json");
        let missing = build(root, true).unwrap_err();
        fs::create_dir(input.parent().unwrap()).unwrap();
        let mut config: serde_json::Value =
            serde_json::from_str(include_str!("../../packaging/api2-freeze.json")).unwrap();
        config["commit"] = "123abcd".into();
        fs::write(&input, config.to_string()).unwrap();
        let invalid = build(root, true).unwrap_err();

        config["commit"] = "0".repeat(40).into();
        fs::write(&input, config.to_string()).unwrap();
        crate::run_command(Command::new("git").current_dir(root).arg("init")).unwrap();
        let unknown = build(root, true).unwrap_err();
        assert!(
            missing.contains("api2-freeze.json")
                && invalid.contains("40-character Git commit SHA")
                && unknown.contains("cannot archive API2 frozen commit"),
            "missing: {missing}; invalid: {invalid}; unknown: {unknown}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn rust_package_probe_requires_the_exact_crlf_build_input() {
        let (dir, manifest) = decision_probe_fixture();
        let panel = "export function mount() {\r\n}\r\n";
        fs::write(dir.path().join("web/panel.js"), panel).unwrap();
        run_decision_probe(dir.path(), &manifest, panel).unwrap();
        let error =
            run_decision_probe(dir.path(), &manifest, &panel.replace("\r\n", "\n")).unwrap_err();
        assert!(
            error.contains("invalid API3 package panel resource"),
            "{error}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn decision_package_probe_rejects_a_manifest_without_settings_write() {
        let (dir, mut manifest) = decision_probe_fixture();
        let panel = "export function mount() {}\n";
        fs::write(dir.path().join("web/panel.js"), panel).unwrap();
        run_decision_probe(dir.path(), &manifest, panel).unwrap();
        let Contribution::EsmPanel(declaration) = &mut manifest.contributions[1] else {
            unreachable!()
        };
        declaration
            .requests
            .retain(|request| *request != PanelRequest::SettingsWrite);
        assert!(manifest.validate(HOST_API_V3).is_ok());
        let error = run_decision_probe(dir.path(), &manifest, panel).unwrap_err();
        assert!(error.contains("invalid API3 package manifest"), "{error}");
    }

    #[cfg(unix)]
    fn package_probe_worker(initialized: &serde_json::Value, panel: &str) -> Command {
        let mut worker = Command::new("/bin/sh");
        worker
            .args(["-c", "exec 3>&1 1>&2; exec \"$@\"", "fixture"])
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", "package::tests::probe_worker", "--nocapture"])
            .env("EMP_TEST_PACKAGE_INITIALIZED", initialized.to_string())
            .env("EMP_TEST_PACKAGE_PANEL", panel);
        worker
    }

    #[cfg(unix)]
    #[test]
    fn probe_worker() {
        let Ok(initialized) = std::env::var("EMP_TEST_PACKAGE_INITIALIZED") else {
            return;
        };
        let mut initialized: serde_json::Value = serde_json::from_str(&initialized).unwrap();
        let _listener = initialized.get_mut("data_port").map(|port| {
            let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            *port = serde_json::json!(listener.local_addr().unwrap().port());
            listener
        });
        let panel = std::env::var("EMP_TEST_PACKAGE_PANEL").unwrap();
        let mut handlers = Handlers::default();
        handlers.register(INITIALIZE, move |_, _, _| Ok(initialized.clone()));
        handlers.register(READ_PANEL, move |_, _, _| Ok(serde_json::json!(panel)));
        let output = File::options().write(true).open("/dev/fd/3").unwrap();
        Peer::connect(Side::Module, BufReader::new(io::stdin()), output, handlers)
            .unwrap()
            .wait()
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn aero_packaging_requires_both_contracts_at_version_one() {
        let version = crate::release::api3_version(&project_root(), Module::Aero).unwrap();
        let mut manifest = serde_json::json!({
            "id":"aero", "module_version":version,
            "host_api":{"major":3,"min_minor":0},
            "contributions":[
                {"type":"inference_backend","id":"aero","responses":"/v1/responses","compact":"/v1/responses/compact"},
                {"type":"claude_cli_callbacks"},
                {"type":"catalog"},
                {"type":"hook","phase":"project_catalog"},
                {"type":"settings_section","section":"aero_profiles"},
                {"type":"panel","id":"settings","entry":"panel.js","revision":"1","format":"esm",
                    "uses":{"settings":true,"toolbar":"model-routes","catalog_edit":true},
                    "requests":[{"kind":"settings.read"},{"kind":"settings.write"},{"kind":"notification.show"}]}
            ]
        });
        let panel = include_str!("../../modules/aero/web-api3/panel.js").replace("\r\n", "\n");
        let run = |manifest: &serde_json::Value| {
            let worker = package_probe_worker(
                &serde_json::json!({"manifest": manifest, "data_port": null}),
                &panel,
            );
            probe_aero_api3(worker, Path::new("Aero package fixture"))
        };
        let capabilities = serde_json::json!({
            "aero_catalog":1, "aero_history":1, "lifecycle":1, "diagnostics":1
        });
        for name in ["aero_catalog", "aero_history"] {
            for version in [None, Some(2)] {
                let mut offered = capabilities.clone();
                if let Some(version) = version {
                    offered[name] = serde_json::json!(version);
                } else {
                    offered.as_object_mut().unwrap().remove(name);
                }
                manifest["capabilities"] = offered;
                let error = run(&manifest).unwrap_err();
                assert!(
                    error.contains(&format!("module aero requires {name}=1")),
                    "{error}"
                );
            }
        }
        manifest["capabilities"] = capabilities.clone();
        let (_, probed) = run(&manifest).unwrap();
        assert_eq!(serde_json::to_value(probed).unwrap(), capabilities);
    }

    #[test]
    fn concurrent_packages_publish_matching_asset_and_sidecars() {
        use emp_test_support::{Deadline, Observation, test_timeout};
        use std::sync::mpsc;

        let directory = emp_test_support::fixture_dir().unwrap();
        let output = directory.path().join("output");
        let (os, arch) = (std::env::consts::OS, std::env::consts::ARCH);
        let name = emp_updater::release::api3_asset(Module::Aero.id(), os, arch);
        let receipt = output.join(format!("{name}.probe.json"));
        let build = |content: &str, version: &str| {
            let binary = directory.path().join(version);
            fs::write(&binary, content).unwrap();
            let manifest = ModuleManifest {
                id: "aero".into(),
                module_version: version.into(),
                host_api: ApiRequirement {
                    major: 3,
                    min_minor: 0,
                },
                contributions: vec![],
            };
            crate::release::ModuleAsset::from_probe(
                &binary,
                &name,
                os,
                arch,
                manifest,
                Capabilities::new(),
            )
            .unwrap()
        };
        let first = build("first bytes", "1.0.0");
        let first_checksum = first.sha256.clone();
        let first_output = output.clone();
        let first_name = name.clone();
        let (release, wait) = mpsc::channel();
        let first = Observation::spawn(move |observation| {
            let copied = observation.next_request().unwrap();
            publish_api3(&first_output, &first_name, &first, |asset| {
                fs::write(asset, "first bytes").map_err(|error| error.to_string())?;
                copied.complete(());
                wait.recv().map_err(|error| error.to_string())
            })
            .unwrap();
        });
        let release_first = release;
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        first
            .begin(deadline, "first package binary copied")
            .wait()
            .unwrap();
        let second = build("second bytes", "2.0.0");
        let lock = File::options()
            .read(true)
            .write(true)
            .open(&receipt)
            .unwrap();
        let locked = matches!(
            emp_files::lock::FileLock::try_acquire(lock),
            Err(std::fs::TryLockError::WouldBlock)
        );
        release_first.send(()).unwrap();
        assert!(
            locked,
            "first package released its lock before publishing sidecars"
        );

        let path = publish_api3(&output, &name, &second, |asset| {
            let checksum = fs::read_to_string(asset.with_added_extension("sha256")).unwrap();
            assert_eq!(checksum, format!("{first_checksum}  {name}\n"));
            fs::write(asset, "second bytes").map_err(|error| error.to_string())
        })
        .unwrap();
        drop(first);
        let digest = crate::sha256_file(&path).unwrap();
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "second bytes");
        assert_eq!(report["module_version"], "2.0.0");
        assert_eq!(report["sha256"], digest);
        assert_eq!(
            fs::read_to_string(path.with_added_extension("sha256")).unwrap(),
            format!("{digest}  {name}\n"),
        );
        assert_eq!(fs::read_dir(output).unwrap().count(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn aero_package_probe_times_out_on_process_exit_or_inherited_stdout() {
        use emp_test_support::{Deadline, Observation, test_timeout};

        for (script, diagnostic) in [
            ("exec cat", "package did not exit"),
            ("exec 3<&0; cat <&3 & exit", "package stdout did not close"),
        ] {
            let (control, release) = io::pipe().unwrap();
            let (unused_input, input) = io::pipe().unwrap();
            let mut child = OwnedProcessTree::spawn(
                Command::new("/bin/sh")
                    .args(["-c", script])
                    .stdin(control)
                    .stdout(Stdio::piped()),
            )
            .unwrap();
            let peer = Peer::connect(
                Side::Host,
                BufReader::new(child.take_stdout().unwrap()),
                input,
                Handlers::default(),
            )
            .unwrap();
            let probe_timeout = test_timeout(Duration::from_millis(500)).duration();
            let observation = Observation::spawn(move |probe| {
                probe.observe(|_| {
                    peer.handle().close_output();
                    wait_for_api3_shutdown(
                        move || child.try_exit_success(),
                        peer,
                        Instant::now() + probe_timeout,
                    )
                });
            });
            let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
            let result = observation.begin(deadline, diagnostic).wait();
            drop(release);
            drop(unused_input);
            let error = result.unwrap().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(error.to_string().contains(diagnostic), "{error}");
        }
    }

    #[cfg(unix)]
    mod unix_probe {
        use super::*;
        use emp_test_support::{
            Deadline, DeadlineIo, Observation, OwnedChild, accept_blocking, test_timeout,
        };
        use rustix::{
            io::Errno,
            process::{
                Pid, Signal, WaitId, WaitIdOptions, getpgid, getppid, kill_process_group, setpgid,
                test_kill_process, waitid,
            },
        };
        use std::{
            io::BufRead,
            os::{
                fd::OwnedFd,
                unix::process::{CommandExt, ExitStatusExt},
            },
        };

        const FIXTURE_MODE: &str = "EMP_TEST_PACKAGE_PROBE";
        const FIXTURE_GROUP: &str = "EMP_TEST_PACKAGE_PROBE_GROUP";
        const FIXTURE_OUTPUT: &str = "EMP_TEST_PACKAGE_PROBE_OUTPUT";

        fn fixture_command(mode: &str) -> Command {
            let mut command = Command::new("/bin/sh");
            let redirect = if matches!(mode, "descendant" | "interrupt-child") {
                "exec 0<&2 3>&1 1>/dev/null; exec \"$@\""
            } else {
                "exec 3>&1 1>/dev/null; exec \"$@\""
            };
            command
                .args(["-c", redirect, "fixture"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "package::tests::unix_probe::subprocess_fixture",
                    "--nocapture",
                ])
                .env(FIXTURE_MODE, mode);
            command
        }

        #[test]
        fn subprocess_fixture() {
            let Ok(mode) = std::env::var(FIXTURE_MODE) else {
                return;
            };
            if mode == "interrupt-probe" {
                reclaim_probe_on_job_signals().unwrap();
                probe_api3(
                    fixture_command("interrupt-child"),
                    Path::new("interrupt-fixture"),
                    false,
                    |_| unreachable!(),
                )
                .unwrap();
                return;
            }
            if mode == "move" {
                setpgid(None, Some(getpgid(getppid()).unwrap())).unwrap();
            }
            if mode == "launcher" {
                let reaper = fixture_command("reaper")
                    .process_group(0)
                    .env(FIXTURE_GROUP, std::process::id().to_string())
                    .stdin(Stdio::null())
                    .spawn()
                    .unwrap();
                drop(reaper);
            }
            if mode == "reaper" {
                let group = std::env::var(FIXTURE_GROUP).unwrap().parse().unwrap();
                let address = std::env::var(FIXTURE_OUTPUT).unwrap().parse().unwrap();
                let output = fixture_deadline().connect(address).unwrap();
                let mut descendant = fixture_command("descendant")
                    .process_group(group)
                    .stdout(OwnedFd::from(output))
                    .spawn()
                    .unwrap();
                let status = descendant.wait().unwrap();
                eprintln!(
                    "{} {}",
                    descendant.id(),
                    status.signal().unwrap_or_default()
                );
                return;
            }
            if mode != "launcher" {
                eprintln!("{}", std::process::id());
            }
            io::copy(&mut io::stdin().lock(), &mut io::sink()).unwrap();
        }

        fn fixture_deadline() -> Deadline {
            Deadline::after(test_timeout(Duration::from_secs(5)))
        }

        fn fixture_reports() -> (BufReader<DeadlineIo<TcpStream>>, TcpStream) {
            let events = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let deadline = fixture_deadline();
            let reader = deadline.connect(events.local_addr().unwrap()).unwrap();
            let (writer, _) = accept_blocking(&events).unwrap();
            (BufReader::new(deadline.io(reader)), writer)
        }

        fn read_report(reports: &mut BufReader<DeadlineIo<TcpStream>>, stage: &str) -> String {
            reports.get_mut().set_deadline(&fixture_deadline());
            let mut line = String::new();
            reports
                .read_line(&mut line)
                .unwrap_or_else(|error| panic!("{stage}: {error}"));
            assert!(!line.is_empty(), "{stage}: fixture report stream closed");
            line
        }

        fn ready_pid(reports: &mut BufReader<DeadlineIo<TcpStream>>, stage: &str) -> Pid {
            let line = read_report(reports, stage);
            let pid = line
                .trim()
                .parse::<i32>()
                .unwrap_or_else(|_| panic!("{stage}: {line:?}"));
            assert!(pid > 0, "{stage}: invalid PID {pid}");
            Pid::from_raw(pid).unwrap()
        }

        fn observe_shutdown(
            mut child: OwnedProcessTree,
            peer: Peer,
        ) -> Observation<io::Result<()>> {
            Observation::spawn(move |probe| {
                probe.observe(|_| {
                    peer.handle().close_output();
                    let timeout = test_timeout(Duration::from_millis(500)).duration();
                    wait_for_api3_shutdown(
                        move || child.try_exit_success(),
                        peer,
                        Instant::now() + timeout,
                    )
                });
            })
        }

        #[test]
        fn api3_probe_reaps_the_descendant_holding_stdout_after_the_launcher_exits() {
            let (mut reports, report) = fixture_reports();
            let stdout = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
            let mut launcher = OwnedProcessTree::spawn(
                fixture_command("launcher")
                    .env(FIXTURE_OUTPUT, stdout.local_addr().unwrap().to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(OwnedFd::from(report)),
            )
            .unwrap();
            let pid = ready_pid(&mut reports, "descendant PID readiness");
            let (output, _) = accept_blocking(&stdout).unwrap();
            let peer = Peer::connect(
                Side::Host,
                BufReader::new(output.try_clone().unwrap()),
                launcher.take_stdin().unwrap(),
                Handlers::default(),
            )
            .unwrap();
            let shutdown = observe_shutdown(launcher, peer);
            let mut reports = reports;

            let error = shutdown
                .begin(fixture_deadline(), "probe return after stdout timeout")
                .wait()
                .unwrap()
                .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(
                error.to_string().contains("package stdout did not close"),
                "{error}"
            );

            assert_eq!(
                read_report(&mut reports, "descendant SIGKILL status").trim(),
                format!("{} {}", pid.as_raw_pid(), Signal::KILL.as_raw())
            );
            assert_eq!(
                fixture_deadline()
                    .io(output)
                    .read(&mut [0])
                    .expect("stdout EOF after descendant reaping"),
                0
            );
        }

        #[test]
        fn api3_probe_times_out_and_reaps_the_launcher_that_changed_groups() {
            let (mut reports, report) = fixture_reports();
            let (control, release) = io::pipe().unwrap();
            let (unused_input, input) = io::pipe().unwrap();
            let mut launcher = OwnedProcessTree::spawn(
                fixture_command("move")
                    .stdin(control)
                    .stdout(Stdio::piped())
                    .stderr(OwnedFd::from(report)),
            )
            .unwrap();
            let pid = ready_pid(&mut reports, "launcher PID readiness after changing groups");
            assert_eq!(getpgid(Some(pid)).unwrap(), getpgid(None).unwrap());
            let peer = Peer::connect(
                Side::Host,
                BufReader::new(launcher.take_stdout().unwrap()),
                input,
                Handlers::default(),
            )
            .unwrap();
            let shutdown = observe_shutdown(launcher, peer);
            let result = shutdown
                .begin(
                    fixture_deadline(),
                    "probe return after process exit timeout",
                )
                .wait();
            drop(release);
            drop(unused_input);
            let error = result.unwrap().unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::TimedOut);
            assert!(
                error.to_string().contains("package did not exit"),
                "{error}"
            );
            #[expect(
                clippy::disallowed_methods,
                reason = "验证探针已回收测试夹具的直接子进程"
            )]
            let observed = waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            );
            assert!(matches!(observed, Err(Errno::CHILD)));
        }

        #[test]
        fn interrupt_reaps_the_active_package_probe_before_exiting() {
            let (mut reports, report) = fixture_reports();
            let state = emp_test_support::fixture_dir().unwrap();
            let mut command = fixture_command("interrupt-probe");
            command
                .env("TMPDIR", state.path())
                .stderr(OwnedFd::from(report));
            let mut package = OwnedChild::spawn(command).unwrap();
            let pid = ready_pid(&mut reports, "active probe PID readiness before SIGINT");
            kill_process_group(
                Pid::from_raw(package.id().try_into().unwrap()).unwrap(),
                Signal::INT,
            )
            .unwrap();
            let status = package
                .wait_until(fixture_deadline())
                .expect("package exit after SIGINT")
                .status;
            assert_eq!(status.code(), Some(130));
            assert_eq!(test_kill_process(pid), Err(Errno::SRCH));
        }
    }

    #[cfg(unix)]
    fn fake_hdiutil(directory: &Path, action: &str) -> Command {
        let executable = directory.join("fake-hdiutil");
        let body = format!(
            r#"count=0
if [ -f "$FAKE_HDIUTIL_COUNT" ]; then
  count=$(cat "$FAKE_HDIUTIL_COUNT")
fi
count=$((count + 1))
printf '%s' "$count" > "$FAKE_HDIUTIL_COUNT"
{action}
"#
        );
        fs::write(&executable, format!("#!/bin/sh\nset -eu\n{body}")).unwrap();
        make_executable(&executable).unwrap();
        let mut command = Command::new("/bin/sh");
        command.arg(executable);
        command.env("FAKE_HDIUTIL_COUNT", directory.join("count"));
        command
    }

    #[test]
    fn hdiutil_busy_match_requires_the_exact_transient_diagnostic() {
        assert!(is_hdiutil_resource_busy(
            b"hdiutil: create failed - Resource busy\r\n"
        ));
        assert!(!is_hdiutil_resource_busy(
            b"hdiutil: create failed - Operation not permitted\n"
        ));
        assert!(!is_hdiutil_resource_busy(
            b"other command failed - Resource busy\n"
        ));
    }

    #[cfg(unix)]
    #[test]
    fn hdiutil_create_recovers_from_one_transient_busy_failure() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let mut command = fake_hdiutil(
            directory.path(),
            r#"if [ "$count" -eq 1 ]; then
  echo 'hdiutil: create failed - Resource busy' >&2
  exit 1
fi
echo created"#,
        );

        run_hdiutil_create(&mut command).unwrap();

        assert_eq!(
            fs::read_to_string(directory.path().join("count")).unwrap(),
            "2"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hdiutil_create_stops_after_three_busy_failures() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let mut command = fake_hdiutil(
            directory.path(),
            "echo 'hdiutil: create failed - Resource busy' >&2\nexit 1",
        );

        assert!(run_hdiutil_create(&mut command).is_err());

        assert_eq!(
            fs::read_to_string(directory.path().join("count")).unwrap(),
            "3"
        );
    }

    #[cfg(unix)]
    #[test]
    fn hdiutil_create_does_not_retry_other_failures() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let mut command = fake_hdiutil(
            directory.path(),
            "echo 'hdiutil: create failed - Operation not permitted' >&2\nexit 1",
        );

        assert!(run_hdiutil_create(&mut command).is_err());

        assert_eq!(
            fs::read_to_string(directory.path().join("count")).unwrap(),
            "1"
        );
    }

    #[test]
    fn package_path_remaps_preserve_encoded_rustflags() {
        let additions = ["--remap-path-prefix=/cargo cache=/cargo".to_owned()];
        let merged = merge_rustflags(
            Some(OsStr::new("-C\u{1f}debuginfo=2")),
            Some(OsStr::new("-D ignored")),
            &additions,
        )
        .unwrap();
        assert_eq!(
            merged.to_str().unwrap().split('\u{1f}').collect::<Vec<_>>(),
            [
                "-C",
                "debuginfo=2",
                "--remap-path-prefix=/cargo cache=/cargo"
            ]
        );
    }

    #[test]
    fn package_path_remaps_convert_plain_rustflags_by_whitespace() {
        let addition = "--remap-path-prefix=/cargo=/cargo";
        let additions = [addition.to_owned()];
        let merged = merge_rustflags(
            None,
            Some(OsStr::new("-C opt-level=2  --cfg plain_flag")),
            &additions,
        )
        .unwrap();
        assert_eq!(
            merged.to_str().unwrap().split('\u{1f}').collect::<Vec<_>>(),
            ["-C", "opt-level=2", "--cfg", "plain_flag", addition]
        );
    }

    #[test]
    fn package_path_remaps_use_generic_workspace_prefixes() {
        let flags = package_path_remap_flags(&crate::project_root(), None).unwrap();
        assert!(flags.iter().any(|flag| flag.ends_with("=/workspace")));
        assert!(
            flags
                .iter()
                .all(|flag| flag.starts_with("--remap-path-prefix="))
        );
    }

    #[test]
    fn msvc_package_builds_link_without_a_build_timestamp() {
        assert_eq!(reproducible_link_flags(true), ["-Clink-arg=/Brepro"]);
        assert!(reproducible_link_flags(false).is_empty());
    }

    #[test]
    fn info_plist_lists_sorted_keys_with_the_numeric_bundle_version() {
        let plist = info_plist("0.12.2");
        assert!(plist.contains("<key>CFBundleShortVersionString</key>\n\t<string>0.12.2</string>"));
        let keys: Vec<_> = plist
            .lines()
            .filter_map(|line| line.trim().strip_prefix("<key>")?.strip_suffix("</key>"))
            .collect();
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted);
        assert!(plist.contains("<key>LSUIElement</key>\n\t<true/>"));
    }

    #[test]
    fn dechunk_joins_chunks_and_rejects_truncation() {
        assert_eq!(
            dechunk(b"3\r\nabc\r\n2;x=1\r\nde\r\n0\r\n\r\n").unwrap(),
            b"abcde"
        );
        assert!(dechunk(b"5\r\nab").is_err());
    }

    #[test]
    fn update_package_names_match_the_release_manifest() {
        let names: Vec<_> = [
            Target {
                os: Os::Windows,
                arch: "x86_64",
            },
            Target {
                os: Os::Linux,
                arch: "x86_64",
            },
            Target {
                os: Os::Linux,
                arch: "arm64",
            },
            Target {
                os: Os::Macos,
                arch: "x86_64",
            },
            Target {
                os: Os::Macos,
                arch: "arm64",
            },
        ]
        .into_iter()
        .map(Target::update_package)
        .collect();
        // Intel and Apple Silicon Macs each get their own native disk image.
        assert_eq!(
            names,
            [
                "EMP.exe",
                "EMP-linux-x86_64.tar.gz",
                "EMP-linux-arm64.tar.gz",
                "EMP-macos-x86_64.dmg",
                "EMP-macos-arm64.dmg"
            ]
        );
    }
}
