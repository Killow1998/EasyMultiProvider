use super::{binary_version, hash_tree, parent};
use crate::package::{KillOnDrop, Os, Target, http, reserve_loopback_port};
use crate::{Result, copy, physical, sha256_file, temporary_directory};
use emp_updater::{extract::extract_candidate, worker::MACOS_LEGACY_BINARY};
use serde_json::{Value, json};
use std::fs;
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

const HISTORY: &str = "0.14.2";

pub(super) fn run(target: Target, old: &Path, package: &Path, binary: &Path) -> Result {
    let version = binary_version(binary)?;
    for name in ["blank", "configured", "recorded", "rollback"] {
        let temporary = temporary_directory("emp-legacy-smoke-")?;
        let root = physical(temporary.path())?;
        let port = reserve_loopback_port()?;
        if port < 4300 {
            return Err(format!(
                "legacy smoke requires a port >= 4300, reserved {port}"
            ));
        }
        let result = scenario(target, old, package, &version, name, &root, port);
        let cleanup = parent::stop_restarted(&root.join("profile"), port);
        let evidence = result.map_err(|error| format!("{name}: {error}"))?;
        cleanup?;
        println!("legacy package smoke: {evidence}");
    }
    Ok(())
}

fn unpack(target: Target, package: &Path, directory: &Path) -> Result<PathBuf> {
    let archive = directory.join(target.update_package());
    copy(package, &archive)?;
    extract_candidate(&archive, directory)
        .map_err(|error| format!("extract {}: {error}", package.display()))
}

pub(super) fn read_json(path: &Path) -> Result<Value> {
    let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn save_decision(port: u16, session: &str) -> Result {
    let body = json!({
        "decision_provider": "fixture",
        "providers": [{"id":"fixture", "base_url":"http://127.0.0.1:1/v1",
            "protocol":"responses", "auth_mode":"api_key", "api_key":"fixture",
            "decision_api":{"protocol":"openai", "model":"fixture-decision"}}],
        "models": [{"id":"fixture/model", "provider":"fixture", "upstream_id":"model", "enabled":true}]
    }).to_string();
    let mut stream = TcpStream::connect(("127.0.0.1", port)).map_err(io_error)?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(io_error)?;
    write!(stream, "POST /api/config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-EMP-Session: {session}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).map_err(io_error)?;
    let mut response = String::new();
    stream.read_to_string(&mut response).map_err(io_error)?;
    if !response.starts_with("HTTP/1.1 200 ") {
        return Err(format!(
            "old EMP did not save Decision settings: {response}"
        ));
    }
    Ok(())
}

fn io_error(error: io::Error) -> String {
    error.to_string()
}

fn scenario(
    target: Target,
    old: &Path,
    package: &Path,
    version: &str,
    name: &str,
    root: &Path,
    port: u16,
) -> Result<Value> {
    let installed_target = root.join(match target.os {
        Os::Macos => "EMP.app",
        Os::Windows => "EMP.exe",
        Os::Linux => "EMP",
    });
    let relative = (target.os == Os::Macos).then_some(MACOS_LEGACY_BINARY);
    let entry = |path: &Path| match relative {
        Some(binary) => path.join(binary),
        None => path.to_owned(),
    };
    fs::rename(unpack(target, old, root)?, &installed_target).map_err(io_error)?;
    let installed = entry(&installed_target);
    let old_version = binary_version(&installed)?;
    if old_version != "0.14.3" {
        return Err(format!("expected legacy EMP 0.14.3, got {old_version}"));
    }
    let original = sha256_file(&installed)?;
    let bundle = (target.os == Os::Macos)
        .then(|| hash_tree(&installed_target))
        .transpose()?;
    let job = root.join(".emp-update-legacy");
    fs::create_dir(&job).map_err(io_error)?;
    let candidate = unpack(target, package, &job)?;
    if relative.is_some() {
        crate::package::verify_macos_app(&candidate)?;
    }
    let candidate_digest = sha256_file(&entry(&candidate))?;
    let helper = job.join(format!("worker{}", target.executable_suffix()));
    copy(&installed, &helper)?;

    let profile = root.join("profile");
    let config = profile.join("config.json");
    fs::create_dir_all(profile.join("codex-home")).map_err(io_error)?;
    fs::write(
        &config,
        json!({"host":"127.0.0.1","port":port,"auto_enable_on_start":false}).to_string(),
    )
    .map_err(io_error)?;
    let mut old_parent = parent::Parent::start(&installed, &profile, &config, port)?;
    let configured = matches!(name, "configured" | "rollback");
    if configured {
        save_decision(port, &old_parent.session)?;
    }
    let old_config = sha256_file(&config)?;
    let modules = profile.join("state/modules");
    let registry = modules.join("modules.json");
    let history = "0".repeat(64);
    let recorded = name == "recorded";
    let rollback = name == "rollback";
    let old_registry = if recorded {
        json!({"decision":{"enabled":true,"versions":{(HISTORY):history}}}).to_string()
    } else if rollback {
        "{".into()
    } else {
        String::new()
    };
    if !old_registry.is_empty() {
        fs::create_dir_all(&modules).map_err(io_error)?;
        fs::write(&registry, &old_registry).map_err(io_error)?;
    }
    let plan_path = job.join("plan.json");
    fs::write(&plan_path, json!({
        "target":installed_target, "candidate":candidate, "relative_binary":relative.unwrap_or_default(),
        "parents":[old_parent.identity], "args":["serve","--config",config,"--port",port.to_string()],
        "version":version, "nonce":name
    }).to_string()).map_err(io_error)?;
    let output = profile.join("worker.log");
    let log = fs::File::create(&output).map_err(io_error)?;
    let mut command = Command::new(helper);
    parent::environment(&mut command, &profile, &config);
    command
        .arg("--emp-apply-update")
        .arg(&plan_path)
        .stdout(Stdio::null())
        .stderr(log);
    let mut worker = KillOnDrop(command.spawn().map_err(io_error)?);
    parent::poll(10, || Ok(job.join("worker-ready").is_file().then_some(())))
        .map_err(|error| format!("old worker was not ready: {error}"))?;
    old_parent.quit()?;

    let mut ready = Value::Null;
    let mut success = false;
    let status = parent::poll(85, || {
        let status = worker.0.try_wait().map_err(io_error)?;
        if let Ok(value) = read_json(&job.join("ready.json")) {
            ready = value;
        }
        success |= job.join("success").is_file();
        Ok(status)
    })?;
    let receipt = if rollback { "rolled-back" } else { "success" };
    if status.code() != Some(i32::from(rollback))
        || !(if rollback {
            job.join(receipt).is_file()
        } else {
            success
        })
    {
        return Err(format!(
            "expected old worker {receipt}, got {status}, ready={ready}: {}",
            fs::read_to_string(output).unwrap_or_default().trim()
        ));
    }
    let mut failure = Value::Null;
    if rollback {
        failure = read_json(&profile.join("state/update-last-error.json"))?;
        if !ready.is_null()
            || failure["stage"] != "waiting_for_startup"
            || failure["error"] != "startup_failed"
            || failure["exit_code"].as_i64().is_none_or(|code| code == 0)
            || sha256_file(&entry(&job.join("failed")))? != candidate_digest
            || sha256_file(&installed)? != original
            || bundle.is_some_and(|original| hash_tree(&installed_target).ok() != Some(original))
            || fs::read_to_string(&registry).map_err(io_error)? != old_registry
        {
            return Err(format!(
                "rollback did not preserve the installation and registry: {failure}"
            ));
        }
    } else {
        if relative.is_some() {
            crate::package::verify_macos_app(&installed_target)?;
        }
        if ready != json!({"version":version,"nonce":name})
            || sha256_file(&installed)? != candidate_digest
        {
            return Err(format!(
                "replacement or readiness mismatch: ready={ready}, expected {version}/{name}"
            ));
        }
        parent::poll(25, || Ok((!job.exists()).then_some(())))?;
    }

    let health = parent::poll(25, || {
        Ok(http(port, "GET", "/healthz", &[])
            .ok()
            .filter(|(status, _)| *status == 200)
            .map(|(status, _)| status))
    })?;
    let session = read_json(&profile.join("state/web-session.json"))?;
    let token = session["token"]
        .as_str()
        .ok_or("restarted EMP session unavailable")?;
    let (status, models) = http(port, "GET", "/v1/models", &[])?;
    let models: Value = serde_json::from_slice(&models).map_err(|error| error.to_string())?;
    let data = models["data"]
        .as_array()
        .ok_or("missing model catalog data")?;
    if status != 200
        || models["object"] != "list"
        || (configured && !data.iter().any(|model| model["id"] == "fixture/model"))
    {
        return Err(format!(
            "restarted EMP model catalog returned HTTP {status}: {models}"
        ));
    }
    let mut decision = Value::Null;
    if !rollback {
        let (status, rows) = http(port, "GET", "/api/modules", &[("X-EMP-Session", token)])?;
        let rows: Value = serde_json::from_slice(&rows).map_err(|error| error.to_string())?;
        let enabled = configured || recorded;
        let installs = read_json(&registry)?;
        let artifacts = fs::read_dir(&modules)
            .map_err(io_error)?
            .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
            .filter(|name| name.starts_with("decision-"))
            .collect::<Vec<_>>();
        decision = installs["decision"].clone();
        if status != 200
            || !rows["modules"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| row["id"] == "decision")
                    && rows.iter().all(|row| {
                        let waiting = enabled && row["id"] == "decision";
                        row["active"] == false
                            && row["enabled"] == waiting
                            && (!waiting || row["error"] == "module_migration_pending")
                    })
            })
            || installs.as_object().map(|rows| rows.len()) != Some(usize::from(enabled))
            || !artifacts.is_empty()
            || (enabled
                && (decision["enabled"] != true
                    || decision.get("artifact").is_some()
                    || decision.get("by_host_api").is_some()
                    || (recorded && decision["versions"][HISTORY] != history)))
        {
            return Err(format!(
                "Decision migration mismatch: {rows}; installs={installs}; artifacts={artifacts:?}"
            ));
        }
    }
    Ok(json!({
        "scenario":name, "platform":target.identity(), "old_version":old_version,
        "candidate_version":version, "worker_receipt":receipt, "ready":ready, "failure":failure,
        "old_state":{"config_sha256":old_config,"registry":old_registry},
        "installed_binary_sha256":sha256_file(&installed)?, "decision":decision,
        "health":health, "request":{"path":"/v1/models","status":status,"models":data.len()}
    }))
}
