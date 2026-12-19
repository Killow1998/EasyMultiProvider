//! Smoke tests for a freshly built package in `artifacts/`: the in-app update
//! worker replaces or restores a synthetic installation, and on Linux the
//! archive installer sets up a desktop user. No real Codex state is touched.
mod legacy;
mod parent;

use crate::package::{KillOnDrop, Os, Target, http, reserve_loopback_port};
use crate::{PRODUCT_NAME, Result, copy, physical, project_root, sha256_file, temporary_directory};
use emp_modules::Module;
use emp_updater::extract::extract_candidate;
use emp_updater::worker::{MACOS_BUNDLE_BINARY, MACOS_LEGACY_BINARY, installation_target};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

pub fn run(args: &[String]) -> Result {
    let legacy_core =
        match args {
            [] => None,
            [core_flag, core, sha_flag, sha]
                if core_flag == "--legacy-core" && sha_flag == "--legacy-sha256" =>
            {
                let actual = sha256_file(Path::new(core))?;
                if !actual.eq_ignore_ascii_case(sha) {
                    return Err(format!(
                        "legacy Core SHA-256 mismatch: expected {sha}, got {actual}"
                    ));
                }
                Some(Path::new(core))
            }
            _ => return Err(
                "usage: cargo xtask package-smoke [--legacy-core PACKAGE --legacy-sha256 SHA256]"
                    .into(),
            ),
        };
    let target = Target::current()?;
    let artifacts = crate::package::artifacts(&project_root());
    let package = artifacts.join(target.update_package());
    let binary = artifacts.join(format!(
        "{}{}",
        target.artifact_base(),
        target.executable_suffix()
    ));
    if !package.is_file() || !binary.is_file() {
        return Err("build the native package first: cargo xtask package".to_owned());
    }
    for fails_startup in [false, true] {
        update_scenario(target, &package, &binary, fails_startup)?;
        println!("update smoke passed (failed startup: {fails_startup})");
    }
    if target.os == Os::Linux && !is_root()? {
        native_user_install(&artifacts.join(format!("{}.tar.gz", target.artifact_base())))?;
        println!("Linux archive install smoke passed");
        launcher_preserves_arguments_config_and_update_target(target)?;
        println!("Linux launcher smoke passed");
    }
    if let Some(core) = legacy_core {
        legacy::run(target, core, &package, &binary)?;
    }
    Ok(())
}

fn is_root() -> Result<bool> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .map_err(|error| error.to_string())?;
    Ok(String::from_utf8_lossy(&output.stdout).trim() == "0")
}

fn hash_tree(root: &Path) -> Result<BTreeMap<PathBuf, String>> {
    let mut hashes = BTreeMap::new();
    let mut pending = vec![root.to_owned()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory).map_err(|error| error.to_string())? {
            let path = entry.map_err(|error| error.to_string())?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                hashes.insert(
                    path.strip_prefix(root).unwrap().to_owned(),
                    sha256_file(&path)?,
                );
            }
        }
    }
    Ok(hashes)
}

fn binary_version(binary: &Path) -> Result<String> {
    let version_output = Command::new(binary)
        .arg("--version")
        .output()
        .map_err(|error| error.to_string())?;
    let reported = String::from_utf8_lossy(&version_output.stdout);
    reported
        .trim()
        .strip_prefix("EMP ")
        .filter(|_| version_output.status.success())
        .map(str::to_owned)
        .ok_or_else(|| "packaged binary reported an unexpected version".into())
}

fn update_scenario(target: Target, package: &Path, binary: &Path, fails_startup: bool) -> Result {
    let version = binary_version(binary)?;
    let temporary = temporary_directory("emp-update-smoke-")?;
    let root = physical(temporary.path())?;
    let result = update_in(target, package, binary, fails_startup, &version, &root);
    stop_processes_under(&root);
    result
}

fn update_in(
    target: Target,
    package: &Path,
    binary: &Path,
    fails_startup: bool,
    version: &str,
    root: &Path,
) -> Result {
    let error = |error: std::io::Error| error.to_string();
    let job = root.join(".emp-update-smoke");
    fs::create_dir(&job).map_err(error)?;
    let package_name = target.update_package();
    let relative = if target.os == Os::Macos {
        MACOS_BUNDLE_BINARY
    } else {
        ""
    };
    let installed_target = root.join(match target.os {
        Os::Macos => "EMP.app",
        Os::Windows => "EMP.exe",
        Os::Linux => "EMP",
    });
    let installed = if relative.is_empty() {
        installed_target.clone()
    } else {
        installed_target.join(relative)
    };
    if relative.is_empty() {
        copy(binary, &installed)?;
    } else {
        let initial = root.join("initial-package");
        fs::create_dir(&initial).map_err(error)?;
        let initial_package = initial.join(&package_name);
        copy(package, &initial_package)?;
        let app =
            extract_candidate(&initial_package, &initial).map_err(|error| error.to_string())?;
        crate::package::verify_macos_app(&app)?;
        fs::rename(app, &installed_target).map_err(error)?;
        fs::remove_dir_all(&initial).map_err(error)?;
    }
    let bundle = if relative.is_empty() {
        BTreeMap::new()
    } else {
        hash_tree(&installed_target)?
    };
    let original = sha256_file(&installed)?;
    if !fails_startup {
        module_preflight_smoke(&installed, package, &package_name, version)?;
        println!("update smoke passed (missing required module, zero Core downloads)");
    }

    let copied_package = job.join(&package_name);
    copy(package, &copied_package)?;
    let candidate = extract_candidate(&copied_package, &job).map_err(|error| error.to_string())?;
    let candidate_binary = if relative.is_empty() {
        candidate.clone()
    } else {
        candidate.join(relative)
    };
    if fails_startup {
        fs::write(&candidate_binary, b"deliberately invalid executable").map_err(error)?;
    }
    let helper = job.join(format!("worker{}", target.executable_suffix()));
    copy(binary, &helper)?;
    let port = reserve_loopback_port()?;
    let codex_home = root.join("codex-home");
    fs::create_dir(&codex_home).map_err(error)?;
    let config = root.join("config.json");
    fs::write(
        &config,
        serde_json::json!({"host": "127.0.0.1", "port": port}).to_string(),
    )
    .map_err(error)?;
    let modules = root.join("state/modules");
    fs::create_dir_all(&modules).map_err(error)?;
    let mut installs = serde_json::Map::new();
    for module in [
        Module::Decision,
        Module::Gateway,
        Module::Aggregate,
        Module::Team,
    ] {
        let asset = package.with_file_name(emp_updater::release::api3_asset(
            module.id(),
            std::env::consts::OS,
            std::env::consts::ARCH,
        ));
        if !asset.is_file() {
            return Err(format!(
                "build the module packages first: cargo xtask package-module {} --host-api 3 --output artifacts",
                module.id()
            ));
        }
        let version = crate::release::api3_version(&project_root(), module)?;
        let digest = sha256_file(&asset)?;
        let destination = modules.join(format!(
            "{}-{digest}{}",
            module.id(),
            target.executable_suffix()
        ));
        copy(&asset, &destination)?;
        crate::make_executable(&destination)?;
        installs.insert(
            module.id().into(),
            serde_json::json!({
                "enabled": true, "versions": {},
                "by_host_api": {"3": {"artifact": {"digest":digest, "version":version}}},
            }),
        );
    }
    fs::write(
        modules.join("modules.json"),
        serde_json::to_vec(&installs).map_err(|e| e.to_string())?,
    )
    .map_err(error)?;
    let mut parent = parent::Parent::start(&installed, root, &config, port)?;
    let plan = serde_json::json!({
        "target": installed_target,
        "candidate": candidate,
        "relative_binary": relative,
        "parents": [parent.identity],
        "args": ["serve", "--config", config, "--port", port.to_string()],
        "version": version,
        "nonce": "packaged-smoke",
        "modules_prepared": true,
    });
    let plan_path = job.join("plan.json");
    fs::write(&plan_path, plan.to_string()).map_err(error)?;

    let output_path = root.join("worker-output.txt");
    let output = fs::File::create(&output_path).map_err(error)?;
    let mut command = Command::new(&helper);
    parent::environment(&mut command, root, &config);
    command
        .arg("--emp-apply-update")
        .arg(&plan_path)
        .stdout(output.try_clone().map_err(error)?)
        .stderr(output);
    let mut worker = KillOnDrop(
        command
            .spawn()
            .map_err(|error| format!("start update worker: {error}"))?,
    );
    let ready_deadline = Instant::now() + Duration::from_secs(10);
    while !job.join("worker-ready").is_file() {
        if worker.0.try_wait().map_err(error)?.is_some() || Instant::now() >= ready_deadline {
            return Err("update worker did not become ready before old EMP exits".into());
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "更新 worker 通过文件报告就绪，以固定间隔轮询"
        )]
        std::thread::sleep(Duration::from_millis(100));
    }
    parent.quit()?;
    let deadline = Instant::now() + Duration::from_secs(85);
    let status = loop {
        if let Some(status) = worker.0.try_wait().map_err(error)? {
            break status;
        }
        if Instant::now() > deadline {
            return Err("packaged update worker did not finish".to_owned());
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "子进程退出需保留取消或超时检查，按既有固定间隔轮询"
        )]
        std::thread::sleep(Duration::from_millis(200));
    };
    let expected_exit = if fails_startup { 1 } else { 0 };
    if status.code() != Some(expected_exit) {
        let phase = fs::read_to_string(job.join("worker-status.json"))
            .unwrap_or_else(|_| "missing".to_owned());
        let log = fs::read_to_string(&output_path).unwrap_or_default();
        let tail = &log[log.len().saturating_sub(2048)..];
        return Err(format!(
            "packaged update worker failed ({status}): status={phase}; output={tail}"
        ));
    }

    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        if let Ok((200, body)) = http(port, "GET", "/healthz", &[])
            && serde_json::from_slice::<serde_json::Value>(&body).ok()
                == Some(serde_json::json!({"status": "ok"}))
        {
            break;
        }
        if Instant::now() > deadline {
            return Err("replacement/rollback service did not become healthy".to_owned());
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "替换或回滚服务以固定间隔轮询健康状态"
        )]
        std::thread::sleep(Duration::from_millis(200));
    }
    let session = fs::read(root.join("state/web-session.json")).map_err(error)?;
    let session: serde_json::Value = serde_json::from_slice(&session).map_err(|e| e.to_string())?;
    let token = session["token"]
        .as_str()
        .ok_or("updated session is unavailable")?;
    loop {
        let (status, result) = http(port, "GET", "/api/modules", &[("X-EMP-Session", token)])?;
        let result: serde_json::Value =
            serde_json::from_slice(&result).map_err(|e| e.to_string())?;
        if status == 200
            && result["modules"].as_array().is_some_and(|modules| {
                let active = modules.iter().filter(|row| row["active"] == true);
                active.clone().count() == installs.len()
                    && installs.iter().all(|(id, install)| {
                        active.clone().any(|row| {
                            row["id"] == id.as_str()
                                && row["active_revision"]
                                    == install["by_host_api"]["3"]["artifact"]["digest"]
                        })
                    })
            })
        {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(format!(
                "updated EMP did not start all packaged modules: {result}"
            ));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "模组状态通过管理接口报告，沿用健康检查的轮询间隔和期限"
        )]
        std::thread::sleep(remaining.min(Duration::from_millis(200)));
    }
    if sha256_file(&installed)? != original {
        return Err("installed binary differs from the packaged binary".to_owned());
    }
    if !relative.is_empty() {
        crate::package::verify_macos_app(&installed_target)?;
        if binary_version(&installed)? != version {
            return Err("macOS app and standalone EMP versions differ".into());
        }
        if hash_tree(&installed_target)? != bundle {
            return Err("installed app bundle differs from the packaged bundle".to_owned());
        }
        for launcher in [MACOS_BUNDLE_BINARY, MACOS_LEGACY_BINARY] {
            if !is_executable(&installed_target.join(launcher)) {
                return Err(format!("{launcher} is not executable after the update"));
            }
        }
        let legacy_version = Command::new(installed_target.join(MACOS_LEGACY_BINARY))
            .arg("--version")
            .output()
            .map_err(error)?;
        if !legacy_version.status.success()
            || String::from_utf8_lossy(&legacy_version.stdout).trim() != format!("EMP {version}")
        {
            return Err("macOS legacy updater entry did not run the native EMP binary".to_owned());
        }
    }
    if fails_startup {
        if !job.join("rolled-back").is_file() {
            return Err("failed startup did not record a rollback".to_owned());
        }
    } else {
        let deadline = Instant::now() + Duration::from_secs(15);
        while job.exists() && Instant::now() < deadline {
            #[expect(
                clippy::disallowed_methods,
                reason = "更新清理通过目录消失报告完成，以固定间隔轮询"
            )]
            std::thread::sleep(Duration::from_millis(200));
        }
        if job.exists() {
            return Err("successful update staging should be cleaned".to_owned());
        }
    }
    Ok(())
}

fn module_preflight_smoke(installed: &Path, package: &Path, name: &str, version: &str) -> Result {
    use emp_updater::{
        UpdateError,
        manager::{UpdateHooks, UpdateManager},
        release::{MODULE_COMPAT, UpdateEndpoints},
    };
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::{
        io::{BufRead, BufReader, Write},
        net::{TcpListener, TcpStream},
        sync::mpsc,
    };

    enum Event {
        Updated(Value),
        FixtureFinished(Result<Option<String>>),
    }

    let error = |error: std::io::Error| error.to_string();
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(error)?;
    let address = listener.local_addr().map_err(error)?;
    let base = format!("http://{address}");
    let tag = format!("v{version}");
    let core_path = format!("/releases/download/{tag}/{name}");
    let manifest_path = format!("/releases/download/{tag}/{MODULE_COMPAT}");
    let manifest = json!({
        "schema":1, "release_tag":tag, "assets":[],
        "core_host_apis":[{"major":2,"minor":0},{"major":3,"minor":0}]
    })
    .to_string();
    let release = json!({
        "tag_name":tag, "draft":false, "prerelease":false,
        "assets":[
            {"name":name,"size":fs::metadata(package).map_err(error)?.len(),
             "digest":format!("sha256:{}", sha256_file(package)?),
             "browser_download_url":format!("{base}{core_path}")},
            {"name":MODULE_COMPAT,"size":manifest.len(),
             "digest":format!("sha256:{:x}", Sha256::digest(&manifest)),
             "browser_download_url":format!("{base}{manifest_path}")}
        ]
    })
    .to_string();
    let (events, observed) = mpsc::channel();
    let fixture_events = events.clone();
    let hooks = UpdateHooks::new(|| Ok(()), || {}, || Err(UpdateError("unexpected_handoff")))
        .with_observer(move |event, fields| {
            if event == "update_finished" && fields["outcome"] != "failed"
                || event == "update_failed"
            {
                let _ = events.send(Event::Updated(fields.clone()));
            }
        })
        .with_module_preparation(|updater, version| {
            let target = updater.core_release(version)?;
            let manifest = target.compatibility::<Value, Value>()?;
            let failure = updater
                .core_module(&target, &manifest, "decision", |_| false, |_| Ok(()))
                .err()
                .ok_or(UpdateError("unexpected_module_candidate"))?;
            Err(updater.module_preparation_error(&format!("decision: {failure}")))
        });
    #[cfg(target_os = "linux")]
    let query_directory = temporary_directory("emp-smoke-query-")?;
    #[cfg(target_os = "linux")]
    let hooks = {
        let query = query_directory.path().join("dpkg-query");
        fs::write(&query, "#!/bin/sh\nexit 1\n").map_err(error)?;
        crate::make_executable(&query)?;
        hooks.with_dpkg_query(query)
    };
    let updater = UpdateManager::with_startup_hooks(
        installed.to_owned(),
        vec![],
        "0.0.0",
        UpdateEndpoints::for_source(&base, format!("{base}/latest")),
        false,
        hooks,
    )
    .map_err(|error| error.to_string())?;
    let (stop, stopped) = mpsc::channel::<()>();
    let serve_release = move || -> Result<Option<String>> {
        let error = |error: std::io::Error| format!("release fixture: {error}");
        for expected in ["/latest", &format!("/latest/tags/{tag}"), &manifest_path] {
            let (mut stream, _) = listener.accept().map_err(error)?;
            if stopped.try_recv().is_ok() {
                return Ok(Some(expected.to_owned()));
            }
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .map_err(error)?;
            let mut request = String::new();
            let mut reader = BufReader::new(&mut stream);
            reader.read_line(&mut request).map_err(error)?;
            let path = request.split_whitespace().nth(1);
            if path != Some(expected) {
                return Err(format!(
                    "unexpected release request {path:?}, expected {expected}"
                ));
            }
            loop {
                request.clear();
                if reader.read_line(&mut request).map_err(error)? == 0 || request == "\r\n" {
                    break;
                }
            }
            let body = if expected == manifest_path {
                &manifest
            } else {
                &release
            };
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .map_err(error)?;
        }
        Ok(None)
    };
    let worker = std::thread::spawn(move || {
        let outcome = std::panic::catch_unwind(serve_release)
            .unwrap_or_else(|_| Err("release fixture panicked".into()));
        let _ = fixture_events.send(Event::FixtureFinished(outcome));
    });
    let mut fixture_finished = false;
    let result = (|| -> Result {
        let mut observe = |operation| loop {
            match observed
                .recv()
                .map_err(|error| format!("wait for updater {operation}: {error}"))?
            {
                Event::Updated(fields) => return Ok::<_, String>(fields),
                Event::FixtureFinished(outcome) => {
                    fixture_finished = true;
                    outcome?;
                }
            }
        };
        updater.start("check").map_err(|error| error.to_string())?;
        let check = observe("check")?;
        if check["outcome"] != "completed" || updater.snapshot().state != "available" {
            return Err(format!("fixture Core update was not available: {check}"));
        }
        updater
            .start("install")
            .map_err(|error| error.to_string())?;
        let failure = observe("install")?;
        if failure["error"] != "module_update_failed"
            || failure["reason"] != "decision: package_missing"
        {
            return Err(format!(
                "missing module did not stop Core download: {failure}"
            ));
        }
        Ok(())
    })();
    if !fixture_finished && stop.send(()).is_ok() {
        let _ = TcpStream::connect(address);
    }
    worker.join().map_err(|_| "release fixture panicked")?;
    if !fixture_finished {
        for event in observed.try_iter() {
            if let Event::FixtureFinished(outcome) = event
                && let Some(expected) = outcome?
            {
                result?;
                return Err(format!("release fixture did not receive {expected}"));
            }
        }
    }
    result
}

#[test]
fn package_preflight_smoke_rejects_a_missing_module_before_downloading() {
    let root = emp_test_support::fixture_dir().unwrap();
    let installed = if cfg!(target_os = "macos") {
        root.path().join("EMP.app").join(MACOS_BUNDLE_BINARY)
    } else {
        root.path()
            .join(format!("EMP{}", std::env::consts::EXE_SUFFIX))
    };
    fs::create_dir_all(installed.parent().unwrap()).unwrap();
    fs::write(&installed, b"existing installation").unwrap();
    let target = Target::current().unwrap();
    let name = target.update_package();
    let package = root.path().join(&name);
    fs::write(&package, b"candidate package").unwrap();
    module_preflight_smoke(&installed, &package, &name, "1.0.0").unwrap();
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|metadata| metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Stops every process whose executable lives under `root`, which only
/// contains synthetic installations created by this smoke test.
fn stop_processes_under(root: &Path) {
    #[cfg(target_os = "linux")]
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
                continue;
            };
            if fs::read_link(entry.path().join("exe")).is_ok_and(|exe| exe.starts_with(root)) {
                let _ = Command::new("kill")
                    .args(["-KILL", &pid.to_string()])
                    .status();
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Ok(output) = Command::new("ps").args(["-axo", "pid=,comm="]).output() {
        for line in String::from_utf8_lossy(&output.stdout).lines() {
            let Some((pid, executable)) = line.trim().split_once(' ') else {
                continue;
            };
            if Path::new(executable.trim()).starts_with(root) {
                let _ = Command::new("kill").args(["-KILL", pid]).status();
            }
        }
    }
    #[cfg(windows)]
    {
        let root = root.display().to_string().replace('\'', "''");
        let script = format!(
            "Get-Process | Where-Object {{ $_.Path -and $_.Path.StartsWith('{root}', [StringComparison]::OrdinalIgnoreCase) }} | Stop-Process -Force"
        );
        let _ = Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .status();
    }
    #[expect(
        clippy::disallowed_methods,
        reason = "终止打包验收进程后保留既有的一秒资源释放间隔"
    )]
    std::thread::sleep(Duration::from_secs(1));
}

fn run_output(command: &mut Command) -> Result<std::process::Output> {
    command
        .output()
        .map_err(|error| format!("could not run {:?}: {error}", command.get_program()))
}

fn extract_archive(archive: &Path, destination: &Path) -> Result {
    let file = fs::File::open(archive).map_err(|error| error.to_string())?;
    tar::Archive::new(flate2::read::GzDecoder::new(file))
        .unpack(destination)
        .map_err(|error| format!("extract {}: {error}", archive.display()))
}

fn native_user_install(archive: &Path) -> Result {
    let temporary = temporary_directory("emp-native-user-install-")?;
    let root = temporary.path();
    let extracted = root.join("extracted");
    extract_archive(archive, &extracted)?;
    let bundle = extracted.join(PRODUCT_NAME);
    let bundled_binary = bundle.join(PRODUCT_NAME);
    let version = run_output(Command::new(&bundled_binary).arg("--version"))?.stdout;

    let home = root.join("desktop user's home $100%");
    let config_home = root.join("config");
    let data_home = root.join("data");
    let config = config_home.join("easy-multi-provider/config.json");
    fs::create_dir_all(config.parent().unwrap()).map_err(|error| error.to_string())?;
    let original_config = b"{\"retained\":true}\n";
    fs::write(&config, original_config).map_err(|error| error.to_string())?;

    let install = run_output(
        Command::new("sh")
            .arg(bundle.join("install-user.sh"))
            .env("HOME", &home)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_DATA_HOME", &data_home),
    )?;
    if !install.status.success() {
        return Err(format!(
            "install-user.sh failed: {}",
            String::from_utf8_lossy(&install.stderr)
        ));
    }
    let installed = data_home.join("easy-multi-provider/EMP");
    let read = |path: &Path| fs::read(path).map_err(|error| format!("{}: {error}", path.display()));
    if read(&installed)? != read(&bundled_binary)? {
        return Err("installed binary differs from the archive".to_owned());
    }
    if read(&config)? != original_config {
        return Err("installer changed the existing configuration".to_owned());
    }
    if installation_target(&installed).map_err(|error| error.to_string())?
        != (installed.clone(), String::new())
    {
        return Err("installed binary is not an updatable installation target".to_owned());
    }
    let launched = run_output(Command::new(home.join(".local/bin/EMP")).arg("--version"))?;
    if launched.stdout != version {
        return Err("installed launcher reported a different version".to_owned());
    }
    Ok(())
}

fn launcher_preserves_arguments_config_and_update_target(target: Target) -> Result {
    let temporary = temporary_directory("emp-user-install-")?;
    let root = temporary.path();
    let source = root.join("archive");
    fs::create_dir(&source).map_err(|error| error.to_string())?;
    let script = fs::read_to_string(project_root().join("packaging/install-user.sh"))
        .map_err(|error| error.to_string())?;
    fs::write(source.join("install-user.sh"), script.replace("\r\n", "\n"))
        .map_err(|error| error.to_string())?;
    fs::write(source.join("EMP"), "#!/bin/sh\nprintf \"%s\\n\" \"$@\"\n")
        .map_err(|error| error.to_string())?;
    fs::write(source.join("easy-multi-provider.svg"), "<svg/>")
        .map_err(|error| error.to_string())?;
    let home = root.join("desktop user's home $100%");
    for custom_xdg in [false, true] {
        let active_home = home.join(custom_xdg.to_string());
        let mut environment = vec![("HOME", active_home.clone())];
        let (config_root, data_root) = if custom_xdg {
            (active_home.join("settings"), active_home.join("data"))
        } else {
            (
                active_home.join(".config"),
                active_home.join(".local/share"),
            )
        };
        if custom_xdg {
            environment.push(("XDG_CONFIG_HOME", config_root.clone()));
            environment.push(("XDG_DATA_HOME", data_root.clone()));
        }
        let installer = || {
            let mut command = Command::new("sh");
            command
                .arg(source.join("install-user.sh"))
                .env_remove("XDG_CONFIG_HOME")
                .env_remove("XDG_DATA_HOME")
                .envs(environment.iter().map(|(name, value)| (*name, value)));
            command
        };
        let config = config_root.join("easy-multi-provider/config.json");
        fs::create_dir_all(config.parent().unwrap()).map_err(|error| error.to_string())?;
        fs::write(&config, b"existing configuration").map_err(|error| error.to_string())?;
        let first = run_output(&mut installer())?;
        if !first.status.success() {
            return Err(format!(
                "install-user.sh failed: {}",
                String::from_utf8_lossy(&first.stderr)
            ));
        }
        let launched = run_output(Command::new(active_home.join(".local/bin/EMP")).args([
            "--version",
            "argument with spaces",
            "$(false)",
        ]))?;
        if String::from_utf8_lossy(&launched.stdout)
            .lines()
            .collect::<Vec<_>>()
            != ["--version", "argument with spaces", "$(false)"]
        {
            return Err("installed launcher did not preserve its arguments".to_owned());
        }
        let binary = data_root.join("easy-multi-provider/EMP");
        if installation_target(&binary).map_err(|error| error.to_string())?
            != (binary.clone(), String::new())
        {
            return Err("installed binary is not an updatable installation target".to_owned());
        }
        let job = root.join(format!("update-{custom_xdg}"));
        fs::create_dir(&job).map_err(|error| error.to_string())?;
        let archive = job.join(target.update_package());
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            fs::File::create(&archive).map_err(|error| error.to_string())?,
            flate2::Compression::default(),
        ));
        builder
            .append_path_with_name(&binary, "EMP/EMP")
            .and_then(|()| builder.into_inner())
            .and_then(flate2::write::GzEncoder::finish)
            .map_err(|error| error.to_string())?;
        let candidate = extract_candidate(&archive, &job).map_err(|error| error.to_string())?;
        if fs::read(&candidate).ok() != fs::read(&binary).ok() {
            return Err("update candidate differs from the installed binary".to_owned());
        }
        let second = run_output(&mut installer())?;
        if second.status.success() {
            return Err("reinstalling over an existing installation should fail".to_owned());
        }
        if fs::read(&config).ok().as_deref() != Some(b"existing configuration".as_slice()) {
            return Err("installer changed the existing configuration".to_owned());
        }
    }
    Ok(())
}
