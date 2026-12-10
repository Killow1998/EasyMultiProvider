use crate::{Result, ci::run_counted_tests, project_root, temporary_directory};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MODULES: [&str; 4] = ["decision", "gateway", "aggregate", "team"];
const USAGE: &str =
    "usage: cargo xtask module-e2e [--skip-aero | --aero-only | --package-aero DIR]";
const IGNORED: [&str; 4] = ["--", "--ignored", "--test-threads=1", "--nocapture"];

pub fn run(args: &[String]) -> Result {
    let (skip_aero, aero_only) = match args {
        [] => (false, false),
        [flag] if flag == "--skip-aero" => (true, false),
        [flag] if flag == "--aero-only" => (false, true),
        [flag, output] if flag == "--package-aero" => {
            build_aero_pair(Path::new(output))?;
            return Ok(());
        }
        _ => return Err(USAGE.into()),
    };
    if !cfg!(unix) {
        return Err("module-e2e requires Unix process inspection; CI runs it on Linux".into());
    }
    if skip_aero {
        println!("module-e2e: 显式跳过 M04 Aero (--skip-aero)");
    } else if std::env::var_os("EMP_AERO_PYTHON").is_none_or(|value| value.is_empty()) {
        return Err("设置 EMP_AERO_PYTHON 指向装有 PyInstaller 的 Python".into());
    }
    let root = project_root();
    let temporary = temporary_directory("emp-module-e2e-")?;
    let next_root = root
        .join(std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()))
        .join("module-e2e");
    fs::create_dir_all(&next_root).map_err(|error| format!("{}: {error}", next_root.display()))?;
    let candidate = tempfile::Builder::new()
        .prefix("run-")
        .tempdir_in(&next_root)
        .map_err(|error| format!("{}: {error}", next_root.display()))?;
    let source = candidate.path().join("source");
    let next_target = candidate.path().join("target");
    let current = build_modules(&root, None)?;
    let team_packages = temporary.path().join("team");
    for (protocol, suffix) in [(2, ""), (3, "-api3")] {
        crate::package::write_team_package(
            &current.join(format!(
                "empmod-team{suffix}{}",
                std::env::consts::EXE_SUFFIX
            )),
            &team_packages.join(protocol.to_string()),
        )?;
    }
    let transition = temporary.path().join("transition.rs");
    crate::package::write_transition_manifest(&transition, |module| {
        current.join(format!(
            "empmod-{}{}",
            module.id(),
            std::env::consts::EXE_SUFFIX
        ))
    })?;
    let e2e = || {
        let mut test = cargo(&root);
        test.args(["test", "--locked", "-p", "emp-app", "--test", "e2e"])
            .env("EMP_TRANSITION_MANIFEST", &transition);
        test
    };
    if !aero_only {
        run_counted_tests(
            "module-e2e ordinary API3",
            e2e().args([
                "--",
                "--test-threads=1",
                "--nocapture",
                "e2e::modules_v3::m01_api3_",
            ]),
        )?;
    }
    if !skip_aero {
        let (api2, api3) = build_aero_pair(&temporary.path().join("aero"))?;
        let aero = || {
            let mut test = e2e();
            test.env("EMP_E2E_AERO_PACKAGE", &api2)
                .env("EMP_E2E_AERO_API3_PACKAGE", &api3)
                .env("EMP_E2E_TEAM_PACKAGES", &team_packages)
                .args(IGNORED);
            test
        };
        run_counted_tests("module-e2e M04", aero().arg("m04_"))?;
        run_counted_tests(
            "module-e2e Aero additional scenarios",
            aero().args(["e2e::aero::", "--skip", "m04_"]),
        )?;
        execute(
            Command::new(std::env::var_os("EMP_AERO_PYTHON").unwrap())
                .arg("-B")
                .arg(root.join("modules/aero/verify_worker.py"))
                .arg("--binary")
                .arg(api2),
        )?;
    }
    if aero_only {
        return Ok(());
    }
    execute(
        Command::new("git")
            .current_dir(&root)
            .args(["worktree", "add", "--detach"])
            .arg(&source)
            .arg("HEAD"),
    )?;
    let next = (|| {
        bump_versions(&root, &source)?;
        build_modules(&source, Some(&next_target))
    })();
    let removed = execute(
        Command::new("git")
            .current_dir(&root)
            .args(["worktree", "remove", "--force"])
            .arg(&source),
    );
    let next = next?;
    removed?;
    for (group, filters) in [
        (
            "M01",
            &[
                "e2e::modules::m01_",
                "bundled_upgrade_preserves_every_legacy_field_in_a_dual_gateway_record",
            ][..],
        ),
        ("M02 Decision", &["e2e::modules::m02_decision_"][..]),
        ("M02 Gateway", &["e2e::modules::m02_gateway_"][..]),
        ("M02 Aggregate", &["e2e::modules::m02_aggregate_"][..]),
        ("M03", &["e2e::team::"][..]),
    ] {
        run_counted_tests(
            &format!("module-e2e {group}"),
            e2e()
                .env("EMP_E2E_MODULE_NEXT_DIR", &next)
                .env("EMP_E2E_TEAM_PACKAGES", &team_packages)
                .args(IGNORED)
                .args(filters),
        )?;
    }
    Ok(())
}

fn build_aero_pair(output: &Path) -> Result<(PathBuf, PathBuf)> {
    let api2 = crate::physical(&crate::package::build_aero(&output.join("2"), false)?)?;
    let api3 = crate::physical(&crate::package::build_aero(&output.join("3"), true)?)?;
    let probe = api3.with_added_extension("probe.json");
    eprintln!(
        "module-e2e Aero API3 probe: {}",
        fs::read_to_string(&probe).map_err(|error| format!("{}: {error}", probe.display()))?
    );
    println!(
        "{}",
        serde_json::json!({
            "api2": {"asset": api2, "checksum": api2.with_added_extension("sha256"), "sha256": crate::sha256_file(&api2)?},
            "api3": {"asset": api3, "checksum": api3.with_added_extension("sha256"), "probe": probe},
        })
    );
    Ok((api2, api3))
}

fn cargo(root: &Path) -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command
        .current_dir(root)
        .env_remove("EMP_LEGACY_CORE_VERSION");
    command
}

fn execute(command: &mut Command) -> Result {
    eprintln!("module-e2e: {command:?}");
    let status = command
        .status()
        .map_err(|error| format!("{command:?}: {error}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{command:?} failed with {status}"))
    }
}

fn build_modules(root: &Path, target: Option<&Path>) -> Result<PathBuf> {
    let mut command = cargo(root);
    command.args([
        "build",
        "--locked",
        "--bins",
        "--message-format=json-render-diagnostics",
    ]);
    for id in MODULES {
        command.arg("-p").arg(format!("emp-mod-{id}"));
    }
    if let Some(target) = target {
        command.env("CARGO_TARGET_DIR", target);
    } else {
        for id in MODULES {
            command.arg("-p").arg(format!("emp-mod-{id}-api3"));
        }
    }
    eprintln!("module-e2e: {command:?}");
    let output = command
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("{command:?}: {error}"))?;
    let mut directory = None;
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        let message: Value = serde_json::from_str(line)
            .map_err(|error| format!("{command:?}: invalid Cargo message: {error}: {line}"))?;
        if let Some(rendered) = message["message"]["rendered"].as_str() {
            eprint!("{rendered}");
        }
        if message["reason"] == "compiler-artifact"
            && let Some(name) = message["target"]["name"].as_str()
            && name.starts_with("empmod-")
            && let Some(path) = message["executable"].as_str().map(Path::new)
        {
            let api = if name.ends_with("-api3") { 3 } else { 2 };
            let package = message["package_id"]
                .as_str()
                .ok_or("missing Cargo package ID")?;
            println!(
                "module-e2e: {name} API{api} package={package} sha256={}",
                crate::sha256_file(path)?
            );
            if name == "empmod-decision" {
                directory = path.parent().map(Path::to_owned);
            }
        }
    }
    if !output.status.success() {
        return Err(format!("{command:?} failed with {}", output.status));
    }
    directory.ok_or_else(|| format!("{command:?}: no empmod-decision executable in Cargo output"))
}

fn package_version(manifest: &str) -> Option<&str> {
    manifest
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
}

fn bump_versions(current: &Path, root: &Path) -> Result {
    let lock_path = root.join("Cargo.lock");
    let mut lock = fs::read_to_string(&lock_path).map_err(|error| error.to_string())?;
    for id in MODULES {
        let name = format!("emp-mod-{id}");
        let relative = format!("crates/{name}/Cargo.toml");
        let path = root.join(&relative);
        let manifest = fs::read_to_string(&path).map_err(|error| error.to_string())?;
        let old = package_version(&manifest)
            .ok_or_else(|| format!("{}: missing package version", path.display()))?;
        let current_path = current.join(&relative);
        let current_manifest =
            fs::read_to_string(&current_path).map_err(|error| error.to_string())?;
        let current_version = package_version(&current_manifest)
            .ok_or_else(|| format!("{}: missing package version", current_path.display()))?;
        let boundary = current_version
            .find(['-', '+'])
            .unwrap_or(current_version.len());
        let numbers = current_version[..boundary].split('.').collect::<Vec<_>>();
        let [major, minor, patch] = numbers.as_slice() else {
            return Err(format!(
                "{}: invalid semver {current_version}",
                current_path.display()
            ));
        };
        let patch = patch.parse::<u64>().map_err(|error| error.to_string())? + 1;
        let next = format!("{major}.{minor}.{patch}{}", &current_version[boundary..]);
        fs::write(
            &path,
            manifest.replacen(
                &format!("version = \"{old}\""),
                &format!("version = \"{next}\""),
                1,
            ),
        )
        .map_err(|error| error.to_string())?;
        let locked = format!("name = \"{name}\"\nversion = \"{old}\"");
        if !lock.contains(&locked) {
            return Err(format!("{}: missing {name} {old}", lock_path.display()));
        }
        lock = lock.replacen(
            &locked,
            &format!("name = \"{name}\"\nversion = \"{next}\""),
            1,
        );
        println!("module-e2e: {name} {old} -> {next} (temporary HEAD worktree)");
    }
    fs::write(lock_path, lock).map_err(|error| error.to_string())
}
