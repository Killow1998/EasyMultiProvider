use super::{Emp, Workspace, http::read_message, io_timeout};
use emp_test_support::{Deadline, DeadlineIo, OwnedChild, TestBudget, test_timeout};
use emp_updater::release::{MODULE_COMPAT, api3_asset};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Deref;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub const IDS: [&str; 3] = ["decision", "gateway", "aggregate"];

#[derive(Clone)]
pub struct BuiltModule {
    pub id: String,
    pub version: String,
    pub digest: String,
    host_api: u64,
    bytes: Arc<Vec<u8>>,
}

impl BuiltModule {
    pub fn current(id: &str) -> Self {
        Self::read(
            Path::new(env!("CARGO_BIN_EXE_EMP"))
                .parent()
                .expect("EMP build directory"),
            id,
        )
    }

    pub fn next(id: &str) -> Self {
        let directory = std::env::var_os("EMP_E2E_MODULE_NEXT_DIR").expect(
            "M01 requires higher-version real module binaries: build emp-mod-decision, \
             emp-mod-gateway and emp-mod-aggregate in a separate versioned workspace, \
             then set EMP_E2E_MODULE_NEXT_DIR to its target/debug (or release) directory",
        );
        Self::read(Path::new(&directory), id)
    }

    pub fn decision_api3() -> Self {
        Self::api3(
            "decision",
            include_str!("../../../emp-mod-decision-api3/Cargo.toml"),
        )
    }

    pub fn gateway_api3() -> Self {
        Self::api3(
            "gateway",
            include_str!("../../../emp-mod-gateway-api3/Cargo.toml"),
        )
    }

    pub fn aggregate_api3() -> Self {
        Self::api3(
            "aggregate",
            include_str!("../../../emp-mod-aggregate-api3/Cargo.toml"),
        )
    }

    pub fn team_package(host_api: u64) -> Self {
        let package = Self::team_package_path(host_api);
        let module = if host_api == 3 {
            Self::api3_package(
                &package,
                "team",
                include_str!("../../../emp-mod-team-api3/Cargo.toml"),
            )
        } else {
            Self::from_binary(&package, "team")
        };
        assert_eq!(module.host_api, host_api, "Team package host API");
        let checksum = package.with_file_name(format!("{}.sha256", module.asset_name()));
        let expected = std::fs::read_to_string(checksum).expect("Team package checksum");
        assert_eq!(
            expected.split_whitespace().next(),
            Some(module.digest.as_str())
        );
        module
    }

    pub fn team_package_path(host_api: u64) -> PathBuf {
        let packages =
            std::env::var_os("EMP_E2E_TEAM_PACKAGES").expect("Team packages from module-e2e");
        Path::new(&packages)
            .join(host_api.to_string())
            .join(format!(
                "EMP-mod-team-{}-{}{}",
                std::env::consts::OS,
                std::env::consts::ARCH,
                std::env::consts::EXE_SUFFIX,
            ))
    }

    fn api3(id: &str, manifest: &str) -> Self {
        let binary = Path::new(env!("CARGO_BIN_EXE_EMP"))
            .with_file_name(format!("empmod-{id}-api3{}", std::env::consts::EXE_SUFFIX));
        Self::api3_package(&binary, id, manifest)
    }

    fn api3_package(binary: &Path, id: &str, manifest: &str) -> Self {
        let version = manifest
            .lines()
            .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
            .expect("API3 package version");
        Self::from_api3_binary(binary, id, version)
    }

    pub fn from_api3_binary(binary: &Path, id: &str, version: &str) -> Self {
        let bytes = std::fs::read(binary)
            .unwrap_or_else(|error| panic!("build {} with module-e2e: {error}", binary.display()));
        Self {
            id: id.into(),
            version: version.into(),
            digest: format!("{:x}", Sha256::digest(&bytes)),
            host_api: 3,
            bytes: Arc::new(bytes),
        }
    }

    pub fn stage(&self, directory: &Path) -> Value {
        let path = self.installed_path(directory);
        std::fs::write(&path, self.bytes.as_slice()).expect("stage packaged module");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("make packaged module executable");
        json!({"digest":self.digest,"version":self.version})
    }

    fn installed_path(&self, directory: &Path) -> PathBuf {
        directory.join(format!(
            "{}-{}{}",
            self.id,
            self.digest,
            std::env::consts::EXE_SUFFIX
        ))
    }

    pub fn stage_with_start_log(&mut self, directory: &Path) -> (Value, PathBuf) {
        self.stage_with_start_check(directory, "")
    }

    #[cfg(target_os = "linux")]
    #[allow(dead_code, reason = "Used by the packaged Aero fallback scenario")]
    pub fn stage_with_handoff_log(
        &mut self,
        directory: &Path,
        prior_starts: &Path,
    ) -> (Value, PathBuf) {
        let log = prior_starts.file_name().unwrap().to_str().unwrap();
        self.stage_with_start_check(
            directory,
            &format!(
                "set -o pipefail\nread -r candidate < \"${{0%/*}}/{log}\" || exit 1\n\
                test ! -e \"/proc/$candidate\" || exit 1\n\
                ps -eo pid=,pgid=,stat= | awk -v group=\"$candidate\" \
                '$2 == group && $3 !~ /^[ZX]/ {{print $1}}' > \"$0.handoff\" || exit 1\n"
            ),
        )
    }

    fn stage_with_start_check(&mut self, directory: &Path, check: &str) -> (Value, PathBuf) {
        let launcher = format!(
            "#!/bin/bash\n{check}printf '%s\\n' \"$$\" >> \"$0.starts\" || exit 1\nexec -a \"$0\" \"$0.{}\" \"$@\"\n",
            self.digest,
        );
        let binary_suffix = self.digest.clone();
        self.digest = format!("{:x}", Sha256::digest(launcher.as_bytes()));
        let path = self.installed_path(directory);
        let binary = path.with_extension(binary_suffix);
        std::fs::write(&binary, self.bytes.as_slice()).expect("stage real module");
        std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o700))
            .expect("make real module executable");
        emp_test_support::write_executable(&path, &launcher);
        self.bytes = Arc::new(launcher.into_bytes());
        let starts = path.with_extension("starts");
        std::fs::write(&starts, "").expect("initialize module start log");
        (json!({"digest":self.digest,"version":self.version}), starts)
    }

    fn read(directory: &Path, id: &str) -> Self {
        let binary = directory.join(format!("empmod-{id}{}", std::env::consts::EXE_SUFFIX));
        Self::from_binary(&binary, id)
    }

    pub fn from_binary(binary: &Path, id: &str) -> Self {
        let bytes = std::fs::read(binary).unwrap_or_else(|error| {
            panic!(
                "missing real module binary {}: {error}; first run cargo build --locked \
                 -p emp-mod-decision -p emp-mod-gateway -p emp-mod-aggregate --bins \
                 using the same target directory and profile as EMP",
                binary.display()
            )
        });
        let output = OwnedChild::output(Command::new(binary), Deadline::after(io_timeout()))
            .unwrap_or_else(|error| panic!("{}: {error}", binary.display()));
        assert!(
            output.status.success(),
            "{}: {:?}",
            binary.display(),
            output
        );
        let hello: Value = serde_json::from_slice(&output.stdout).expect("real module handshake");
        assert_eq!(hello["module"], id, "{}: {hello}", binary.display());
        assert_eq!(hello["protocol"], 1, "{hello}");
        Self {
            id: id.into(),
            version: hello["module_version"]
                .as_str()
                .filter(|version| !version.is_empty())
                .expect("module handshake version")
                .into(),
            host_api: hello["host_api"].as_u64().expect("module host API"),
            digest: format!("{:x}", Sha256::digest(&bytes)),
            bytes: Arc::new(bytes),
        }
    }

    fn asset_name(&self) -> String {
        format!(
            "EMP-mod-{}-{}-{}{}",
            self.id,
            std::env::consts::OS,
            std::env::consts::ARCH,
            std::env::consts::EXE_SUFFIX
        )
    }

    fn tag(&self) -> String {
        format!("emp-mod-{}-api{}-v{}", self.id, self.host_api, self.version)
    }
}

#[derive(Clone, Copy)]
pub enum Fault {
    None,
    Digest,
    Executable,
    MissingCapability,
    RequiresNewerHost,
}

struct Asset {
    module: BuiltModule,
    fault: Fault,
}

impl Asset {
    fn min_minor(&self) -> u16 {
        if matches!(self.fault, Fault::RequiresNewerHost) {
            emp_modules::manifest::HOST_API_V3.minor + 1
        } else if self.module.id == "aero"
            && emp_updater::release::module_version(&self.module.version)
                .is_some_and(|version| version >= (0, 11, 0, false, 0))
        {
            emp_modules::handshake::AERO_LEGACY_PAIRS_MINOR
        } else {
            0
        }
    }

    fn bytes(&self) -> &[u8] {
        match self.fault {
            Fault::Executable => b"damaged module executable\n",
            _ => &self.module.bytes,
        }
    }

    fn digest(&self) -> String {
        match self.fault {
            Fault::Digest => "0".repeat(64),
            _ => format!("{:x}", Sha256::digest(self.bytes())),
        }
    }

    fn metadata(&self, base: &str, tag: &str) -> Value {
        let name = self.release_name();
        let digest = self.digest();
        json!({"name":name, "size":self.bytes().len(), "digest":format!("sha256:{digest}"),
            "browser_download_url":format!("{base}/releases/download/{tag}/{name}")})
    }

    fn release_name(&self) -> String {
        if self.module.host_api == 3 {
            api3_asset(
                &self.module.id,
                std::env::consts::OS,
                std::env::consts::ARCH,
            )
        } else {
            self.module.asset_name()
        }
    }
}

fn compatibility(tag: &str, assets: &[Asset]) -> Option<Vec<u8>> {
    let assets: Vec<_> = assets
        .iter()
        .filter(|asset| asset.module.host_api == 3)
        .map(|asset| {
            let module = &asset.module;
            let mut capabilities: BTreeMap<_, _> =
                emp_modules::handshake::required_capabilities(&module.id)
                    .iter()
                    .copied()
                    .collect();
            if matches!(asset.fault, Fault::MissingCapability) {
                capabilities.remove("lifecycle");
            }
            json!({"id":module.id,"module_version":module.version,
            "host_api":{"major":3,"min_minor":asset.min_minor()},
            "capabilities":capabilities,"os":std::env::consts::OS,"arch":std::env::consts::ARCH,
            "name":asset.release_name(),"size":asset.bytes().len(),
            "sha256":asset.digest()})
        })
        .collect();
    (!assets.is_empty()).then(|| {
        serde_json::to_vec(&json!({
            "schema":1,"release_tag":tag,"assets":assets
        }))
        .unwrap()
    })
}

struct Releases {
    entries: BTreeMap<String, Vec<Asset>>,
    downloads: Vec<String>,
    core: Option<CoreRelease>,
    holds: BTreeMap<String, mpsc::Sender<HeldResponse>>,
}

struct CoreRelease {
    tag: String,
    name: String,
    metadata: Value,
    manifest: Vec<u8>,
    package: Vec<u8>,
}

#[allow(
    dead_code,
    reason = "Integration test targets use different subsets of held responses"
)]
pub struct HeldResponse {
    stream: DeadlineIo<TcpStream>,
    remaining: Vec<u8>,
}

#[allow(
    dead_code,
    reason = "Integration test targets use different subsets of held responses"
)]
impl HeldResponse {
    pub fn await_migration(arrival: mpsc::Receiver<Self>) -> Self {
        arrival
            .recv_timeout(io_timeout().duration())
            .expect("background migration requested the release list")
    }

    pub fn resume(mut self) {
        self.stream.write_all(&self.remaining).unwrap();
    }

    pub fn disconnected(&mut self, deadline: &Deadline) -> io::Result<bool> {
        self.stream.set_deadline(deadline);
        self.stream.read(&mut [0]).map(|count| count == 0)
    }
}

pub struct ModuleRelease {
    port: u16,
    state: Arc<Mutex<Releases>>,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl ModuleRelease {
    pub fn start(modules: &[BuiltModule]) -> Self {
        Self::start_intercept(modules, |_| None)
    }

    pub fn start_intercept(
        modules: &[BuiltModule],
        mut intercept: impl FnMut(&str) -> Option<u16> + Send + 'static,
    ) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind module release");
        let port = listener.local_addr().expect("release address").port();
        let core_tag = format!("v{}", env!("CARGO_PKG_VERSION"));
        let mut entries = BTreeMap::<_, Vec<_>>::from([(core_tag.clone(), Vec::new())]);
        for module in modules {
            let tag = if module.host_api == 3 {
                module.tag()
            } else {
                core_tag.clone()
            };
            entries.entry(tag).or_default().push(Asset {
                module: module.clone(),
                fault: Fault::None,
            });
        }
        let state = Arc::new(Mutex::new(Releases {
            entries,
            downloads: Vec::new(),
            core: None,
            holds: BTreeMap::new(),
        }));
        let stopping = Arc::new(AtomicBool::new(false));
        let shared = Arc::clone(&state);
        let stopped = Arc::clone(&stopping);
        let worker = thread::spawn(move || {
            for stream in listener.incoming() {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                let stream = stream.expect("accept release request");
                let deadline = Deadline::after(io_timeout());
                let mut stream = deadline.io(stream);
                let (line, _, _) = read_message(&mut stream, false).expect("read release request");
                let path = line.split_whitespace().nth(1).expect("release path");
                if let Some(status) = intercept(path) {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status} Fixture\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                let base = format!("http://127.0.0.1:{port}");
                let mut state = shared.lock().expect("release state");
                let metadata = |tag: &str, assets: &[Asset]| {
                    let mut records: Vec<_> = assets
                        .iter()
                        .map(|asset| asset.metadata(&base, tag))
                        .collect();
                    if let Some(bytes) = compatibility(tag, assets) {
                        records.push(json!({"name":MODULE_COMPAT,"size":bytes.len(),
                            "digest":format!("sha256:{:x}",Sha256::digest(&bytes)),
                            "browser_download_url":format!("{base}/releases/download/{tag}/{MODULE_COMPAT}")}));
                    }
                    json!({"tag_name":tag, "draft":false, "prerelease":tag.contains("-beta"),
                        "body":"Local real module build", "assets":records})
                };
                let core_tag = format!("v{}", env!("CARGO_PKG_VERSION"));
                let mut next_page = false;
                let body = if path.split('?').next() == Some("/releases") {
                    let second = path
                        .split('?')
                        .nth(1)
                        .is_some_and(|query| query.split('&').any(|pair| pair == "page=2"));
                    next_page = !second && state.entries.len() > 1;
                    Some(
                        serde_json::to_vec(
                            &state
                                .entries
                                .iter()
                                .filter(|(tag, _)| (tag.as_str() == core_tag) != second)
                                .map(|(tag, assets)| metadata(tag, assets))
                                .chain(
                                    state
                                        .core
                                        .iter()
                                        .filter(|_| !second)
                                        .map(|core| core.metadata.clone()),
                                )
                                .collect::<Vec<_>>(),
                        )
                        .expect("release list"),
                    )
                } else if let Some(tag) = path.strip_prefix("/releases/tags/") {
                    if let Some(core) = state.core.as_ref().filter(|core| core.tag == tag) {
                        Some(core.metadata.to_string().into_bytes())
                    } else {
                        state.entries.get(tag).map(|assets| {
                            serde_json::to_vec(&metadata(tag, assets)).expect("release metadata")
                        })
                    }
                } else if let Some(download) = path.strip_prefix("/releases/download/") {
                    download.split_once('/').and_then(|(tag, name)| {
                        if let Some(core) = state.core.as_ref().filter(|core| core.tag == tag) {
                            return match name {
                                MODULE_COMPAT => Some(core.manifest.clone()),
                                _ if name == core.name => Some(core.package.clone()),
                                _ => None,
                            };
                        }
                        if name == MODULE_COMPAT {
                            return compatibility(tag, state.entries.get(tag)?);
                        }
                        state.downloads.push(download.into());
                        state
                            .entries
                            .get(tag)?
                            .iter()
                            .find(|asset| asset.release_name() == name)
                            .map(|asset| asset.bytes().to_vec())
                    })
                } else {
                    None
                };
                let hold = state.holds.remove(path);
                drop(state);
                let (status, body) = body.map_or((404, Vec::new()), |body| (200, body));
                let link = if next_page {
                    format!("Link: <{base}/releases?per_page=100&page=2>; rel=\"next\"\r\n")
                } else {
                    String::new()
                };
                let head = format!(
                    "HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\n{link}Connection: close\r\n\r\n",
                    body.len()
                );
                if stream.write_all(head.as_bytes()).is_err() {
                    continue;
                }
                if let Some(hold) = hold {
                    let split = body.len() / 2;
                    stream.write_all(&body[..split]).unwrap();
                    let _ = hold.send(HeldResponse {
                        stream,
                        remaining: body[split..].to_vec(),
                    });
                } else {
                    let _ = stream.write_all(&body);
                }
            }
        });
        Self {
            port,
            state,
            stopping,
            worker: Some(worker),
        }
    }

    #[allow(
        dead_code,
        reason = "Only the update_process target publishes Core packages"
    )]
    pub fn publish_core(&self, version: &str, package: Vec<u8>) -> String {
        let tag = format!("v{version}");
        let arch = if cfg!(target_arch = "aarch64") {
            "arm64"
        } else {
            std::env::consts::ARCH
        };
        let name = format!("EMP-linux-{arch}.tar.gz");
        let path = format!("/releases/download/{tag}/{name}");
        let manifest = json!({
            "schema":1, "release_tag":tag, "assets":[],
            "core_host_apis":[{"major":2,"minor":0},{"major":3,"minor":0}]
        })
        .to_string()
        .into_bytes();
        let asset = |name: &str, bytes: &[u8]| {
            json!({"name":name,"size":bytes.len(),"digest":format!("sha256:{:x}",Sha256::digest(bytes)),
                "browser_download_url":format!("http://127.0.0.1:{}/releases/download/{tag}/{name}",self.port)})
        };
        let metadata = json!({"tag_name":tag,"draft":false,"prerelease":false,
            "assets":[asset(&name, &package), asset(MODULE_COMPAT, &manifest)]});
        self.state.lock().unwrap().core = Some(CoreRelease {
            tag,
            name,
            metadata,
            manifest,
            package,
        });
        path
    }

    pub fn hold_release_list(&self) -> mpsc::Receiver<HeldResponse> {
        self.hold_response("/releases?per_page=100".into())
    }

    pub fn hold_response(&self, path: String) -> mpsc::Receiver<HeldResponse> {
        let (sender, receiver) = mpsc::channel();
        assert!(
            self.state
                .lock()
                .unwrap()
                .holds
                .insert(path, sender)
                .is_none()
        );
        receiver
    }

    #[allow(
        dead_code,
        reason = "Integration test targets use different subsets of held responses"
    )]
    pub fn hold_module_download(&self, module: &BuiltModule) -> mpsc::Receiver<HeldResponse> {
        self.hold_response(format!(
            "/releases/download/{}/{}",
            module.tag(),
            api3_asset(&module.id, std::env::consts::OS, std::env::consts::ARCH)
        ))
    }

    pub fn publish(&self, module: &BuiltModule, fault: Fault) {
        self.state.lock().expect("release state").entries.insert(
            module.tag(),
            vec![Asset {
                module: module.clone(),
                fault,
            }],
        );
    }

    pub fn downloads(&self) -> usize {
        self.state.lock().expect("release state").downloads.len()
    }

    pub fn start_emp(&self, workspace: &Workspace) -> ModuleEmp {
        if !cfg!(debug_assertions) {
            panic!(
                "module E2E requires debug EMP: EMP_UPDATE_TEST_* is unavailable in release builds; run cargo test without --release"
            );
        }
        let mut command = workspace.command();
        self.configure_command(&mut command);
        command.args(workspace.serve_arguments());
        ModuleEmp::spawn(workspace, command)
    }

    pub fn configure_command(&self, command: &mut Command) {
        let base = format!("http://127.0.0.1:{}", self.port);
        command.env("EMP_UPDATE_TEST_REPOSITORY_URL", &base).env(
            "EMP_UPDATE_TEST_API_URL",
            format!("{base}/releases?per_page=100"),
        );
    }

    pub fn finish(mut self) -> thread::Result<()> {
        self.shutdown()
    }

    fn shutdown(&mut self) -> thread::Result<()> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        self.stopping.store(true, Ordering::Release);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        worker.join()
    }
}

impl Drop for ModuleRelease {
    fn drop(&mut self) {
        if self.shutdown().is_err() {
            let _ = writeln!(io::stderr(), "module release server worker panicked");
        }
    }
}

pub struct ModuleEmp {
    emp: Option<Emp>,
    binary: PathBuf,
    root: PathBuf,
    observed: Mutex<BTreeSet<i32>>,
    cleanup_budget: TestBudget,
}

impl Deref for ModuleEmp {
    type Target = Emp;

    fn deref(&self) -> &Emp {
        self.emp.as_ref().expect("running EMP")
    }
}

fn processes(deadline: Deadline) -> io::Result<Vec<(i32, String)>> {
    let mut command = Command::new("ps");
    command.args(["-A", "-ww", "-o", "pid=", "-o", "args="]);
    let output = OwnedChild::output(command, deadline)
        .map_err(|error| io::Error::new(error.kind(), error.to_string()))?;
    if !output.status.success() {
        return Err(io::Error::other(format!("ps failed: {}", output.status)));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| {
            let (pid, args) = line
                .trim()
                .split_once(char::is_whitespace)
                .ok_or(io::ErrorKind::InvalidData)?;
            let pid = pid.parse().map_err(|_| io::ErrorKind::InvalidData)?;
            Ok((pid, args.trim().to_owned()))
        })
        .collect()
}

impl ModuleEmp {
    pub fn spawn(workspace: &Workspace, command: Command) -> Self {
        Self::spawn_with(workspace, command, || ()).0
    }

    pub fn spawn_with<T>(
        workspace: &Workspace,
        command: Command,
        on_spawn: impl FnOnce() -> T,
    ) -> (Self, T) {
        let binary = PathBuf::from(command.get_program());
        let cleanup_budget = io_timeout();
        let (emp, observation) = Emp::spawn_with(command, on_spawn);
        let deadline = Deadline::after(io_timeout());
        let digest = Sha256::digest(std::fs::read(&binary).expect("EMP binary"));
        let digest = deadline
            .accept(digest, "hash EMP binary")
            .expect("hash EMP binary");
        eprintln!("Core PID={} sha256={digest:x}", emp.pid());
        let module_emp = Self {
            emp: Some(emp),
            binary,
            root: workspace.root.join("state/modules"),
            observed: Mutex::new(BTreeSet::new()),
            cleanup_budget,
        };
        (module_emp, observation)
    }

    pub fn status(&self, id: &str) -> Value {
        let response = self.get("/api/modules");
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()["modules"]
            .as_array()
            .expect("module status")
            .iter()
            .find(|row| row["id"] == id)
            .expect("module status row")
            .clone()
    }

    pub fn change(&self, id: &str, action: &str) {
        let response = self.post("/api/modules", &json!({"id":id,"action":action}));
        assert_eq!(response.status, 200, "{id}/{action}: {}", response.text());
    }

    pub fn active(&self, module: &BuiltModule) -> i32 {
        self.active_reporting(module, None)
    }

    pub fn active_reporting(&self, module: &BuiltModule, error: Option<&str>) -> i32 {
        let workers = self.active_processes_reporting(module, error);
        assert_eq!(workers.len(), 1, "expected one real {} worker", module.id);
        workers[0]
    }

    pub fn active_processes(&self, module: &BuiltModule) -> Vec<i32> {
        self.active_processes_reporting(module, None)
    }

    fn active_processes_reporting(&self, module: &BuiltModule, error: Option<&str>) -> Vec<i32> {
        let row = self.status(&module.id);
        assert_eq!(row["enabled"], true, "{row}");
        assert_eq!(row["active"], true, "{row}");
        assert_eq!(row["installed_version"], module.version, "{row}");
        assert_eq!(row["active_version"], module.version, "{row}");
        assert_eq!(row["active_revision"], module.digest, "{row}");
        assert_eq!(row["restart_required"], false, "{row}");
        assert_eq!(row["error"].as_str(), error, "{row}");
        let binary = module.installed_path(&self.root);
        let snapshot =
            processes(Deadline::after(io_timeout())).expect("enumerate module processes");
        self.assert_core_in(&snapshot);
        let executable = binary.to_string_lossy();
        let workers: Vec<_> = snapshot
            .into_iter()
            .filter(|(_, args)| args.as_str() == executable.as_ref())
            .collect();
        assert!(!workers.is_empty(), "missing real {} worker", module.id);
        workers
            .into_iter()
            .map(|(pid, _)| {
                self.observed.lock().expect("observed workers").insert(pid);
                eprintln!(
                    "Core PID={} module={} PID={pid} version={} sha256={}",
                    self.pid(),
                    module.id,
                    module.version,
                    module.digest
                );
                pid
            })
            .collect()
    }

    pub fn assert_not_running(&self, module: &BuiltModule) {
        let binary = module.installed_path(&self.root);
        let executable = binary.to_string_lossy();
        let snapshot =
            processes(Deadline::after(io_timeout())).expect("enumerate module processes");
        self.assert_core_in(&snapshot);
        assert!(
            !snapshot
                .iter()
                .any(|(_, args)| args.as_str() == executable.as_ref()),
            "unexpected module process for {}",
            binary.display()
        );
    }

    fn assert_core_in(&self, snapshot: &[(i32, String)]) {
        let core = self.binary.to_string_lossy();
        assert!(
            snapshot
                .iter()
                .any(|(pid, args)| *pid == self.pid() && args.starts_with(core.as_ref())),
            "original Core process exited"
        );
    }

    pub fn assert_gone(&self, pid: i32) {
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        eventually(&deadline, "module PID was not reaped", || {
            let snapshot = processes(deadline).expect("enumerate module processes");
            (!snapshot.iter().any(|(found, _)| *found == pid)).then_some(())
        });
    }

    pub fn stop(mut self) {
        self.emp.take().expect("running EMP").stop();
        let directory = self.root.to_string_lossy();
        let deadline = Deadline::after(test_timeout(Duration::from_secs(5)));
        eventually(&deadline, "orphan module processes", || {
            let observed = self.observed.lock().expect("observed workers");
            let remaining = processes(deadline)
                .expect("enumerate module processes")
                .into_iter()
                .any(|(pid, args)| observed.contains(&pid) || args.starts_with(directory.as_ref()));
            (!remaining).then_some(())
        });
    }
}

pub fn eventually<T>(deadline: &Deadline, what: &str, probe: impl FnMut() -> Option<T>) -> T {
    let value = poll_until(deadline, what, probe);
    deadline
        .accept(value, what)
        .unwrap_or_else(|error| panic!("{error}"))
}

pub fn poll_until<T>(deadline: &Deadline, what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
    loop {
        deadline
            .accept((), what)
            .unwrap_or_else(|error| panic!("{error}"));
        if let Some(value) = probe() {
            return value;
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "被观察的进程表和管理接口没有变更通知，只能固定间隔轮询"
        )]
        thread::sleep(deadline.remaining().min(Duration::from_millis(20)));
    }
}

impl Drop for ModuleEmp {
    fn drop(&mut self) {
        drop(self.emp.take());
        let directory = self.root.to_string_lossy();
        let snapshot = match processes(Deadline::after(self.cleanup_budget)) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let _ = writeln!(io::stderr(), "module process cleanup: {error}");
                return;
            }
        };
        for (pid, args) in snapshot {
            if args.starts_with(directory.as_ref()) {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
}
