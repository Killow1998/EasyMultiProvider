use super::*;
use emp_updater::release::module_version;
use std::collections::BTreeMap;

const AERO_BUILD: &str = include_str!("../../../modules/aero/build.py");
const API2_FREEZE: &str = "3cb480da2bb7d63bcbc45509f94f9a3ae3f78432";

pub(super) fn check(root: &Path, errors: &mut Vec<String>) -> Result {
    check_since(root, API2_FREEZE, errors)
}

fn check_since(root: &Path, freeze: &str, errors: &mut Vec<String>) -> Result {
    let base = match git(root, &["merge-base", "HEAD", "origin/main"]) {
        Ok(output) => output,
        Err(reason) => {
            println!(
                "[module-version] 跳过：无法取得 HEAD 与 origin/main 的共同基点；{reason}；在 CI checkout 设置 fetch-depth: 0"
            );
            return Ok(());
        }
    };
    check_at(root, base.trim(), false, errors)?;
    check_at(root, freeze, true, errors)
}

fn check_at(root: &Path, base: &str, api2: bool, errors: &mut Vec<String>) -> Result {
    let mut changed = git_paths(root, &["diff", "--name-only", "--no-renames", "-z", base])?;
    let list_untracked = ["ls-files", "--others", "--exclude-standard", "-z"];
    changed.extend(git_paths(root, &list_untracked)?);
    let baseline = git_paths(root, &["ls-tree", "-r", "--name-only", "-z", base])?;
    let mut modules = BTreeMap::new();
    for path in changed {
        if api2 {
            for id in api2_shared_modules(&path) {
                modules
                    .entry((format!("crates/emp-mod-{id}"), "Cargo.toml", "version"))
                    .or_insert_with(|| path.clone());
            }
        }
        let parts = path.split('/').collect::<Vec<_>>();
        if parts.len() < 3
            || !((parts[0] == "crates" && parts[1].starts_with("emp-mod-"))
                || (parts[0] == "modules" && parts[1] == "aero"))
            || path.ends_with(".md")
        {
            continue;
        }
        let module = format!("{}/{}", parts[0], parts[1]);
        if parts[0] == "crates" && parts[1].ends_with("-api3") == api2 {
            continue;
        }
        if path == format!("{module}/Cargo.toml") {
            let before = if baseline.contains(&path) {
                git(root, &["show", &format!("{base}:{path}")])?
            } else {
                String::new()
            };
            let after = if root.join(&path).exists() {
                read(root, &path)?
            } else {
                String::new()
            };
            if without_lints(&before) == without_lints(&after) {
                continue;
            }
        }
        if module == "modules/aero" {
            let file = parts[2];
            let api3_entry = version(AERO_BUILD, "API3_ENTRY").expect("Aero API3 entry");
            let api3_web = version(AERO_BUILD, "API3_WEB").expect("Aero API3 assets");
            if !api2 || (file != api3_entry && file != api3_web) {
                let entry = if api2 { "worker.py" } else { api3_entry };
                modules.entry((module, entry, "VERSION")).or_insert(path);
            }
        } else {
            modules
                .entry((module, "Cargo.toml", "version"))
                .or_insert(path);
        }
    }
    for ((module, file, key), source) in modules {
        let path = format!("{module}/{file}");
        if !root.join(&module).exists() {
            continue;
        }
        let after = read(root, &path)?;
        if baseline.contains(&path) {
            require_bump(
                &source,
                &path,
                key,
                &git(root, &["show", &format!("{base}:{path}")])?,
                &after,
                errors,
            );
        } else if version(&after, key).is_none() {
            errors.push(format!(
                "[module-version] {path}: 新模组必须声明发布版本 {key}"
            ));
        }
    }
    Ok(())
}

fn api2_shared_modules(path: &str) -> &'static [&'static str] {
    match path {
        "rust-toolchain.toml" | "crates/emp-modules/Cargo.toml" => {
            &["aggregate", "decision", "gateway", "team"]
        }
        path if path.starts_with("crates/emp-modules/src/legacy_v2/") => {
            &["aggregate", "decision", "gateway", "team"]
        }
        "crates/emp-modules/src/aggregate_plan.rs" => &["aggregate"],
        "crates/emp-modules/src/decision_plan.rs" => &["decision"],
        "crates/emp-modules/src/gateway_plan.rs" => &["gateway"],
        "crates/emp-state/Cargo.toml" => &["team"],
        path if path.starts_with("crates/emp-state/src/") => &["team"],
        _ => &[],
    }
}

fn without_lints(manifest: &str) -> Vec<&str> {
    let mut lints = false;
    manifest
        .lines()
        .filter(|line| {
            let trimmed = line.trim();
            if let Some(section) = trimmed.strip_prefix('[') {
                lints = section == "lints]" || section.starts_with("lints.");
            }
            !lints && !trimmed.is_empty()
        })
        .collect()
}

pub(crate) fn version<'a>(contents: &'a str, key: &str) -> Option<&'a str> {
    let mut package = key != "version";
    for line in contents.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[') {
            package = section == "package]";
        }
        if package
            && let Some((name, value)) = line.split_once('=')
            && name.trim() == key
        {
            let value = value.trim().strip_prefix('"')?.split('"').next()?;
            return (!value.is_empty()).then_some(value);
        }
    }
    None
}

fn require_bump(
    source: &str,
    manifest: &str,
    key: &str,
    before: &str,
    after: &str,
    errors: &mut Vec<String>,
) {
    let old = version(before, key);
    let new = version(after, key);
    let increasing = old
        .and_then(module_version)
        .zip(new.and_then(module_version))
        .is_some_and(|(old, new)| new > old);
    if !increasing {
        errors.push(format!("[module-version] {source}: 模组制品按版本发布，改源码必须同时升版本；更新 {manifest} 中的 {key}（基线 {:?}，当前 {:?}）", old, new));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_version_rejects_a_downgrade() {
        let mut errors = Vec::new();
        require_bump(
            "src/main.rs",
            "Cargo.toml",
            "version",
            "[package]\nversion = \"0.10.2-beta\"",
            "[package]\nversion = \"0.10.1-beta\"",
            &mut errors,
        );
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("改源码必须同时升版本"));
    }

    #[test]
    fn module_version_requires_a_new_version() {
        let rust = "[package]\nversion = \"1.0.0\"";
        let aero = "VERSION = \"1.0.0\"";
        for (key, before, after, valid) in [
            ("version", rust, "[package]\nversion = \"1.0.1\"", true),
            ("VERSION", aero, "VERSION = \"1.0.1\"", true),
            ("version", rust, rust, false),
            ("VERSION", aero, "", false),
        ] {
            let mut errors = Vec::new();
            require_bump("source.rs", "Cargo.toml", key, before, after, &mut errors);
            assert_eq!(errors.is_empty(), valid, "{key}: {errors:?}");
            if !valid {
                assert!(errors[0].contains("source.rs"));
                assert!(errors[0].contains("改源码必须同时升版本"));
            }
        }
    }

    #[test]
    fn aero_peer_changes_require_both_package_versions() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let aero = root.join("modules/aero");
        fs::create_dir_all(&aero).unwrap();
        let write_version = |entry, version| {
            fs::write(aero.join(entry), format!("VERSION = \"{version}\"\n")).unwrap();
        };
        write_version("worker.py", "0.10.12-beta");
        write_version("worker_api3.py", "0.10.13-beta");
        fs::write(aero.join("peer.py"), "import io\n").unwrap();
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();

        fs::write(aero.join("peer.py"), "import socket\n").unwrap();
        write_version("worker_api3.py", "0.10.14-beta");
        let mut errors = Vec::new();
        let baseline = git(root, &["rev-parse", "HEAD"]).unwrap();
        check_since(root, baseline.trim(), &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("[module-version] modules/aero/peer.py:"));
        assert!(errors[0].contains("modules/aero/worker.py"));
        write_version("worker.py", "0.10.13-beta");
        errors.clear();
        check_since(root, baseline.trim(), &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    fn commit_fixture(root: &Path) {
        git(root, &["add", "."]).unwrap();
        git(
            root,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-m",
                "fixture version",
            ],
        )
        .unwrap();
    }

    #[test]
    fn api2_freeze_does_not_count_a_pre_freeze_aero_version_bump() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        let aero = root.join("modules/aero");
        fs::create_dir_all(&aero).unwrap();
        let write = |file, contents| fs::write(aero.join(file), contents).unwrap();
        write("worker.py", "VERSION = \"0.10.0-beta\"\n");
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();

        write("worker.py", "VERSION = \"0.10.12-beta\"\n");
        write("worker_api3.py", "VERSION = \"0.10.13-beta\"\n");
        for input in ["peer.py", "gateway.py", "build.py"] {
            write(input, "original\n");
        }
        commit_fixture(root);
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();

        write("worker_api3.py", "VERSION = \"0.10.14-beta\"\n");
        let mut errors = Vec::new();
        check_since(root, freeze.trim(), &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        for input in ["peer.py", "gateway.py", "build.py"] {
            write(input, "modified\n");
            check_since(root, freeze.trim(), &mut errors).unwrap();
            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(&format!("modules/aero/{input}:")));
            assert!(errors[0].contains("基线 Some(\"0.10.12-beta\")"));
            write(input, "original\n");
            errors.clear();
        }
        write("peer.py", "modified\n");
        write("worker.py", "VERSION = \"0.10.13-beta\"\n");
        check_since(root, freeze.trim(), &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn module_version_ignores_only_cargo_lint_configuration() {
        let manifest = "[package]\nversion = \"1.0.0\"\n\n[dependencies]\nserde = \"1\"\n";
        let lint_only = format!("{manifest}\n[lints]\nworkspace = true\n");
        assert_eq!(without_lints(manifest), without_lints(&lint_only));
        assert_ne!(
            without_lints(manifest),
            without_lints(&manifest.replace("serde = \"1\"", "serde = \"2\""))
        );
    }
}
