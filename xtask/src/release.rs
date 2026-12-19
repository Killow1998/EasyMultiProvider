//! Release gates: the complete asset set must match the source version and
//! its checksums, and the GitHub release notes come from CHANGELOG.md.
use crate::{Result, VERSION, project_root, sha256_file};
use emp_modules::{
    Module,
    handshake::{
        AERO_LEGACY_PAIRS_MINOR, Capabilities, check_required_capabilities, required_capabilities,
    },
    manifest::{ApiRequirement, HOST_API_V3, HostApi, ModuleManifest},
};
use emp_updater::release::{MODULE_COMPAT, api3_asset, api3_channel};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

const PRIMARY_ARTIFACTS: [&str; 14] = [
    "EMP.exe",
    "EMP.zip",
    "EMP-linux-x86_64",
    "EMP-linux-x86_64.tar.gz",
    "EMP-linux-x86_64-install.sh",
    "EMP-linux-arm64",
    "EMP-linux-arm64.tar.gz",
    "EMP-linux-arm64-install.sh",
    "EMP-macos-x86_64",
    "EMP-macos-x86_64.tar.gz",
    "EMP-macos-x86_64.dmg",
    "EMP-macos-arm64",
    "EMP-macos-arm64.tar.gz",
    "EMP-macos-arm64.dmg",
];

/// Public downloads include archive checksum sidecars required by the Linux installer.
const PUBLIC_ARTIFACTS: [&str; 9] = [
    "EMP-linux-x86_64-install.sh",
    "EMP-linux-x86_64.tar.gz",
    "EMP-linux-x86_64.tar.gz.sha256",
    "EMP-linux-arm64-install.sh",
    "EMP-linux-arm64.tar.gz",
    "EMP-linux-arm64.tar.gz.sha256",
    "EMP-macos-arm64.dmg",
    "EMP-macos-x86_64.dmg",
    "EMP.exe",
];

/// Core hosts API3 only; Cores from the dual-protocol release see that API2
/// is gone and leave API2-only modules for this Core to migrate.
const CORE_HOST_APIS: [HostApi; 1] = [HOST_API_V3];
const PLATFORMS: [(&str, &str); 5] = [
    ("windows", "x86_64"),
    ("linux", "x86_64"),
    ("linux", "aarch64"),
    ("macos", "x86_64"),
    ("macos", "aarch64"),
];

pub(crate) fn server_asset(os: &str, arch: &str) -> String {
    let suffix = if os == "windows" { ".exe" } else { "" };
    let arch = if arch == "aarch64" { "arm64" } else { arch };
    format!("empt-server-{os}-{arch}{suffix}")
}

pub(crate) fn server_version(root: &Path) -> Result<String> {
    let path = root.join("crates/empt-server/Cargo.toml");
    let manifest =
        fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    crate::check::modules::version(&manifest, "version")
        .filter(|v| emp_updater::release::module_version(v).is_some())
        .map(str::to_owned)
        .ok_or_else(|| "invalid empt-server version".into())
}

fn module_artifacts() -> impl Iterator<Item = String> {
    PLATFORMS.into_iter().flat_map(|(os, arch)| {
        crate::api2::STANDARD.map(|module| crate::api2::asset_for(module, os, arch))
    })
}

const API2_FREEZE: &str = "packaging/api2-freeze.json";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FrozenApi2 {
    pub(crate) commit: String,
    assets: BTreeMap<String, Api2Reference>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Api2Reference {
    Pending,
    Ready { sha256: String, size: u64 },
}

impl Api2Reference {
    fn verify(&self, name: &str, path: &Path, digest: &str) -> Result {
        match self {
            Self::Pending => Err(format!(
                "{API2_FREEZE}: {name} is pending; generate the frozen API2 reference digests first"
            )),
            Self::Ready { sha256, size } if sha256 != digest || *size != asset_size(path)? => Err(
                format!("frozen API2 reference mismatch: {name} ({API2_FREEZE})"),
            ),
            Self::Ready { .. } => Ok(()),
        }
    }
}

impl FrozenApi2 {
    pub(crate) fn fetch(&self, tag: &str, module: Module, directory: &Path) -> Result<PathBuf> {
        let name = crate::api2::asset(module);
        let path = directory.join(&name);
        download_release_asset(tag, &name, &path)?;
        self.assets[&name].verify(&name, &path, &sha256_file(&path)?)?;
        Ok(path)
    }

    pub(crate) fn read(root: &Path) -> Result<Self> {
        let input: Self = read_json(&root.join(API2_FREEZE))?;
        if input.commit.len() != 40 || !input.commit.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return Err(format!(
                "{API2_FREEZE}: expected a full 40-character Git commit SHA"
            ));
        }
        if input.assets.len() > module_artifacts().count() {
            return Err(format!("{API2_FREEZE}: unexpected API2 references"));
        }
        for name in module_artifacts() {
            if !input.assets.contains_key(&name) {
                return Err(format!("{API2_FREEZE}: missing API2 reference for {name}"));
            }
        }
        Ok(input)
    }
}

pub(crate) const AERO_HOST_API: ApiRequirement = ApiRequirement {
    major: 3,
    min_minor: AERO_LEGACY_PAIRS_MINOR,
};

pub(crate) struct FrozenAero {
    pub(crate) version: &'static str,
    api: u8,
    name: &'static str,
    pub(crate) sha256: &'static str,
}

pub(crate) const AERO_API3_BASELINE: FrozenAero = FrozenAero {
    version: "0.10.23-beta",
    api: 3,
    name: "EMP-mod-aero-api3-linux-x86_64",
    sha256: "0cf091241aced527f7ed4709bd463d02be089e7579b903b5429b8b5f6771e136",
};

fn download_release_asset(tag: &str, name: &str, destination: &Path) -> Result {
    let url =
        format!("https://github.com/Killow1998/EasyMultiProvider/releases/download/{tag}/{name}");
    crate::run_command(
        std::process::Command::new("curl")
            .args([
                "--fail",
                "--location",
                "--silent",
                "--show-error",
                "--output",
            ])
            .arg(destination)
            .arg(url),
    )
}

impl FrozenAero {
    pub(crate) fn resolve(&self, output: &Path, supplied: Option<&str>) -> Result<PathBuf> {
        if !cfg!(all(target_os = "linux", target_arch = "x86_64")) {
            return Err("frozen Aero comparisons require Linux x86_64".into());
        }
        if let Some(path) = supplied {
            let path = crate::physical(Path::new(path))?;
            self.verify(&path)?;
            return Ok(path);
        }
        let staging = crate::temporary_directory("emp-frozen-aero-")?;
        let candidate = staging.path().join(self.name);
        let tag = format!("emp-mod-aero-api{}-v{}", self.api, self.version);
        download_release_asset(&tag, self.name, &candidate)?;
        self.verify(&candidate)?;
        fs::create_dir_all(output).map_err(|error| format!("{}: {error}", output.display()))?;
        let path = output.join(self.name);
        crate::copy(&candidate, &path)?;
        crate::make_executable(&path)?;
        crate::package::write_checksum_with_digest(&path, self.sha256)?;
        crate::physical(&path)
    }

    fn verify(&self, path: &Path) -> Result {
        let actual = sha256_file(path)?;
        if actual != self.sha256 {
            return Err(format!(
                "{}: frozen Aero API{} {} SHA256 mismatch: expected {}, got {actual}",
                path.display(),
                self.api,
                self.version,
                self.sha256
            ));
        }
        Ok(())
    }
}

pub(crate) fn api3_version(root: &Path, module: Module) -> Result<String> {
    use emp_updater::release::module_version;

    let path = root.join(format!("crates/emp-mod-{}-api3/Cargo.toml", module.id()));
    let source =
        fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    let version = crate::check::modules::version(&source, "version")
        .filter(|version| module_version(version).is_some())
        .ok_or_else(|| format!("{}: invalid API3 module version", path.display()))?;
    if module == Module::Aero
        && module_version(version) <= module_version(AERO_API3_BASELINE.version)
    {
        return Err(format!(
            "{}: Aero version must be newer than {}",
            path.display(),
            AERO_API3_BASELINE.version
        ));
    }
    Ok(version.to_owned())
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModuleAsset {
    id: String,
    module_version: String,
    host_api: ApiRequirement,
    capabilities: Capabilities,
    os: String,
    arch: String,
    name: String,
    size: u64,
    pub(crate) sha256: String,
}

impl ModuleAsset {
    pub(crate) fn from_probe(
        asset: &Path,
        name: &str,
        os: &str,
        arch: &str,
        manifest: ModuleManifest,
        capabilities: Capabilities,
    ) -> Result<Self> {
        Ok(Self {
            id: manifest.id,
            module_version: manifest.module_version,
            host_api: manifest.host_api,
            capabilities,
            os: os.into(),
            arch: arch.into(),
            name: name.into(),
            size: asset_size(asset)?,
            sha256: sha256_file(asset)?,
        })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Compatibility {
    schema: u8,
    release_tag: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    core_host_apis: Option<[HostApi; 1]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    core_required_capabilities: Option<BTreeMap<String, Capabilities>>,
    assets: Vec<ModuleAsset>,
}

fn core_required_capabilities(core: bool) -> Option<BTreeMap<String, Capabilities>> {
    core.then(|| {
        Module::ALL
            .into_iter()
            .map(|module| {
                let id = module.id();
                let requirements = required_capabilities(id)
                    .iter()
                    .map(|&(name, version)| (name.to_owned(), version))
                    .collect();
                (id.to_owned(), requirements)
            })
            .collect()
    })
}

struct ReleaseAssets {
    core: bool,
    team_server: bool,
    frozen_api2: Option<FrozenApi2>,
    modules: BTreeMap<String, (Module, String, &'static str, &'static str)>,
}

impl ReleaseAssets {
    fn for_tag(root: &Path, tag: &str, version: &str) -> Result<Self> {
        let core = tag == format!("v{version}");
        let team_server = tag.starts_with("empt-server-v")
            && tag == format!("empt-server-v{}", server_version(root)?);
        let mut modules = BTreeMap::new();
        for module in Module::ALL {
            let prefix = api3_channel(module.id());
            if core || tag.starts_with(&prefix) {
                let version = api3_version(root, module)?;
                if !core && tag != format!("{prefix}{version}") {
                    return Err(format!(
                        "release tag {tag:?} does not match source version {version}"
                    ));
                }
                for (os, arch) in PLATFORMS {
                    modules.insert(
                        api3_asset(module.id(), os, arch),
                        (module, version.clone(), os, arch),
                    );
                }
            }
        }
        if modules.is_empty() && !team_server {
            return Err(format!(
                "release tag {tag:?} does not match source version \"v{version}\" or a supported module or server tag"
            ));
        }
        Ok(Self {
            core,
            team_server,
            frozen_api2: core.then(|| FrozenApi2::read(root)).transpose()?,
            modules,
        })
    }

    fn standalone_binaries(&self) -> impl Iterator<Item = String> + '_ {
        self.modules.keys().cloned().chain(
            PLATFORMS
                .into_iter()
                .filter(|_| self.team_server)
                .map(|(os, arch)| server_asset(os, arch)),
        )
    }

    fn binaries(&self) -> impl Iterator<Item = String> + '_ {
        PRIMARY_ARTIFACTS
            .into_iter()
            .map(str::to_owned)
            .chain(module_artifacts())
            .filter(|_| self.core)
            .chain(self.standalone_binaries())
    }

    fn public_files(&self) -> impl Iterator<Item = String> + '_ {
        PUBLIC_ARTIFACTS
            .into_iter()
            .map(str::to_owned)
            .chain(module_artifacts())
            .filter(|_| self.core)
            .chain(
                self.standalone_binaries()
                    .flat_map(|name| [name.clone(), format!("{name}.sha256")]),
            )
            .chain((!self.team_server).then(|| MODULE_COMPAT.to_owned()))
    }
}

fn asset_size(path: &Path) -> Result<u64> {
    fs::metadata(path)
        .map(|metadata| metadata.len())
        .map_err(|error| format!("{}: {error}", path.display()))
}

fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn write_json(path: &Path, value: &impl Serialize) -> Result {
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| error.to_string())?;
    fs::write(path, bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn matrix_files(matrix: &Path) -> Result<BTreeMap<String, PathBuf>> {
    let mut files = BTreeMap::new();
    for platform in
        fs::read_dir(matrix).map_err(|error| format!("{}: {error}", matrix.display()))?
    {
        for entry in fs::read_dir(platform.map_err(|error| error.to_string())?.path())
            .map_err(|error| error.to_string())?
        {
            let entry = entry.map_err(|error| error.to_string())?;
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(previous) = files.insert(name.clone(), path.clone()) {
                return Err(format!(
                    "duplicate release asset {name}: {} and {}",
                    previous.display(),
                    path.display()
                ));
            }
        }
    }
    Ok(files)
}

fn merge_matrix(
    tag: &str,
    matrix: &Path,
    output: &Path,
    release: &ReleaseAssets,
    manifest: Option<&Path>,
) -> Result {
    let mut files = matrix_files(matrix)?;
    let mut assets = Vec::new();
    for name in release.modules.keys() {
        let report = format!("{name}.probe.json");
        let path = files
            .remove(&report)
            .ok_or_else(|| format!("missing package probe: {report}"))?;
        let asset: ModuleAsset = read_json(&path)?;
        if asset.name != *name {
            return Err(format!("package probe filename mismatch: {report}"));
        }
        assets.push(asset);
    }
    if files.contains_key(MODULE_COMPAT) {
        return Err(format!("unexpected matrix asset: {MODULE_COMPAT}"));
    }
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let staging = tempfile::Builder::new()
        .prefix(".emp-release-")
        .tempdir_in(parent)
        .map_err(|error| format!("{}: {error}", parent.display()))?;
    let staged = staging.path().join("assets");
    fs::create_dir(&staged).map_err(|error| format!("{}: {error}", staged.display()))?;
    for (name, path) in files {
        crate::copy(&path, &staged.join(name))?;
    }
    write_json(
        &staged.join(MODULE_COMPAT),
        &Compatibility {
            schema: 1,
            release_tag: tag.into(),
            core_host_apis: release.core.then_some(CORE_HOST_APIS),
            core_required_capabilities: core_required_capabilities(release.core),
            assets,
        },
    )?;
    validate_assets(tag, &staged, release)
        .map_err(|error| format!("release validation failed: {error}"))?;
    if output.exists() {
        return Err(format!(
            "{}: output directory already exists",
            output.display()
        ));
    }
    fs::rename(&staged, output).map_err(|error| format!("{}: {error}", output.display()))?;
    if let Err(error) = write_public_manifest(output, release, manifest) {
        fs::rename(output, &staged)
            .map_err(|rollback| format!("{error}; restore {}: {rollback}", output.display()))?;
        return Err(error);
    }
    Ok(())
}

fn write_public_manifest(
    artifacts: &Path,
    release: &ReleaseAssets,
    manifest: Option<&Path>,
) -> Result {
    let Some(manifest) = manifest else {
        return Ok(());
    };
    let lines: String = release
        .public_files()
        .map(|name| format!("{}\n", artifacts.join(name).display()))
        .collect();
    fs::write(manifest, lines).map_err(|error| format!("write {}: {error}", manifest.display()))
}

pub fn validate_command(args: &[String]) -> Result {
    let usage = || {
        "usage: cargo xtask validate-release --tag TAG --artifacts DIR [--matrix DIR] [--public-manifest FILE]"
            .to_owned()
    };
    let (mut tag, mut artifacts, mut matrix, mut manifest) = (None, None, None, None);
    let mut args = args.iter();
    while let Some(flag) = args.next() {
        let value = args.next().ok_or_else(usage)?;
        match flag.as_str() {
            "--tag" => tag = Some(value.clone()),
            "--artifacts" => artifacts = Some(PathBuf::from(value)),
            "--matrix" => matrix = Some(PathBuf::from(value)),
            "--public-manifest" => manifest = Some(PathBuf::from(value)),
            _ => return Err(usage()),
        }
    }
    let (tag, artifacts) = tag.zip(artifacts).ok_or_else(usage)?;
    let release = ReleaseAssets::for_tag(&project_root(), &tag, VERSION)?;
    if let Some(matrix) = matrix {
        merge_matrix(&tag, &matrix, &artifacts, &release, manifest.as_deref())?;
    } else {
        validate_assets(&tag, &artifacts, &release)
            .map_err(|error| format!("release validation failed: {error}"))?;
        write_public_manifest(&artifacts, &release, manifest.as_deref())?;
    }
    println!(
        "release assets verified: {} files; {} public downloads for {tag}",
        release.binaries().count() * 2 + 1,
        release.public_files().count()
    );
    Ok(())
}

fn validate_assets(tag: &str, artifacts: &Path, release: &ReleaseAssets) -> Result {
    let entries = fs::read_dir(artifacts)
        .map_err(|_| format!("artifact directory does not exist: {}", artifacts.display()))?;
    let mut actual = BTreeSet::new();
    for entry in entries {
        let entry = entry.map_err(|error| error.to_string())?;
        actual.insert(entry.file_name().to_string_lossy().into_owned());
    }
    let expected: BTreeSet<String> = release
        .binaries()
        .flat_map(|name| [format!("{name}.sha256"), name])
        .chain([MODULE_COMPAT.to_owned()])
        .collect();
    if actual != expected {
        let list = |names: Vec<&String>| {
            if names.is_empty() {
                "none".to_owned()
            } else {
                names.into_iter().cloned().collect::<Vec<_>>().join(", ")
            }
        };
        return Err(format!(
            "release manifest mismatch; missing: {}; unexpected: {}",
            list(expected.difference(&actual).collect()),
            list(actual.difference(&expected).collect())
        ));
    }
    let compatibility: Compatibility = read_json(&artifacts.join(MODULE_COMPAT))?;
    if compatibility.schema != 1
        || compatibility.release_tag != tag
        || compatibility.core_host_apis != release.core.then_some(CORE_HOST_APIS)
        || compatibility.core_required_capabilities != core_required_capabilities(release.core)
    {
        return Err(format!("invalid compatibility manifest for {tag}"));
    }
    let mut records = BTreeMap::new();
    for asset in compatibility.assets {
        let name = asset.name.clone();
        if records.insert(name.clone(), asset).is_some() {
            return Err(format!("duplicate compatibility record: {name}"));
        }
    }
    if !records.keys().eq(release.modules.keys()) {
        return Err("compatibility records do not match the API3 asset set".into());
    }
    for name in release.binaries() {
        let sidecar = format!("{name}.sha256");
        let text = fs::read_to_string(artifacts.join(&sidecar))
            .map_err(|error| format!("{sidecar}: {error}"))?;
        let Some((digest, recorded)) = text.trim().split_once(char::is_whitespace) else {
            return Err(format!("invalid checksum sidecar: {sidecar}"));
        };
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(format!("invalid checksum digest: {sidecar}"));
        }
        if recorded.trim() != name {
            return Err(format!("checksum filename mismatch in {sidecar}"));
        }
        let path = artifacts.join(&name);
        if sha256_file(&path)? != digest {
            return Err(format!("checksum mismatch: {name}"));
        }
        if let Some(reference) = release
            .frozen_api2
            .as_ref()
            .and_then(|input| input.assets.get(&name))
        {
            reference.verify(&name, &path, digest)?;
        }
        if let Some((module, version, os, arch)) = release.modules.get(&name) {
            let asset = &records[&name];
            if asset.id != module.id()
                || asset.module_version != *version
                || !asset.host_api.accepts(HOST_API_V3)
                || (*module == Module::Aero && asset.host_api != AERO_HOST_API)
                || asset.os != *os
                || asset.arch != *arch
                || asset.size != asset_size(&path)?
                || asset.sha256 != digest
            {
                return Err(format!("API3 package probe mismatch: {name}"));
            }
            check_required_capabilities(module.id(), &asset.capabilities)
                .map_err(|error| format!("API3 package probe mismatch: {name}: {error}"))?;
        }
    }
    Ok(())
}

pub fn notes_command(args: &[String]) -> Result {
    let [tag] = args else {
        return Err("usage: cargo xtask release-notes TAG".to_owned());
    };
    let changelog = fs::read_to_string(project_root().join("CHANGELOG.md"))
        .map_err(|error| error.to_string())?;
    println!("{}", release_notes(&changelog, tag)?);
    Ok(())
}

fn release_notes<'a>(changelog: &'a str, tag: &str) -> Result<&'a str> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    let heading = format!("## {version} (");
    let start = changelog
        .match_indices(&heading)
        .find(|(index, _)| *index == 0 || changelog[..*index].ends_with('\n'))
        .and_then(|(index, _)| changelog[index..].find('\n').map(|end| index + end + 1));
    let section = start.map(|start| {
        let rest = &changelog[start..];
        let end = rest.find("\n## ").map_or(rest.len(), |end| end + 1);
        rest[..end].trim()
    });
    section
        .filter(|section| !section.is_empty())
        .ok_or_else(|| format!("Missing release notes for {tag}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use sha2::Digest;

    const CHANGELOG: &str = "# Changelog\n\n## Unreleased\n\n- next\n\n## 0.12.2 (2026-09-28)\n\n- first\n- second\n\n## 0.12.1 (2026-09-25)\n\n- older\n";

    #[test]
    fn release_notes_take_only_the_tagged_section() {
        assert_eq!(
            release_notes(CHANGELOG, "v0.12.2").unwrap(),
            "- first\n- second"
        );
        assert_eq!(release_notes(CHANGELOG, "v0.12.1").unwrap(), "- older");
        assert!(release_notes(CHANGELOG, "v0.12.3").is_err());
        assert!(release_notes("## 0.1.0 (x)\n\n## 0.0.9 (y)\n- z\n", "v0.1.0").is_err());
    }

    fn complete_set(directory: &Path, release: &ReleaseAssets) -> Vec<ModuleAsset> {
        let mut assets = Vec::new();
        for name in release.binaries() {
            let path = directory.join(&name);
            fs::write(&path, &name).unwrap();
            fs::write(
                directory.join(format!("{name}.sha256")),
                format!("{}  {name}\n", sha256_file(&path).unwrap()),
            )
            .unwrap();
            if let Some((module, version, os, arch)) = release.modules.get(&name) {
                let manifest = ModuleManifest {
                    id: module.id().into(),
                    module_version: version.clone(),
                    host_api: if *module == Module::Aero {
                        AERO_HOST_API
                    } else {
                        ApiRequirement {
                            major: 3,
                            min_minor: 0,
                        }
                    },
                    contributions: vec![],
                };
                let capabilities = required_capabilities(module.id())
                    .iter()
                    .map(|&(name, version)| (name.to_owned(), version))
                    .chain([("diagnostics".into(), 1)])
                    .collect();
                assets.push(
                    ModuleAsset::from_probe(&path, &name, os, arch, manifest, capabilities)
                        .unwrap(),
                );
            }
        }
        assets
    }

    fn write_compatibility(
        directory: &Path,
        tag: &str,
        release: &ReleaseAssets,
        assets: Vec<ModuleAsset>,
    ) {
        write_json(
            &directory.join(MODULE_COMPAT),
            &Compatibility {
                schema: 1,
                release_tag: tag.into(),
                core_host_apis: release.core.then_some(CORE_HOST_APIS),
                core_required_capabilities: core_required_capabilities(release.core),
                assets,
            },
        )
        .unwrap();
    }

    fn with_fixture_references(mut release: ReleaseAssets) -> ReleaseAssets {
        let input = release.frozen_api2.as_mut().unwrap();
        for (name, reference) in &mut input.assets {
            *reference = Api2Reference::Ready {
                sha256: format!("{:x}", sha2::Sha256::digest(name.as_bytes())),
                size: name.len() as u64,
            };
        }
        release
    }

    fn complete_core_set(directory: &Path) -> ReleaseAssets {
        let release = with_fixture_references(
            ReleaseAssets::for_tag(&project_root(), "v0.12.2", "0.12.2").unwrap(),
        );
        write_compatibility(
            directory,
            "v0.12.2",
            &release,
            complete_set(directory, &release),
        );
        release
    }

    fn validate(tag: &str, directory: &Path, version: &str) -> Result {
        let release = ReleaseAssets::for_tag(&project_root(), tag, version)?;
        validate_assets(tag, directory, &release)
    }

    #[test]
    fn validation_accepts_a_complete_matching_set() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let release = complete_core_set(directory.path());
        validate_assets("v0.12.2", directory.path(), &release).unwrap();
    }

    #[test]
    fn core_tag_rejects_pending_api2_reference() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let tag = "v0.12.2";
        let mut release = complete_core_set(root);
        let name = crate::api2::asset_for(Module::Gateway, "linux", "x86_64");
        release
            .frozen_api2
            .as_mut()
            .unwrap()
            .assets
            .insert(name, Api2Reference::Pending);
        assert!(
            validate_assets(tag, root, &release)
                .unwrap_err()
                .contains("generate the frozen API2 reference digests")
        );
    }

    #[test]
    fn core_tag_rejects_api2_with_new_sidecar_for_changed_bytes() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let tag = "v0.12.2";
        let release = complete_core_set(root);
        let name = crate::api2::asset_for(Module::Gateway, "linux", "x86_64");
        let asset = root.join(&name);
        fs::write(&asset, vec![b'x'; name.len()]).unwrap();
        fs::write(
            asset.with_added_extension("sha256"),
            format!("{}  {name}\n", sha256_file(&asset).unwrap()),
        )
        .unwrap();
        assert!(
            validate_assets(tag, root, &release)
                .unwrap_err()
                .contains(&format!("frozen API2 reference mismatch: {name}"))
        );
    }

    #[test]
    fn validation_fails_closed() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let release = complete_core_set(directory.path());
        assert!(
            validate("v0.12.1", directory.path(), "0.12.2")
                .unwrap_err()
                .contains("does not match")
        );

        fs::write(directory.path().join("EMP.exe"), "tampered").unwrap();
        assert!(
            validate_assets("v0.12.2", directory.path(), &release)
                .unwrap_err()
                .contains("checksum mismatch")
        );

        complete_core_set(directory.path());
        fs::write(directory.path().join("extra.txt"), "").unwrap();
        assert!(
            validate_assets("v0.12.2", directory.path(), &release)
                .unwrap_err()
                .contains("unexpected: extra.txt")
        );

        fs::remove_file(directory.path().join("extra.txt")).unwrap();
        fs::remove_file(directory.path().join("EMP.zip.sha256")).unwrap();
        assert!(
            validate_assets("v0.12.2", directory.path(), &release)
                .unwrap_err()
                .contains("missing: EMP.zip.sha256")
        );
    }

    #[test]
    fn core_matrix_generates_compatibility_from_package_probes() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let matrix = directory.path().join("matrix");
        let platform = matrix.join("native");
        fs::create_dir_all(&platform).unwrap();
        let tag = "v0.12.2";
        let release = with_fixture_references(
            ReleaseAssets::for_tag(&project_root(), tag, "0.12.2").unwrap(),
        );
        for probe in complete_set(&platform, &release) {
            write_json(&platform.join(format!("{}.probe.json", probe.name)), &probe).unwrap();
        }
        let output = directory.path().join("release");
        merge_matrix(tag, &matrix, &output, &release, None).unwrap();
        validate_assets(tag, &output, &release).unwrap();

        let manifest: serde_json::Value = read_json(&output.join(MODULE_COMPAT)).unwrap();
        assert_eq!(manifest["schema"], 1);
        assert_eq!(manifest["release_tag"], tag);
        assert_eq!(
            manifest["core_host_apis"],
            serde_json::json!([{"major": 3, "minor": 1}])
        );
        let assets = manifest["assets"].as_array().unwrap();
        assert_eq!(
            manifest["core_required_capabilities"],
            serde_json::json!({
                "team":{"lifecycle":1,"team_operations":2,"team_notice":1},
                "aero":{"lifecycle":1,"aero_catalog":1,"aero_history":1},
                "decision":{"lifecycle":1},
                "gateway":{"lifecycle":1},
                "aggregate":{"lifecycle":1},
            })
        );
        assert_eq!(assets.len(), 25);
        let name = "EMP-mod-team-api3-windows-x86_64.exe";
        let asset = output.join(name);
        let team = assets.iter().find(|record| record["name"] == name).unwrap();
        assert_eq!(
            *team,
            serde_json::json!({
                "id": "team",
                "module_version": api3_version(&project_root(), Module::Team).unwrap(),
                "host_api": {"major": 3, "min_minor": 0},
                "capabilities": {"lifecycle":1, "team_operations":2, "team_notice":1, "diagnostics":1},
                "os": "windows",
                "arch": "x86_64",
                "name": name,
                "size": fs::metadata(&asset).unwrap().len(),
                "sha256": sha256_file(&asset).unwrap(),
            })
        );
        assert!(
            release
                .public_files()
                .any(|name| name == "EMP-mod-team-api3-windows-x86_64.exe.sha256")
        );
        assert!(release.public_files().any(|name| name == MODULE_COMPAT));
    }

    #[test]
    fn matrix_rejects_duplicate_assets_before_copying() {
        let matrix = emp_test_support::fixture_dir().unwrap();
        let other = emp_test_support::fixture_dir().unwrap();
        let output = other.path().join("output");
        let name = "EMP-mod-team-api3-windows-x86_64.exe";
        for platform in ["windows", "extra"] {
            let platform = matrix.path().join(platform);
            fs::create_dir(&platform).unwrap();
            fs::write(platform.join(name), "").unwrap();
        }
        let release = ReleaseAssets::for_tag(&project_root(), "v0.12.2", "0.12.2").unwrap();
        assert!(
            merge_matrix("v0.12.2", matrix.path(), &output, &release, None)
                .unwrap_err()
                .contains("duplicate release asset")
        );
        assert!(!output.exists());
    }

    #[test]
    fn standalone_team_server_is_not_the_frozen_core_payload() {
        let root = project_root();
        let tag = format!("empt-server-v{}", server_version(&root).unwrap());
        let release = ReleaseAssets::for_tag(&root, &tag, VERSION).unwrap();
        let directory = emp_test_support::fixture_dir().unwrap();
        let assets = complete_set(directory.path(), &release);
        write_compatibility(directory.path(), &tag, &release, assets);
        validate_assets(&tag, directory.path(), &release).unwrap();
        assert_eq!(release.public_files().count(), 2 * PLATFORMS.len());
        assert!(
            release
                .public_files()
                .all(|asset| asset.starts_with("empt-server-"))
        );
        let old_tag = "emp-mod-team-api2-v0.10.14-beta";
        assert!(ReleaseAssets::for_tag(&root, old_tag, VERSION).is_err());
        assert!(ReleaseAssets::for_tag(&root, &format!("{tag}.wrong"), VERSION).is_err());
    }

    #[test]
    fn matrix_can_retry_to_the_same_output_after_a_checksum_failure() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let matrix = directory.path().join("matrix");
        let platform = matrix.join("native");
        fs::create_dir_all(&platform).unwrap();
        let tag = format!(
            "emp-mod-team-api3-v{}",
            api3_version(&project_root(), Module::Team).unwrap()
        );
        let release = ReleaseAssets::for_tag(&project_root(), &tag, VERSION).unwrap();
        for probe in complete_set(&platform, &release) {
            write_json(&platform.join(format!("{}.probe.json", probe.name)), &probe).unwrap();
        }
        let output = directory.path().join("output");
        let args = [
            "--tag".into(),
            tag,
            "--matrix".into(),
            matrix.to_str().unwrap().into(),
            "--artifacts".into(),
            output.to_str().unwrap().into(),
        ];
        let name = "EMP-mod-team-api3-windows-x86_64.exe";
        let asset = platform.join(name);
        let original = fs::read(&asset).unwrap();
        fs::write(&asset, "tampered").unwrap();
        assert!(
            validate_command(&args)
                .unwrap_err()
                .contains(&format!("checksum mismatch: {name}"))
        );
        assert!(!output.exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        fs::write(&asset, &original).unwrap();
        validate_command(&args).unwrap();
        assert_eq!(fs::read(output.join(name)).unwrap(), original);
    }

    #[test]
    fn matrix_can_retry_after_public_manifest_delivery_fails() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let matrix = directory.path().join("matrix");
        let platform = matrix.join("native");
        fs::create_dir_all(&platform).unwrap();
        let tag = format!(
            "emp-mod-aero-api3-v{}",
            api3_version(&project_root(), Module::Aero).unwrap()
        );
        let release = ReleaseAssets::for_tag(&project_root(), &tag, VERSION).unwrap();
        for probe in complete_set(&platform, &release) {
            write_json(&platform.join(format!("{}.probe.json", probe.name)), &probe).unwrap();
        }
        let output = directory.path().join("output");
        let parent = directory.path().join("missing");
        let manifest = parent.join("public.txt");
        let args = [
            "--tag".into(),
            tag,
            "--matrix".into(),
            matrix.to_str().unwrap().into(),
            "--artifacts".into(),
            output.to_str().unwrap().into(),
            "--public-manifest".into(),
            manifest.to_str().unwrap().into(),
        ];
        assert!(validate_command(&args).unwrap_err().contains("public.txt"));
        assert!(!output.exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);

        fs::create_dir(&parent).unwrap();
        validate_command(&args).unwrap();
        let paths = fs::read_to_string(&manifest).unwrap();
        assert_eq!(
            paths.lines().map(PathBuf::from).collect::<Vec<_>>(),
            release
                .public_files()
                .map(|name| output.join(name))
                .collect::<Vec<_>>(),
        );
        assert_eq!(fs::read_dir(&output).unwrap().count(), 11);
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 1);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::remove_dir_all(&output).unwrap();
            fs::set_permissions(&manifest, fs::Permissions::from_mode(0o640)).unwrap();
            validate_command(&args).unwrap();
            let mode = fs::metadata(&manifest).unwrap().permissions().mode();
            assert_eq!(
                mode & 0o777,
                0o640,
                "existing upload list keeps its group access"
            );
        }
    }

    #[test]
    fn frozen_aero_rejects_replaced_bytes_even_with_a_matching_sidecar() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let asset = fixture.path().join(AERO_API3_BASELINE.name);
        fs::write(&asset, b"not the official release").unwrap();
        crate::package::write_checksum_with_digest(&asset, &sha256_file(&asset).unwrap()).unwrap();
        let error = AERO_API3_BASELINE.verify(&asset).unwrap_err();
        assert!(error.contains("SHA256 mismatch"), "{error}");
        assert!(error.contains(AERO_API3_BASELINE.sha256), "{error}");
    }

    #[test]
    fn aero_release_version_comes_from_the_manifest_and_exceeds_the_baseline() {
        let fixture = emp_test_support::fixture_dir().unwrap();
        let aero = fixture.path().join("crates/emp-mod-aero-api3");
        fs::create_dir_all(&aero).unwrap();
        let manifest = aero.join("Cargo.toml");
        fs::write(&manifest, "[package]\nversion = \"0.10.23-beta\"\n").unwrap();
        let error = api3_version(fixture.path(), Module::Aero).unwrap_err();
        assert!(error.contains("Aero version must be newer"), "{error}");

        fs::write(&manifest, "[package]\nversion = \"0.11.0-beta\"\n").unwrap();
        assert_eq!(
            api3_version(fixture.path(), Module::Aero).unwrap(),
            "0.11.0-beta"
        );
    }

    #[test]
    fn validate_release_rejects_aero_claiming_compatibility_with_an_older_host() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let release = complete_core_set(root);
        let path = root.join(MODULE_COMPAT);
        let mut manifest: serde_json::Value = read_json(&path).unwrap();
        let asset = manifest["assets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|asset| asset["id"] == "aero")
            .unwrap();
        asset["host_api"]["min_minor"] = 0.into();
        write_json(&path, &manifest).unwrap();
        let error = validate_assets("v0.12.2", root, &release).unwrap_err();
        assert!(
            error.contains("API3 package probe mismatch: EMP-mod-aero-api3-"),
            "{error}"
        );
    }

    #[test]
    fn validate_release_rejects_an_incompatible_asset_capability() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let release = complete_core_set(root);
        let path = root.join(MODULE_COMPAT);
        let mut manifest: serde_json::Value = read_json(&path).unwrap();
        let asset = manifest["assets"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|asset| asset["id"] == "aero")
            .unwrap();
        asset["capabilities"]["aero_history"] = serde_json::json!(2);
        write_json(&path, &manifest).unwrap();
        let error = validate_assets("v0.12.2", root, &release).unwrap_err();
        assert!(
            error.contains("module aero requires aero_history=1"),
            "{error}"
        );
    }

    #[test]
    fn independent_release_rejects_asset_set_and_probe_mismatches() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let directory = directory.path();
        let version = api3_version(&project_root(), Module::Team).unwrap();
        let tag = format!("emp-mod-team-api3-v{version}");
        let release = ReleaseAssets::for_tag(&project_root(), &tag, "0.12.2").unwrap();
        let complete =
            || write_compatibility(directory, &tag, &release, complete_set(directory, &release));
        let verify = || validate_assets(&tag, directory, &release);
        let name = "EMP-mod-team-api3-windows-x86_64.exe";
        complete();
        verify().unwrap();
        assert_eq!(release.public_files().count(), 11);
        assert!(
            validate("emp-mod-team-api3-v0.0.0", directory, "0.12.2")
                .unwrap_err()
                .contains("does not match source version")
        );

        fs::remove_file(directory.join(name)).unwrap();
        assert!(verify().unwrap_err().contains(&format!("missing: {name}")));
        complete();
        let extra = "extra.txt";
        let foreign = "EMP-mod-aero-api3-windows-x86_64.exe";
        for filename in [extra, foreign] {
            fs::write(directory.join(filename), "").unwrap();
            assert!(
                verify()
                    .unwrap_err()
                    .contains(&format!("unexpected: {filename}"))
            );
            fs::remove_file(directory.join(filename)).unwrap();
        }
        fs::write(directory.join(name), "tampered").unwrap();
        assert!(
            verify()
                .unwrap_err()
                .contains(&format!("checksum mismatch: {name}"))
        );

        let mut assets = complete_set(directory, &release);
        assets
            .iter_mut()
            .find(|asset| asset.name == name)
            .unwrap()
            .module_version = "0.0.0".into();
        write_compatibility(directory, &tag, &release, assets);
        assert!(
            verify()
                .unwrap_err()
                .contains(&format!("API3 package probe mismatch: {name}"))
        );
    }
}
