use super::*;
use emp_updater::release::module_version;
use quote::ToTokens as _;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

const AERO_BUILD: &str = include_str!("../../../modules/aero/build.py");
const API2_FREEZE: &str = "3cb480da2bb7d63bcbc45509f94f9a3ae3f78432";
const PACKAGE_SOURCE: &str = "xtask/src/package.rs";

pub(super) fn check(root: &Path, errors: &mut Vec<String>) -> Result {
    let merge_target = std::env::var("EMP_MERGE_TARGET")
        .ok()
        .or_else(|| {
            std::env::var("GITHUB_BASE_REF")
                .ok()
                .filter(|branch| !branch.is_empty())
                .map(|branch| format!("origin/{branch}"))
        })
        .unwrap_or_else(|| "origin/main".to_owned());
    check_since(root, API2_FREEZE, &merge_target, errors)
}

fn check_since(root: &Path, freeze: &str, merge_target: &str, errors: &mut Vec<String>) -> Result {
    let mut test_scopes = None;
    let freeze = match git(
        root,
        &["rev-parse", "--verify", &format!("{freeze}^{{commit}}")],
    ) {
        Ok(commit) => Some(commit.trim().to_owned()),
        Err(reason) => {
            println!(
                "[module-version] 跳过冻结基点检查：{reason}；在 CI checkout 设置 fetch-depth 为 0"
            );
            None
        }
    };
    if let Some(freeze) = &freeze {
        check_at(root, freeze, true, &mut test_scopes, errors)?;
    }
    match git(root, &["merge-base", "HEAD", merge_target]) {
        Ok(base) => {
            let base = base.trim();
            check_at(root, base, false, &mut test_scopes, errors)?;
            let predates_freeze = freeze.as_ref().is_some_and(|freeze| {
                git(root, &["merge-base", base, freeze])
                    .is_ok_and(|ancestor| ancestor.trim() == base)
            });
            if !predates_freeze {
                check_at(root, base, true, &mut test_scopes, errors)?;
            }
        }
        Err(reason) => println!(
            "[module-version] 跳过分叉点检查：{reason}；在 CI checkout 设置 fetch-depth 为 0"
        ),
    }
    Ok(())
}

fn check_at(
    root: &Path,
    base: &str,
    api2: bool,
    test_scopes: &mut Option<test_scope::Index>,
    errors: &mut Vec<String>,
) -> Result {
    let mut changed = git_paths(root, &["diff", "--name-only", "--no-renames", "-z", base])?;
    let list_untracked = ["ls-files", "--others", "--exclude-standard", "-z"];
    changed.extend(git_paths(root, &list_untracked)?);
    let baseline = git_paths(root, &["ls-tree", "-r", "--name-only", "-z", base])?;
    changed.retain(|path| !path.ends_with(".md"));
    let contents = |path: &str| -> Result<(String, String)> {
        let before = if baseline.iter().any(|entry| entry == path) {
            git(root, &["show", &format!("{base}:{path}")])?
        } else {
            String::new()
        };
        let after = if root.join(path).is_file() {
            read(root, path)?
        } else {
            String::new()
        };
        Ok((before, after))
    };
    let mut inputs = Vec::new();
    for path in changed {
        if path.ends_with("/Cargo.toml") {
            let (before, after) = contents(&path)?;
            if without_lints(&before) == without_lints(&after) {
                continue;
            }
        }
        inputs.push(path);
    }
    let mut modules = BTreeMap::new();
    if api2 && root.join("Cargo.toml").is_file() {
        let current_inputs = cargo_inputs(root)?;
        if test_scopes.is_none()
            && inputs.iter().any(|path| {
                path.ends_with(".rs") && current_inputs.values().any(|input| input.contains(path))
            })
        {
            let tracked = git_paths(
                root,
                &[
                    "ls-files",
                    "--cached",
                    "--others",
                    "--exclude-standard",
                    "-z",
                ],
            )?;
            let (index, _) =
                arch::check(root, &tracked.iter().map(Path::new).collect(), &mut vec![])?;
            *test_scopes = Some(index);
        }
        let workspace = if inputs.iter().any(|path| path == "Cargo.toml") {
            let (before, after) = contents("Cargo.toml")?;
            workspace_build_inputs(&before) != workspace_build_inputs(&after)
        } else {
            false
        };
        let packaging = if inputs.iter().any(|path| path == PACKAGE_SOURCE) {
            let (before, after) = contents(PACKAGE_SOURCE)?;
            package_build_inputs(&before)? != package_build_inputs(&after)?
        } else {
            false
        };
        let previous = if inputs.iter().any(|path| path == "Cargo.lock") {
            Some(cargo_inputs_at(root, base)?)
        } else {
            None
        };
        for (module, current) in current_inputs {
            let before = previous.as_ref().and_then(|previous| previous.get(&module));
            if let Some(source) = inputs.iter().find(|path| match path.as_str() {
                "Cargo.toml" => workspace,
                "Cargo.lock" => before.is_none_or(|before| current.locked != before.locked),
                PACKAGE_SOURCE => packaging,
                "rust-toolchain"
                | "rust-toolchain.toml"
                | ".cargo/config"
                | ".cargo/config.toml" => true,
                _ => {
                    current.contains(path)
                        && !test_scopes
                            .as_ref()
                            .is_some_and(|index| index.get(path).entire_file())
                }
            }) {
                modules.insert((module, "Cargo.toml", "version"), source.clone());
            }
        }
    }
    for path in inputs {
        if let Some(file) = path.strip_prefix("modules/aero/") {
            let file = file.split('/').next().unwrap();
            let api3_entry = version(AERO_BUILD, "API3_ENTRY").expect("Aero API3 entry");
            let api3_web = version(AERO_BUILD, "API3_WEB").expect("Aero API3 assets");
            if !api2 || (file != api3_entry && file != api3_web) {
                let entry = if api2 { "worker.py" } else { api3_entry };
                modules
                    .entry(("modules/aero".into(), entry, "VERSION"))
                    .or_insert(path);
            }
        } else if !api2
            && let Some((name, _)) = path
                .strip_prefix("crates/")
                .and_then(|path| path.split_once('/'))
            && name.starts_with("emp-mod-")
            && name.ends_with("-api3")
        {
            modules
                .entry((format!("crates/{name}"), "Cargo.toml", "version"))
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

fn package_build_inputs(source: &str) -> Result<Vec<String>> {
    let file = syn::parse_file(source).map_err(|error| format!("{PACKAGE_SOURCE}: {error}"))?;
    Ok(file
        .items
        .iter()
        .filter(|item| {
            matches!(item, syn::Item::Fn(function) if matches!(
                function.sig.ident.to_string().as_str(),
                "module_build_command" | "append_package_path_remaps"
                | "package_path_remap_flags" | "user_home_directory" | "merge_rustflags"
            ))
        })
        .map(|item| item.to_token_stream().to_string())
        .collect())
}

#[derive(Default)]
struct CargoInputs {
    directories: BTreeSet<PathBuf>,
    locked: BTreeMap<String, BTreeSet<String>>,
}

impl CargoInputs {
    fn contains(&self, path: &str) -> bool {
        self.directories.iter().any(|directory| {
            Path::new(path).strip_prefix(directory).is_ok_and(|inside| {
                !["tests", "benches", "examples"]
                    .iter()
                    .any(|excluded| inside.starts_with(excluded))
            })
        }) || (self.directories.contains(Path::new("crates/emp-storage"))
            && matches!(
                path,
                "contracts/call-outcomes.sql" | "contracts/usage-owners.sql"
            ))
    }
}

fn workspace_build_inputs(manifest: &str) -> Vec<&str> {
    let mut build_section = false;
    manifest
        .lines()
        .map(str::trim)
        .filter(|line| {
            if let Some(section) = line.strip_prefix('[') {
                build_section = section.starts_with("workspace.package")
                    || section.starts_with("workspace.dependencies")
                    || section.starts_with("profile.release")
                    || section.starts_with("patch.")
                    || section == "replace]";
            }
            (build_section || line.starts_with("resolver"))
                && !line.is_empty()
                && !line.starts_with('#')
        })
        .collect()
}

fn cargo_inputs_at(root: &Path, base: &str) -> Result<BTreeMap<String, CargoInputs>> {
    let snapshot = crate::temporary_directory("emp-module-baseline-")?;
    let archive = Command::new("git")
        .current_dir(root)
        .args(["archive", "--format=tar", base])
        .output()
        .map_err(|error| format!("git archive {base}: {error}"))?;
    if !archive.status.success() {
        return Err(format!(
            "git archive {base}: {}",
            String::from_utf8_lossy(&archive.stderr)
        ));
    }
    tar::Archive::new(archive.stdout.as_slice())
        .unpack(snapshot.path())
        .map_err(|error| format!("extract {base}: {error}"))?;
    cargo_inputs(snapshot.path())
}

fn cargo_inputs(root: &Path) -> Result<BTreeMap<String, CargoInputs>> {
    let output = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .current_dir(root)
        .args(["metadata", "--locked", "--format-version", "1"])
        .output()
        .map_err(|error| format!("[module-version] cargo metadata: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "[module-version] cargo metadata: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let metadata: Value = serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("[module-version] cargo metadata JSON: {error}"))?;
    let workspace = Path::new(metadata["workspace_root"].as_str().unwrap());
    let packages: BTreeMap<_, _> = metadata["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|package| {
            let id = package["id"].as_str().unwrap();
            let directory = Path::new(package["manifest_path"].as_str().unwrap())
                .parent()
                .unwrap();
            let local = directory.strip_prefix(workspace).ok();
            (id, (package, local))
        })
        .collect();
    let nodes: BTreeMap<_, _> = metadata["resolve"]["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|node| {
            (
                node["id"].as_str().unwrap(),
                node["deps"].as_array().unwrap(),
            )
        })
        .collect();
    let identity = |id: &str| {
        let (package, directory) = packages[id];
        directory.map_or_else(
            || format!("{id} {}", package["source"]),
            |path| path.to_string_lossy().into_owned(),
        )
    };
    let mut modules = BTreeMap::new();
    for (&id, &(package, directory)) in &packages {
        let Some(directory) = directory else {
            continue;
        };
        let name = package["name"].as_str().unwrap();
        if !name.starts_with("emp-mod-") || name.ends_with("-api3") {
            continue;
        }
        let mut inputs = CargoInputs::default();
        let mut pending = vec![id];
        while let Some(id) = pending.pop() {
            let key = identity(id);
            if inputs.locked.contains_key(&key) {
                continue;
            }
            if let Some(path) = packages[id].1 {
                inputs.directories.insert(path.to_owned());
            }
            let dependencies = nodes[id]
                .iter()
                .filter(|dependency| {
                    dependency["dep_kinds"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|kind| kind["kind"] != "dev")
                })
                .map(|dependency| dependency["pkg"].as_str().unwrap());
            pending.extend(dependencies.clone());
            inputs
                .locked
                .insert(key, dependencies.map(identity).collect());
        }
        modules.insert(directory.to_string_lossy().replace('\\', "/"), inputs);
    }
    Ok(modules)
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
        check_since(root, baseline.trim(), "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("[module-version] modules/aero/peer.py:"));
        assert!(errors[0].contains("modules/aero/worker.py"));
        write_version("worker.py", "0.10.13-beta");
        errors.clear();
        check_since(root, baseline.trim(), "origin/main", &mut errors).unwrap();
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
        check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        for input in ["peer.py", "gateway.py", "build.py"] {
            write(input, "modified\n");
            check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
            assert_eq!(errors.len(), 1, "{input}: {errors:?}");
            assert!(errors[0].contains(&format!("modules/aero/{input}:")));
            assert!(errors[0].contains("基线 Some(\"0.10.12-beta\")"));
            write(input, "original\n");
            errors.clear();
        }
        write("peer.py", "modified\n");
        write("worker.py", "VERSION = \"0.10.13-beta\"\n");
        check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    fn api2_fixture() -> tempfile::TempDir {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        fs::write(
            root.join("Cargo.toml"),
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n",
        )
        .unwrap();
        let mut lock = String::from("version = 4\n");
        for (name, dependencies, source, contents) in [
            (
                "emp-domain",
                &[][..],
                "lib.rs",
                "mod usage; pub use usage::*;",
            ),
            (
                "emp-files",
                &[][..],
                "lib.rs",
                "#[cfg(windows)] mod private_windows;",
            ),
            (
                "emp-state",
                &["emp-domain", "emp-files"],
                "lib.rs",
                "pub use emp_domain::*;",
            ),
            (
                "emp-mod-team",
                &["emp-state"],
                "main.rs",
                "fn main() { assert!(emp_state::LIMIT > 0); }",
            ),
        ] {
            let package = root.join("crates").join(name);
            fs::create_dir_all(package.join("src")).unwrap();
            fs::write(package.join("src").join(source), contents).unwrap();
            let mut manifest = format!("[package]\nname = \"{name}\"\nversion = \"0.10.2-beta\"\n");
            lock.push_str(&format!(
                "\n[[package]]\nname = \"{name}\"\nversion = \"0.10.2-beta\"\n"
            ));
            if !dependencies.is_empty() {
                manifest.push_str("[dependencies]\n");
                lock.push_str("dependencies = [\n");
                for dependency in dependencies {
                    manifest.push_str(&format!(
                        "{dependency} = {{ path = \"../{dependency}\" }}\n"
                    ));
                    lock.push_str(&format!(" \"{dependency}\",\n"));
                }
                lock.push_str("]\n");
            }
            fs::write(package.join("Cargo.toml"), manifest).unwrap();
        }
        fs::write(root.join("Cargo.lock"), lock).unwrap();
        fs::write(
            root.join("crates/emp-domain/src/usage.rs"),
            "pub const LIMIT: usize = 512;\n",
        )
        .unwrap();
        let windows = root.join("crates/emp-files/src/private_windows");
        fs::create_dir(&windows).unwrap();
        fs::write(
            windows.with_extension("rs"),
            "#[cfg(test)]\n#[path = \"private_windows/tests.rs\"]\nmod tests;",
        )
        .unwrap();
        fs::write(
            windows.join("tests.rs"),
            "#[test] fn run() { assert_eq!(1, 1); }",
        )
        .unwrap();
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        directory
    }

    #[test]
    fn api2_freeze_requires_team_version_for_transitive_usage_constant() {
        let directory = api2_fixture();
        let root = directory.path();
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();
        let usage = root.join("crates/emp-domain/src/usage.rs");
        fs::write(usage, "pub const LIMIT: usize = 1024;\n").unwrap();
        let mut errors = Vec::new();
        check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("crates/emp-domain/src/usage.rs"));
        assert!(errors[0].contains("crates/emp-mod-team/Cargo.toml"));
    }

    #[test]
    fn api2_freeze_checks_packaging_arguments_and_hello_version_environment() {
        let directory = api2_fixture();
        let root = directory.path();
        let package = root.join(PACKAGE_SOURCE);
        fs::create_dir_all(package.parent().unwrap()).unwrap();
        let original = read(&crate::project_root(), PACKAGE_SOURCE).unwrap();
        fs::write(&package, &original).unwrap();
        commit_fixture(root);
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();
        let freeze = freeze.trim();
        let assert_rejected = |previous: &str| {
            git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
            for (before, after) in [
                (
                    r#"command.env_remove("EMP_LEGACY_CORE_VERSION")"#,
                    r#"command.env("EMP_LEGACY_CORE_VERSION", VERSION)"#,
                ),
                (
                    r#".args(["build", "--locked", "--release", "--bins"])"#,
                    r#".args(["build", "--locked", "--bins"])"#,
                ),
            ] {
                let source = original.replacen(before, after, 1);
                assert_ne!(source, original);
                fs::write(&package, source).unwrap();
                let mut errors = Vec::new();
                check_since(root, freeze, "origin/main", &mut errors).unwrap();
                assert_eq!(errors.len(), 1, "{errors:?}");
                assert!(errors[0].contains(PACKAGE_SOURCE));
                assert!(errors[0].contains("crates/emp-mod-team/Cargo.toml"));
                assert!(errors[0].contains(&format!("基线 Some(\"{previous}\")")));
            }
            fs::write(&package, &original).unwrap();
        };
        assert_rejected("0.10.2-beta");
        let team = root.join("crates/emp-mod-team/Cargo.toml");
        let team_manifest = fs::read_to_string(&team).unwrap();
        fs::write(team, team_manifest.replace("0.10.2-beta", "0.10.3-beta")).unwrap();
        let lock = root.join("Cargo.lock");
        let contents = fs::read_to_string(&lock).unwrap().replace(
            "name = \"emp-mod-team\"\nversion = \"0.10.2-beta\"",
            "name = \"emp-mod-team\"\nversion = \"0.10.3-beta\"",
        );
        fs::write(lock, contents).unwrap();
        commit_fixture(root);
        assert_rejected("0.10.3-beta");
    }

    #[test]
    fn api2_freeze_ignores_a_file_included_only_by_cfg_test() {
        let directory = api2_fixture();
        let root = directory.path();
        let test = root.join("crates/emp-files/src/private_windows/tests.rs");
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();
        fs::write(test, "#[test] fn run() { assert_eq!(2, 2); }").unwrap();
        let mut errors = Vec::new();
        check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn api2_version_must_increase_again_after_a_post_freeze_release() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let aero = root.join("modules/aero");
        fs::create_dir_all(&aero).unwrap();
        fs::write(aero.join("worker.py"), "VERSION = \"0.10.12-beta\"\n").unwrap();
        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.13-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import io\n").unwrap();
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();
        fs::write(aero.join("worker.py"), "VERSION = \"0.10.13-beta\"\n").unwrap();
        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.14-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import socket\n").unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();

        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.15-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import json\n").unwrap();
        let mut errors = Vec::new();
        check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("modules/aero/peer.py"));
        assert!(errors[0].contains("基线 Some(\"0.10.13-beta\")"));
    }

    #[test]
    fn api2_version_must_increase_against_the_merge_target_branch() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let aero = root.join("modules/aero");
        fs::create_dir_all(&aero).unwrap();
        fs::write(aero.join("worker.py"), "VERSION = \"0.10.11-beta\"\n").unwrap();
        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.12-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import os\n").unwrap();
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        fs::write(aero.join("worker.py"), "VERSION = \"0.10.12-beta\"\n").unwrap();
        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.13-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import io\n").unwrap();
        commit_fixture(root);
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();
        fs::write(aero.join("worker.py"), "VERSION = \"0.10.13-beta\"\n").unwrap();
        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.14-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import socket\n").unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/heads/structure", "HEAD"]).unwrap();

        fs::write(aero.join("worker_api3.py"), "VERSION = \"0.10.15-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import json\n").unwrap();
        let mut errors = Vec::new();
        check_since(root, freeze.trim(), "structure", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("modules/aero/peer.py"));
        assert!(errors[0].contains("基线 Some(\"0.10.13-beta\")"));
    }

    #[test]
    fn api2_freeze_checks_aero_without_origin_main() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let aero = root.join("modules/aero");
        fs::create_dir_all(&aero).unwrap();
        fs::write(aero.join("worker.py"), "VERSION = \"0.10.12-beta\"\n").unwrap();
        fs::write(aero.join("peer.py"), "import io\n").unwrap();
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        let freeze = git(root, &["rev-parse", "HEAD"]).unwrap();

        fs::write(aero.join("peer.py"), "import socket\n").unwrap();
        let mut errors = Vec::new();
        check_since(root, freeze.trim(), "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains("modules/aero/peer.py"));
        assert!(errors[0].contains("modules/aero/worker.py"));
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
