use super::*;
use emp_updater::release::module_version;
use std::collections::BTreeMap;

const AERO_BUILD: &str = include_str!("../../../modules/aero/build.py");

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
    check_since(root, &merge_target, errors)
}

fn check_since(root: &Path, merge_target: &str, errors: &mut Vec<String>) -> Result {
    check_api2_release_floor(root, errors)?;
    match git(root, &["merge-base", "HEAD", merge_target]) {
        Ok(base) => check_at(root, base.trim(), errors)?,
        Err(reason) => println!(
            "[module-version] 跳过分叉点检查：{reason}；在 CI checkout 设置 fetch-depth 为 0"
        ),
    }
    Ok(())
}

fn latest_release_tag(root: &Path, prefix: &str) -> Option<String> {
    let tags = git(root, &["tag", "--list", &format!("{prefix}*")])
        .and_then(|tags| {
            tags.lines()
                .filter_map(|tag| Some((module_version(tag.strip_prefix(prefix)?)?, tag)))
                .max()
                .map(|(_, tag)| tag.to_owned())
                .ok_or_else(|| format!("无 {prefix}* 发布标签"))
        })
        .and_then(|tag| {
            let reference = format!("refs/tags/{tag}");
            git(root, &["cat-file", "-e", &format!("{reference}^{{tree}}")])?;
            Ok(reference)
        });
    match tags {
        Ok(tag) => Some(tag),
        Err(reason) => {
            println!(
                "[module-version] 跳过 API2 发布版本下限检查：{reason}；在 CI checkout 设置 fetch-depth 为 0"
            );
            None
        }
    }
}

fn check_api2_release_floor(root: &Path, errors: &mut Vec<String>) -> Result {
    const TEAM_PREFIX: &str = "emp-mod-team-api2-v";
    let core = latest_release_tag(root, "v");
    let team = latest_release_tag(root, TEAM_PREFIX);
    for (name, tag) in [
        ("decision", &core),
        ("gateway", &core),
        ("aggregate", &core),
        ("team", &team),
    ] {
        let Some(tag) = tag else {
            continue;
        };
        let directory = format!("crates/emp-mod-{name}");
        let manifest = format!("{directory}/Cargo.toml");
        let before;
        let published = if name == "team" {
            tag.strip_prefix(&format!("refs/tags/{TEAM_PREFIX}"))
        } else {
            before = git(root, &["show", &format!("{tag}:{manifest}")])?;
            version(&before, "version")
        };
        let Some((published, minimum)) =
            published.and_then(|v| module_version(v).map(|parsed| (v, parsed)))
        else {
            return Err(format!(
                "[module-version] {tag}:{manifest}: 缺少合法的已发布模组版本"
            ));
        };
        let current = read(root, &manifest)?;
        let current = version(&current, "version");
        let Some(parsed) = current.and_then(module_version) else {
            errors.push(format!(
                "[module-version] {manifest}: 缺少合法的 API2 模组版本"
            ));
            continue;
        };
        if parsed < minimum {
            errors.push(format!(
                "[module-version] {manifest}: API2 版本 {current:?} 低于已发布版本 {published}（{tag}）"
            ));
        } else if parsed == minimum
            && (!git(
                root,
                &[
                    "diff",
                    "--name-only",
                    "--no-renames",
                    "-z",
                    tag,
                    "--",
                    &directory,
                ],
            )?
            .is_empty()
                || !git(
                    root,
                    &[
                        "ls-files",
                        "--others",
                        "--exclude-standard",
                        "-z",
                        "--",
                        &directory,
                    ],
                )?
                .is_empty())
        {
            errors.push(format!(
                "[module-version] {directory}: 源码与 {tag} 不同，API2 版本必须高于已发布版本 {published}"
            ));
        }
    }
    Ok(())
}

fn check_at(root: &Path, base: &str, errors: &mut Vec<String>) -> Result {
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
    for path in inputs {
        if path.starts_with("modules/aero/") {
            let entry = version(AERO_BUILD, "API3_ENTRY").expect("Aero API3 entry");
            modules
                .entry(("modules/aero".into(), entry, "VERSION"))
                .or_insert(path);
        } else if let Some((name, _)) = path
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
    let worker = "modules/aero/worker.py";
    if root.join(worker).is_file() {
        let (before, after) = contents(worker)?;
        let old = version(&before, "VERSION");
        let new = version(&after, "VERSION");
        let lower = old
            .and_then(module_version)
            .is_some_and(|old| new.and_then(module_version).is_none_or(|new| new < old));
        if lower || new.and_then(module_version).is_none() {
            errors.push(format!(
                "[module-version] {worker}: Aero API2 版本不能缺失或低于基线（基线 {old:?}，当前 {new:?}）"
            ));
        }
    }
    Ok(())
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
    let (section_name, key) = if key == "workspace.version" {
        ("workspace.package]", "version")
    } else {
        ("package]", key)
    };
    let mut package = key != "version";
    for line in contents.lines().map(str::trim) {
        if let Some(section) = line.strip_prefix('[') {
            package = section == section_name;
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
    fn aero_peer_changes_require_the_api3_version() {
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
        let mut errors = Vec::new();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("[module-version] modules/aero/peer.py:"));
        assert!(errors[0].contains("modules/aero/worker_api3.py"));
        write_version("worker_api3.py", "0.10.14-beta");
        errors.clear();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");

        write_version("worker.py", "0.10.0-beta");
        errors.clear();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with("[module-version] modules/aero/worker.py:"));
        write_version("worker.py", "0.10.12-beta");
        errors.clear();
        check_since(root, "origin/main", &mut errors).unwrap();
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

    const API2_FIXTURES: [&str; 4] = [
        "crates/emp-mod-decision",
        "crates/emp-mod-gateway",
        "crates/emp-mod-aggregate",
        "crates/emp-mod-team",
    ];

    fn write_manifest(root: &Path, directory: &str, version: &str) {
        fs::write(
            root.join(directory).join("Cargo.toml"),
            format!("[package]\nversion = \"{version}\"\n"),
        )
        .unwrap();
    }

    fn module_fixture() -> tempfile::TempDir {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let root = fixture.path();
        for directory in API2_FIXTURES
            .into_iter()
            .chain(["crates/emp-mod-gateway-api3"])
        {
            let source = root.join(directory).join("src");
            fs::create_dir_all(&source).unwrap();
            fs::write(source.join("main.rs"), "fn main() {}\n").unwrap();
            write_manifest(root, directory, "0.10.2-beta");
        }
        let sdk = root.join("crates/emp-modules/src");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(sdk.join("lib.rs"), "pub const LIMIT: usize = 1;\n").unwrap();
        git(root, &["init"]).unwrap();
        commit_fixture(root);
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        fixture
    }

    fn tagged_module_fixture() -> tempfile::TempDir {
        let fixture = module_fixture();
        let root = fixture.path();
        git(root, &["tag", "v0.15.9"]).unwrap();
        git(root, &["tag", "emp-mod-team-api2-v0.10.2-beta"]).unwrap();
        for directory in &API2_FIXTURES[..3] {
            write_manifest(root, directory, "0.10.10-beta");
        }
        commit_fixture(root);
        git(root, &["tag", "v0.15.10"]).unwrap();
        write_manifest(root, "crates/emp-mod-team", "0.10.10-beta");
        commit_fixture(root);
        git(root, &["tag", "emp-mod-team-api2-v0.10.10-beta"]).unwrap();
        git(root, &["update-ref", "refs/remotes/origin/main", "HEAD"]).unwrap();
        fixture
    }

    #[test]
    fn api2_shared_sdk_changes_do_not_require_a_bump() {
        let fixture = tagged_module_fixture();
        let root = fixture.path();
        fs::write(
            root.join("crates/emp-modules/src/lib.rs"),
            "pub const LIMIT: usize = 2;\n",
        )
        .unwrap();
        let mut errors = Vec::new();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn api2_rejects_versions_below_the_latest_release() {
        let fixture = tagged_module_fixture();
        let root = fixture.path();
        for directory in API2_FIXTURES {
            write_manifest(root, directory, "0.10.9-beta");
        }
        let mut errors = Vec::new();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), API2_FIXTURES.len(), "{errors:?}");
        for directory in API2_FIXTURES {
            assert!(
                errors.iter().any(|error| error.contains(directory)
                    && error.contains("低于已发布版本 0.10.10-beta")),
                "{errors:?}"
            );
        }
    }

    #[test]
    fn api2_equal_versions_require_matching_source() {
        let fixture = tagged_module_fixture();
        let root = fixture.path();
        let mut errors = Vec::new();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");

        let gateway = "crates/emp-mod-gateway";
        let team = "crates/emp-mod-team";
        fs::write(
            root.join(gateway).join("src/main.rs"),
            "fn main() { run(); }\n",
        )
        .unwrap();
        fs::write(root.join(team).join("src/new.rs"), "pub fn run() {}\n").unwrap();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        for directory in [gateway, team] {
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains(directory) && error.contains("源码与")),
                "{errors:?}"
            );
            write_manifest(root, directory, "0.10.11-beta");
        }
        errors.clear();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn api2_skips_the_release_floor_without_tags() {
        let fixture = module_fixture();
        let root = fixture.path();
        write_manifest(root, "crates/emp-mod-gateway", "0.10.1-beta");
        let mut errors = Vec::new();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn api3_source_changes_still_require_a_bump() {
        let fixture = module_fixture();
        let root = fixture.path();
        let gateway = "crates/emp-mod-gateway-api3";
        let source = format!("{gateway}/src/main.rs");
        fs::write(root.join(&source), "fn main() { run(); }\n").unwrap();
        let mut errors = Vec::new();
        check_since(root, "origin/main", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(&source));
        assert!(errors[0].contains("改源码必须同时升版本"));
        write_manifest(root, gateway, "0.10.3-beta");
        errors.clear();
        check_since(root, "origin/main", &mut errors).unwrap();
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
