# Native Rust packaging

Each release runner builds `EMP` from the Rust workspace. The shipped service
does not need any other runtime. Cross
compilation is intentionally unsupported: every binary and desktop bundle is
built on its native operating system.

| Runner | Target | Artifacts |
| --- | --- | --- |
| `windows-2025` | Windows x64 | `EMP.exe`, `EMP.zip` |
| `ubuntu-22.04` | Linux x86_64 | executable, `.tar.gz`, interactive installer `.sh` |
| `ubuntu-22.04-arm` | Linux ARM64 | executable, `.tar.gz`, interactive installer `.sh` |
| `macos-15-intel` | macOS Intel | executable, `.tar.gz`, `.app` in `.dmg` |
| `macos-15` | macOS Apple Silicon | executable, `.tar.gz`, `.app` in `.dmg` |

Linux binaries target Ubuntu 22.04 or a compatible distribution with glibc 2.35
or newer. For HTTPS requests and self-update, minimal Ubuntu containers need
the `ca-certificates` package. macOS artifacts are architecture-specific,
not universal binaries.

## Local build

Install Rust 1.93.1, then run on the target OS:

```bash
cargo xtask package         # build, service smoke, archives and checksums
cargo xtask package-smoke   # update/rollback (and Linux install) smoke tests
```

`cargo xtask package` runs `cargo build --locked --release -p emp-app --bin EMP`,
checks that `EMP --version` matches the Cargo workspace version, and starts the
built service from an isolated configuration. It checks `/healthz`, completes
the bootstrap login, and compares the served Web UI bytes with
`crates/emp-app/web/index.html`. The official Core build sets `EMP_FEEDBACK_URL`
and `EMP_FEEDBACK_RECIPIENT` (a public age recipient) together. The smoke test
removes both variables from the service environment and checks that feedback is
off and that the binary reports the intended destination. It sends no reports.
Without a configured destination, local export and public drafts still work.

The packager then assembles the established archive
layout, desktop metadata, platform icons, and SHA-256 sidecars under
`artifacts/`. The Windows and macOS icons are generated once from
`assets/branding/easy-multi-provider-icon-1024.png` and committed under
`assets/branding/native/`. On Windows, `rc.exe` compiles the icon and
Cargo-derived file/product versions into the executable, and the build reads
the final PE resources back to verify them.

Source-path remaps order parent roots before nested roots because rustc applies
the last matching prefix.

Desktop launch owns the system-tray entry. Windows uses the GUI subsystem;
explicit CLI commands attach to an existing parent console while preserving
redirected output. Background browser, proxy and version helpers use
`CREATE_NO_WINDOW`. The tray hides only a legacy console owned solely by EMP.
Linux user
entries set `Terminal=false` and `StartupNotify=false`; argument-free GUI launch
starts the service in its own session so an older terminal-based launcher can
close safely. Explicit `serve` remains foreground. Linux uses the desktop's
StatusNotifier/D-Bus support without a GTK runtime dependency. macOS sets
`LSUIElement` and launches the native executable at `Contents/MacOS/EMP`,
so AppKit associates the menu bar item with the application bundle.
`Contents/Resources/EMP` forwards the original arguments to the native executable
for existing installations that still update through that path.

Runtime icon selection is stored as device-local `state/appearance.json`,
separately from provider configuration and migration bundles. The browser
rasterizes selected presets or square SVG inputs; EMP validates PNG dimensions
and generates the tray image and Windows PNG-backed ICO. Windows updates only
shortcuts targeting the current executable, using a hidden PowerShell process.
Linux updates the installed EMP desktop entries and their desktop copies;
macOS updates the application bundle icon and the running AppKit/Dock image.
macOS monochrome tray selections remain native template images.
Old generated icon files are removed after a successful launcher update.

`cargo xtask package-smoke` hands a synthetic installation to the packaged
`--emp-apply-update` worker twice: once to replace it and once with a broken
candidate that must roll back. On macOS it installs from the real `.dmg`. On
Linux it also installs the archive with `install-user.sh` into an isolated
desktop-user home. The packaged runtime and its install/update scripts do not
require Python.
The update smoke retains the exited parent's process handle so Windows update
detection must distinguish an exited process object from a running process.
The Linux bootstrap installers (`EMP-linux-x86_64-install.sh` and
`EMP-linux-arm64-install.sh`) use `curl`, `tar`, `gzip` and `sha256sum`. The
script selects the archive for the host architecture, resolves the latest
stable tag, verifies the archive against its published SHA-256 sidecar, checks
every archive entry, and lets the
verified binary migrate an older configuration with
`EMP --emp-migrate-config SOURCE TARGET`.

The Rust Web UI embeds the existing HTML at compile time. Linux tarballs retain
the updater-compatible `EMP/EMP` path and also include `EMP/install-user.sh`,
the SVG icon, and documentation. The Windows archive keeps the `EMP/` root;
macOS disk images contain `EMP.app` and an `Applications` link. Packaging checks
the bundle executable against the standalone binary **before** signing, since
signing changes the Mach-O file. Once the plist and resources are in place,
`codesign` ad hoc signs and verifies the entire app before `hdiutil` creates
the DMG. Package smoke verifies the extracted app and the installed app after
update or rollback. A rollback to a historical release checks its original
files without requiring a signature it never had.

The isolated package smoke does not enable Codex integration or use provider or
subscription credentials. The package workflow
also runs the Rust transport test that rejects untrusted and wrong-host TLS
certificates while accepting a configured root.

## Release workflow

Maintain release notes under `### 中文` and `### English` inside the version's
CHANGELOG section. The existing release extraction preserves these subsections;
the Web UI selects the section for its current language. An unavailable translation
is reported explicitly. The older 0.12.18 English body has a verified, maintained
Chinese rendering in the UI; no remote release body is changed by a local edit.

### Release note writing rules

- Describe concrete changes, their effect on users, and any required upgrade actions.
- Group each language section by new features, workflow changes, fixes, or
  compatibility and upgrade steps. Use only the categories the release needs,
  with plain category labels so they also work in the in-app updater.
- Give a new or moved control's visible label and location. Describe an existing
  feature's change under the version where it happened. Put platform-specific
  changes next to the platform name.
- When editing a GitHub Release title, keep the version first and use a short
  summary of the main user-facing change.
- Omit generic validation caveats and defensive wording such as "acceptance
  remains pending", "validation scope and limits", or "no complete compatibility
  claim". Keep test coverage, pending acceptance and prerelease compatibility
  assessments in development records and `docs/codex-compatibility.md`.
- Include a confirmed known issue only when users need its concrete impact or
  workaround to use or upgrade the release. Do not replace missing validation
  with a claim of support.
- Apply the same editorial rules to both Chinese and English sections.
- When correcting published notes, update both CHANGELOG and the GitHub Release
  body. A wording correction does not require rebuilding packages or moving tags.

### Build and publication

Pull requests run workspace checks on Linux and exit tests on Windows. A newer
push to the same pull request cancels its superseded run. Focused checks can
also be run locally before opening a pull request.

The **Package** workflow runs only for a version tag or an explicit manual
dispatch. Its temporary Actions artifacts expire after one day; published
Release assets are independent of that retention period. Native package checks
cover startup, update/rollback and TLS, plus the Windows legacy-key and
restricted-permission regressions. Tests use isolated installations; a green
run does not establish compatibility with every installed desktop App or IDE
extension, which requires checking the actual runtime and existing user state.

The **Package** workflow builds on five native runners, merges the outputs,
checks the exact 119-file manifest and each SHA-256 sidecar with
`cargo xtask validate-release`, and publishes 80 assets. The core downloads are

- `EMP.exe`
- `EMP-linux-x86_64.tar.gz`
- `EMP-linux-x86_64.tar.gz.sha256` (read by the Linux installer)
- `EMP-linux-x86_64-install.sh`
- `EMP-linux-arm64.tar.gz`
- `EMP-linux-arm64.tar.gz.sha256`
- `EMP-linux-arm64-install.sh`
- `EMP-macos-x86_64.dmg`
- `EMP-macos-arm64.dmg`

Another 20 assets are the four official API2 modules for the five supported
platforms. The remaining 51 are the five API3 modules for the same platforms,
each with a `.sha256` sidecar, plus `EMP-module-compat-v1.json`.

A Core release tag must be `v` plus the Cargo workspace version. A standalone
API3 module tag is `emp-mod-<id>-api3-v<module_version>`; it validates and
publishes 11 assets: the five platform binaries for that module, their sidecars
and the compatibility manifest. Build the independent workspace server with
`cargo xtask package-server`. The tag `empt-server-v<version>` must match
`crates/empt-server/Cargo.toml`. It publishes the five server binaries and their
checksums without changing the latest EMP Core release. Server packages do not
participate in desktop module installation or updates. The API2 assets in the Core
release remain frozen for older installations. The workflow
rejects missing or unexpected artifacts, bad checksums, and an existing tag
that targets another commit. The ad hoc signature checks bundle integrity;
it does not identify a developer or provide Apple notarization.

Current Core hosts API3 only. Legacy updaters may still fetch the frozen
API2 binaries from the Core release. CI sets `EMP_FROZEN_API2_RELEASE=v0.16.7`
to reuse the original binaries across runner image changes. It checks each
file's size and SHA-256 against `packaging/api2-freeze.json` before probing
it, and checks both again before publication. Without that variable, local
packaging builds from the pinned Git revision. Both paths check the protocol
and module versions against the pinned source.
The new Core keeps enabled settings but pauses any API2-only installation
until it can download a compatible API3 module.

The `module-version` rule in `cargo xtask check` compares each changed API3
crate to the merge base of the configured target. Increase that module's
version when changing its source. Documentation-only and lint-only changes
are excluded.
