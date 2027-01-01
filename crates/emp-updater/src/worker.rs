//! Detached replacement worker. Failed startup restores the exact previous installation.
use super::{Result, UpdateError, created, spawn};
use emp_domain::FixedWait;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const MACOS_BUNDLE_BINARY: &str = "Contents/MacOS/EMP";
pub const MACOS_LEGACY_BINARY: &str = "Contents/Resources/EMP";
pub const UPDATE_READY_WAIT: FixedWait = FixedWait::new(Duration::from_secs(60));
const STARTUP_POLL: Duration = Duration::from_millis(200);
pub(super) const MAX_PLAN_BYTES: usize = 1024 * 1024;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ModulePreparation {
    pub required: Vec<PreparedModule>,
    pub pending_restore: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PreparedModule {
    pub id: String,
    pub host_api: u16,
    pub version: String,
    pub digest: String,
}

#[derive(Deserialize, Serialize)]
pub struct ProcessIdentity {
    pub pid: u32,
    pub created: f64,
}
#[derive(Deserialize, Serialize)]
pub struct Plan {
    pub target: PathBuf,
    pub candidate: PathBuf,
    pub relative_binary: String,
    pub parents: Vec<ProcessIdentity>,
    pub args: Vec<String>,
    pub version: String,
    pub nonce: String,
    #[serde(default)]
    pub modules_prepared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module_preparation: Option<ModulePreparation>,
}
fn restart_console_visible(args: &[String]) -> bool {
    let desktop = args.first().is_some_and(|command| command == "serve")
        && args.last().is_some_and(|option| option == "--open-browser")
        && !args.iter().any(|option| option == "--shared");
    !desktop
}
fn load(path: &Path) -> Result<Plan> {
    if path.is_symlink() || fs::metadata(path)?.len() > MAX_PLAN_BYTES as u64 {
        return Err(UpdateError("invalid_update_plan"));
    }
    serde_json::from_slice(&fs::read(path)?).map_err(|_| UpdateError("invalid_update_plan"))
}

pub fn module_preparations(executable: &Path, modules: &Path) -> Vec<ModulePreparation> {
    let Ok((target, _)) = installation_target(executable) else {
        return Vec::new();
    };
    let Ok(jobs) = fs::read_dir(target.parent().unwrap_or(&target)) else {
        return Vec::new();
    };
    jobs.flatten()
        .filter_map(|entry| {
            if !entry
                .file_name()
                .to_string_lossy()
                .starts_with(".emp-update-")
                || !entry.file_type().ok()?.is_dir()
            {
                return None;
            }
            let job = entry.path();
            let status =
                emp_files::read_file_limited(&job.join("worker-status.json"), 4096).ok()?;
            let status: serde_json::Value = serde_json::from_slice(&status).ok()?;
            if !matches!(
                status["phase"].as_str(),
                Some(
                    "waiting_for_exit"
                        | "replacing"
                        | "starting"
                        | "waiting_for_startup"
                        | "complete"
                )
            ) || (created(status["pid"].as_u64()?.try_into().ok()?).is_none()
                && !job.join("success").is_file())
            {
                return None;
            }
            let plan = load(&job.join("plan.json")).ok()?;
            let config = plan.args.windows(2).find(|pair| pair[0] == "--config")?;
            let root = Path::new(&config[1]).parent()?.join("state/modules");
            if plan.target != target || root.canonicalize().ok()? != modules.canonicalize().ok()? {
                return None;
            }
            plan.module_preparation
        })
        .collect()
}
pub fn installation_target(executable: &Path) -> Result<(PathBuf, String)> {
    if executable.is_symlink() {
        return Err(UpdateError("unsupported_installation"));
    }
    let executable = std::path::absolute(executable)?;
    #[cfg(target_os = "macos")]
    {
        let app = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .ok_or(UpdateError("unsupported_installation"))?;
        if app.extension().is_none_or(|extension| extension != "app") {
            return Err(UpdateError("unsupported_installation"));
        }
        match executable.strip_prefix(app).ok().and_then(Path::to_str) {
            Some(relative @ (MACOS_BUNDLE_BINARY | MACOS_LEGACY_BINARY)) => {
                Ok((app.to_owned(), relative.to_owned()))
            }
            _ => Err(UpdateError("unsupported_installation")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok((executable, String::new()))
    }
}
fn write(path: &Path, value: &serde_json::Value) -> Result<()> {
    emp_files::atomic_write_private_state(
        path,
        &serde_json::to_vec(value).map_err(|_| UpdateError("invalid_update_plan"))?,
    )
    .map_err(|_| UpdateError("update_failed"))
}
fn phase(job: &Path, name: &str) {
    let _ = write(
        &job.join("worker-status.json"),
        &json!({"phase":name,"pid":std::process::id(),"timestamp":super::manager::diagnostics::timestamp()}),
    );
}
fn touch(path: &Path) -> Result<()> {
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    Ok(())
}
pub fn run(plan_path: &Path) -> Result<u8> {
    let plan_path = plan_path.canonicalize()?;
    let job = plan_path
        .parent()
        .ok_or(UpdateError("invalid_update_plan"))?;
    let plan = load(&plan_path)?;
    let target_parent = plan
        .target
        .parent()
        .and_then(|path| path.canonicalize().ok());
    let candidate_parent = plan
        .candidate
        .parent()
        .and_then(|path| path.canonicalize().ok());
    if !job
        .file_name()
        .is_some_and(|name| name.to_string_lossy().starts_with(".emp-update-"))
        || target_parent.as_deref() != job.parent()
        || candidate_parent.as_deref() != Some(job)
        || plan.target.is_symlink()
        || plan.candidate.is_symlink()
        || !matches!(
            plan.relative_binary.as_str(),
            "" | MACOS_BUNDLE_BINARY | MACOS_LEGACY_BINARY
        )
    {
        return Err(UpdateError("invalid_update_plan"));
    }
    phase(job, "waiting_for_exit");
    #[cfg(debug_assertions)]
    if std::env::var_os("EMP_UPDATE_TEST_WORKER_FAIL_READY").is_some() {
        return Err(UpdateError("worker_failed"));
    }
    touch(&job.join("worker-ready"))?;
    let deadline = Instant::now() + Duration::from_secs(90);
    while plan
        .parents
        .iter()
        .any(|parent| created(parent.pid) == Some(parent.created))
    {
        if Instant::now() > deadline {
            return Err(UpdateError("shutdown_timeout"));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "旧进程的存活状态没有通知接口，以固定间隔轮询"
        )]
        std::thread::sleep(Duration::from_millis(200));
    }
    let backup = job.join("previous");
    let binary = if plan.relative_binary.is_empty() {
        plan.target.clone()
    } else {
        plan.target.join(&plan.relative_binary)
    };
    let show_console = restart_console_visible(&plan.args);
    let mut child = None;
    let mut exit_code = None;
    let install = (|| -> Result<()> {
        phase(job, "replacing");
        fs::rename(&plan.target, &backup)?;
        fs::rename(&plan.candidate, &plan.target)?;
        phase(job, "starting");
        child = Some(spawn(
            &binary,
            &plan.args,
            &[(
                "EMP_UPDATE_READY",
                job.join("ready.json").to_string_lossy().into_owned(),
            )],
            show_console,
        )?);
        phase(job, "waiting_for_startup");
        let deadline = Instant::now() + UPDATE_READY_WAIT.get();
        while Instant::now() < deadline {
            if let Ok(raw) = fs::read(job.join("ready.json"))
                && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&raw)
                && value == json!({"version":plan.version,"nonce":plan.nonce})
            {
                phase(job, "complete");
                touch(&job.join("success"))?;
                return Ok(());
            }
            if let Some(status) = child.as_mut().unwrap().child.try_wait()? {
                exit_code = status.code();
                break;
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "候选服务就绪和退出以固定间隔轮询，保留既有启动超时"
            )]
            std::thread::sleep(STARTUP_POLL);
        }
        Err(UpdateError("startup_failed"))
    })();
    if install.is_ok() {
        return Ok(0);
    }
    if let Err(error) = &install {
        let stage = emp_files::read_file_limited(&job.join("worker-status.json"), 4096)
            .ok()
            .and_then(|raw| serde_json::from_slice::<serde_json::Value>(&raw).ok())
            .and_then(|value| {
                value
                    .get("phase")
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            })
            .filter(|value| {
                matches!(
                    value.as_str(),
                    "replacing" | "starting" | "waiting_for_startup"
                )
            })
            .unwrap_or_else(|| "worker".into());
        let receipt = super::manager::UpdateDiagnostic {
            stage,
            error: error.0.into(),
            timestamp: super::manager::diagnostics::timestamp(),
            current_version: env!("CARGO_PKG_VERSION").into(),
            target_version: Some(plan.version.clone()),
            exit_code,
            ..super::manager::UpdateDiagnostic::default()
        };
        let path = super::manager::diagnostics::path_for(&plan.args);
        super::manager::diagnostics::save(path.as_deref(), &receipt);
    }
    phase(job, "restoring");
    if let Some(child) = &mut child {
        child.stop();
    }
    let restore = (|| -> Result<()> {
        if backup.exists() {
            if plan.target.exists() {
                fs::rename(&plan.target, job.join("failed"))?;
            }
            fs::rename(&backup, &plan.target)?;
        }
        phase(job, "restarting_previous");
        spawn(
            &binary,
            &plan.args,
            &[("EMP_UPDATE_RESULT", "rolled_back".into())],
            show_console,
        )?;
        phase(job, "rolled_back");
        touch(&job.join("rolled-back"))?;
        Ok(())
    })();
    if restore.is_err() {
        phase(job, "recovery_required");
        touch(&job.join("recovery-required"))?;
    }
    Ok(1)
}
pub struct StartupPlan {
    job: PathBuf,
    pub plan: Plan,
}

impl StartupPlan {
    pub fn open(version: &str, marker: &Path) -> Result<Self> {
        let (job, plan) = startup_plan(version, marker, &std::env::current_exe()?)?;
        Ok(Self { job, plan })
    }

    fn write_ready(&self) -> Result<()> {
        write(
            &self.job.join("ready.json"),
            &json!({"version":self.plan.version,"nonce":self.plan.nonce}),
        )
    }

    pub fn confirm(&self) -> Result<bool> {
        self.write_ready()?;
        let deadline = Instant::now() + UPDATE_READY_WAIT.get();
        let success = self.job.join("success");
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let confirmed = success.is_file();
            if remaining.is_zero() || confirmed {
                return Ok(confirmed);
            }
            #[expect(
                clippy::disallowed_methods,
                reason = "按更新进程检查就绪文件的间隔读取成功回执"
            )]
            std::thread::sleep(remaining.min(STARTUP_POLL));
        }
    }

    pub fn cleanup(self) {
        let _ = std::thread::Builder::new()
            .name("emp-update-cleanup".into())
            .spawn(move || {
                for _ in 0..30 {
                    if fs::remove_dir_all(&self.job).is_ok() {
                        break;
                    }
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "保留更新任务目录的两秒清理重试间隔"
                    )]
                    std::thread::sleep(Duration::from_secs(2));
                }
            });
    }
}

fn startup_plan(version: &str, ready: &Path, executable: &Path) -> Result<(PathBuf, Plan)> {
    let job = ready
        .parent()
        .ok_or(UpdateError("invalid_update_plan"))?
        .canonicalize()?;
    let plan = load(&job.join("plan.json"))?;
    let (target, _) = installation_target(executable)?;
    let target_parent = target
        .parent()
        .ok_or(UpdateError("invalid_update_plan"))?
        .canonicalize()?;
    if version != plan.version
        || ready.file_name().is_none_or(|name| name != "ready.json")
        || plan.target.canonicalize()? != target.canonicalize()?
        || job.parent() != Some(target_parent.as_path())
        || !job
            .file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with(".emp-update-"))
    {
        return Err(UpdateError("invalid_update_plan"));
    }
    Ok((job, plan))
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::{StartupPlan, startup_plan};

    #[test]
    fn ready_marker_accepts_canonical_windows_job_and_installation_paths() {
        let root = emp_test_support::fixture_dir().unwrap();
        let target = root.path().join("EMP.exe");
        std::fs::write(&target, b"candidate").unwrap();
        let job = root.path().join(".emp-update-ready-test");
        std::fs::create_dir(&job).unwrap();
        let marker = job.join("ready.json");
        let plan = serde_json::json!({
            "target": target,
            "candidate": job.join("candidate.exe"),
            "relative_binary": "",
            "parents": [],
            "args": [],
            "version": "0.12.0",
            "nonce": "test-nonce",
        });
        std::fs::write(job.join("plan.json"), serde_json::to_vec(&plan).unwrap()).unwrap();

        let (job, plan) = startup_plan("0.12.0", &marker, &target).unwrap();
        StartupPlan { job, plan }.write_ready().unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&std::fs::read(marker).unwrap()).unwrap(),
            serde_json::json!({"version":"0.12.0","nonce":"test-nonce"})
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_installation(root: &Path) -> (PathBuf, PathBuf, String) {
        let executable = if cfg!(target_os = "macos") {
            root.join("EMP.app").join(MACOS_BUNDLE_BINARY)
        } else {
            root.join(format!("EMP{}", std::env::consts::EXE_SUFFIX))
        };
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        fs::write(&executable, b"EMP").unwrap();
        let (target, relative) = installation_target(&executable).unwrap();
        (executable, target, relative)
    }

    #[derive(Deserialize)]
    struct V0143Plan {
        target: PathBuf,
        candidate: PathBuf,
        relative_binary: String,
        parents: Vec<ProcessIdentity>,
        args: Vec<String>,
        version: String,
        nonce: String,
    }

    #[test]
    fn update_restarts_only_request_a_console_for_foreground_commands() {
        let base = [
            "serve",
            "--config",
            "config.json",
            "--host",
            "127.0.0.1",
            "--port",
            "4200",
        ];
        for (options, expected) in [
            (&[][..], true),
            (&["--open-browser"][..], false),
            (&["--shared"][..], true),
            (&["--shared", "--open-browser"][..], true),
        ] {
            let args = base
                .into_iter()
                .chain(options.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(restart_console_visible(&args), expected, "{options:?}");
        }
    }

    #[test]
    fn new_preparation_is_optional_for_both_worker_generations() {
        let root = emp_test_support::fixture_dir().unwrap();
        let (executable, target, relative) = test_installation(root.path());
        let job = root.path().join(".emp-update-compat");
        fs::create_dir(&job).unwrap();
        let plan_path = job.join("plan.json");
        let marker = job.join("ready.json");
        let candidate = job.join("candidate");
        let legacy_plan = json!({
            "target":target, "candidate":candidate, "relative_binary":relative,
            "parents":[{"pid":42,"created":1.5}], "args":["serve"], "version":"1.0.0", "nonce":"n",
        });
        fs::write(&plan_path, serde_json::to_vec(&legacy_plan).unwrap()).unwrap();
        let mut plan = load(&plan_path).unwrap();
        assert!(!plan.modules_prepared);
        assert!(plan.module_preparation.is_none());
        assert!(
            !startup_plan("1.0.0", &marker, &executable)
                .unwrap()
                .1
                .modules_prepared
        );

        plan.modules_prepared = true;
        plan.module_preparation = Some(ModulePreparation {
            required: vec![PreparedModule {
                id: "gateway".into(),
                host_api: 3,
                version: "3.1.0".into(),
                digest: "a".repeat(64),
            }],
            pending_restore: vec!["decision".into()],
        });
        let bytes = serde_json::to_vec(&plan).unwrap();
        fs::write(&plan_path, &bytes).unwrap();
        let legacy: V0143Plan = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(legacy.target, target);
        assert_eq!(legacy.candidate, candidate);
        assert_eq!(legacy.relative_binary, relative);
        assert_eq!(legacy.parents[0].pid, 42);
        assert_eq!(legacy.parents[0].created, 1.5);
        assert_eq!(legacy.args, ["serve"]);
        assert_eq!(legacy.version, "1.0.0");
        assert_eq!(legacy.nonce, "n");
        let new = load(&plan_path).unwrap();
        assert!(new.modules_prepared);
        let prepared = new.module_preparation.unwrap();
        assert_eq!(prepared.required[0].id, "gateway");
        assert_eq!(prepared.required[0].host_api, 3);
        assert_eq!(prepared.required[0].version, "3.1.0");
        assert_eq!(prepared.required[0].digest, "a".repeat(64));
        assert_eq!(prepared.pending_restore, ["decision"]);
    }

    #[test]
    fn worker_rollback_releases_the_job_candidates() {
        let root = emp_test_support::fixture_dir().unwrap();
        let (executable, target, relative) = test_installation(root.path());
        let job = root.path().join(".emp-update-rollback");
        let modules = root.path().join("state/modules");
        fs::create_dir(&job).unwrap();
        fs::create_dir_all(&modules).unwrap();
        write(&job.join("plan.json"), &json!({
            "target":target, "candidate":job.join("candidate"), "relative_binary":relative,
            "parents":[], "args":["--config",root.path().join("config.json")], "version":"1.0.0", "nonce":"n",
            "module_preparation":{"required":[{"id":"gateway","host_api":3,"version":"3.1.0","digest":"a".repeat(64)}],"pending_restore":[]}
        })).unwrap();

        phase(&job, "waiting_for_startup");
        let pending = module_preparations(&executable, &modules);
        assert_eq!(pending[0].required[0].digest, "a".repeat(64));
        phase(&job, "restarting_previous");
        assert!(module_preparations(&executable, &modules).is_empty());
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn stale_birth_time_for_a_live_pid_does_not_block_replacement() {
        use emp_test_support::write_executable;

        let root = emp_test_support::fixture_dir().unwrap();
        let target = root.path().join("EMP");
        std::fs::write(&target, b"old executable").unwrap();
        let job = root.path().join(".emp-update-pid-reuse-test");
        std::fs::create_dir(&job).unwrap();
        let candidate = job.join("candidate");
        write_executable(
            &candidate,
            "#!/bin/sh\nprintf '{\"version\":\"0.12.0\",\"nonce\":\"test-nonce\"}\\n' > \"$EMP_UPDATE_READY\"\n",
        );
        let candidate_bytes = std::fs::read(&candidate).unwrap();
        let actual_birth = created(std::process::id()).expect("test process birth time");
        let plan = serde_json::json!({
            "target": target,
            "candidate": candidate,
            "relative_binary": "",
            "parents": [{"pid": std::process::id(), "created": actual_birth + 3600.0}],
            "args": [],
            "version": "0.12.0",
            "nonce": "test-nonce",
        });
        let plan_path = job.join("plan.json");
        std::fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();

        assert_eq!(run(&plan_path).unwrap(), 0);
        assert_eq!(std::fs::read(&target).unwrap(), candidate_bytes);
        assert!(job.join("success").is_file());
    }
}
