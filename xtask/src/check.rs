mod arch;
mod cfg_test;
mod ci_profiles;
mod comments;
mod doc_links;
mod imports;
mod legacy_team_boundary;
mod legacy_v2_imports;
mod module_panel_boundary;
mod module_paths;
pub(crate) mod modules;
mod no_now_or_never;
mod production_sockets;
mod prose;
mod test_deadlines;
mod test_drop;
mod test_fixture_root;
mod test_http_chunked;
mod test_scope;
mod test_thread_observations;
mod workflows;

use crate::{Result, ci::PROFILES, project_root};
use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use quote::ToTokens as _;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;
use syn::ext::IdentExt as _;
use syn::{Expr, Macro, Token, parse::Parser as _, punctuated::Punctuated};

const RULES: &[&str] = &[
    "arch",
    "cfg-test",
    "ci-profile-line",
    "ci-profiles",
    "comments",
    "conditional-module-path",
    "disguised-sleep",
    "doc-links",
    "docs-prose",
    "domain-purity",
    "legacy-team-boundary",
    "legacy-v2-imports",
    "module-lifecycle-entry",
    "module-panel-boundary",
    "module-path-extension",
    "module-paths",
    "module-sdk-deps",
    "module-version",
    "msvc-only",
    "no-mod-in-macro",
    "no-now-or-never",
    "no-python-on-main",
    "no-source-include",
    "production-sockets",
    "rust-extension-case",
    "shared-test-module",
    "single-http-driver",
    "team-access-snapshot",
    "team-hooks-boundary",
    "test-boundary",
    "test-deadlines",
    "test-drop",
    "test-fixture-root",
    "test-http-chunked",
    "test-socket-timeouts",
    "test-thread-observations",
    "tracked-sources",
    "whole-config-draft",
    "workflow-cargo-test",
    "workflow-location",
];

pub fn run(args: &[String]) -> Result {
    if !args.is_empty() {
        return Err("usage: cargo xtask check".into());
    }
    let root = project_root();
    let mut errors = Vec::new();
    let list_files = [
        "ls-files",
        "--cached",
        "--others",
        "--exclude-standard",
        "-z",
    ];
    let paths = git_paths(&root, &list_files)?;
    let cached_or_unignored: BTreeSet<&Path> = paths.iter().map(Path::new).collect();
    let (test_scopes, test_targets) = arch::check(&root, &cached_or_unignored, &mut errors)?;
    modules::check(&root, &mut errors)?;
    let referenced_profiles = check_sources(&root, &paths, &test_scopes, &mut errors)?;
    let markdown_paths = git_paths(&root, &["ls-files", "--cached", "-z", "--", "*.md"])?;
    doc_links::check(&root, &markdown_paths, &mut errors)?;
    ci_profiles::check_profiles(PROFILES, &test_targets, &referenced_profiles, &mut errors);
    if errors.is_empty() {
        println!("check: {} passed", RULES.join(", "));
        Ok(())
    } else {
        Err(errors.join("\n"))
    }
}

fn check_sources(
    root: &Path,
    paths: &[String],
    test_scopes: &test_scope::Index,
    errors: &mut Vec<String>,
) -> Result<BTreeSet<&'static str>> {
    let (referenced_profiles, invalid_sources) = check_files(root, paths, test_scopes, errors)?;
    if invalid_sources.is_empty() {
        comments::check(root, paths, test_scopes, errors)?;
        cfg_test::check(root, paths, test_scopes, errors)?;
        test_deadlines::check(root, paths, test_scopes, errors)?;
        test_fixture_root::check(root, paths, test_scopes, errors)?;
        test_thread_observations::check(root, paths, test_scopes, errors)?;
    } else {
        errors.push("存在无法解析的源文件，已跳过基线计数检查；修复语法错误后重新运行".into());
    }
    Ok(referenced_profiles)
}

fn check_files(
    root: &Path,
    paths: &[String],
    test_scopes: &test_scope::Index,
    errors: &mut Vec<String>,
) -> Result<(BTreeSet<&'static str>, BTreeSet<String>)> {
    let mut referenced_profiles = BTreeSet::new();
    let mut invalid_sources = BTreeSet::new();
    for path in paths {
        let file = root.join(path);
        if !file.is_file() {
            continue;
        }
        let bytes = fs::read(file).map_err(|error| format!("{path}: {error}"))?;
        let source = std::str::from_utf8(&bytes);
        match path.rsplit_once('.') {
            Some((_, "rs")) => {
                let source = source.map_err(|error| format!("{path}: {error}"))?;
                if !module_paths::check_source(path, source, errors) {
                    invalid_sources.insert(path.clone());
                    continue;
                }
            }
            Some((_, extension)) if extension.eq_ignore_ascii_case("rs") => errors.push(format!(
                "[rust-extension-case] {path}: Rust 源文件后缀必须是小写 .rs"
            )),
            _ => {}
        }
        let scopes = test_scopes.get(path);
        if let Ok(source) = source {
            single_http_driver(path, source, errors);
            module_panel_boundary::check(path, source, errors);
            module_panel_boundary::whole_config_draft(path, source, errors);
            legacy_v2_imports::check(path, source, errors)?;
            legacy_team_boundary::check(path, source, errors)?;
            team_hooks_boundary(path, source, scopes, errors)?;
            team_access_snapshot(path, source, errors)?;
            no_now_or_never::check(path, source, scopes, errors)?;
            production_sockets::check(path, source, scopes, errors)?;
            test_drop::check(path, source, scopes, errors)?;
            test_http_chunked::check(path, source, scopes, errors)?;
            shared_test_module(path, source, errors)?;
            comments::check_source(path, source, scopes, errors)?;
        }
        test_boundary(path, &bytes, scopes.integration, errors);
        if prose::includes(path) {
            prose::check(path, &read(root, path)?, errors);
        } else if let Some(file) = path.strip_prefix(".github/workflows/")
            && (file.ends_with(".yml") || file.ends_with(".yaml"))
        {
            if file.contains('/') {
                errors.push(format!(
                    "[workflow-location] {path}: 请将子目录中的 YAML 移出 .github/workflows/"
                ));
                continue;
            }
            let contents = read(root, path)?;
            workflows::check(path, &contents, errors);
            ci_profiles::check_references(
                path,
                &contents,
                PROFILES,
                &mut referenced_profiles,
                errors,
            );
        }
    }
    Ok((referenced_profiles, invalid_sources))
}

fn single_http_driver(path: &str, source: &str, errors: &mut Vec<String>) {
    const RETIRED: &[&str] = &[
        concat!("server-", "candidate"),
        concat!("EMP_TEST_HTTP_", "DRIVER"),
        concat!("legacy_", "reply"),
        concat!("wire_", "response"),
        concat!("serve_", "legacy"),
        concat!("legacy_", "websocket_io"),
    ];
    for (index, line) in source.lines().enumerate() {
        for name in RETIRED.iter().filter(|name| line.contains(**name)) {
            errors.push(format!(
                "[single-http-driver] {path}:{}: {name} 已退役；使用正式的 Axum 入口",
                index + 1
            ));
        }
    }
}

fn macro_arguments(invocation: &Macro) -> syn::Result<Punctuated<Expr, Token![,]>> {
    Punctuated::parse_terminated.parse2(invocation.tokens.clone())
}

fn attribute_group(tokens: &[TokenTree]) -> Option<&Group> {
    let tokens = match tokens {
        [TokenTree::Punct(bang), rest @ ..] if bang.as_char() == '!' => rest,
        _ => tokens,
    };
    match tokens {
        [TokenTree::Group(attribute), ..] if attribute.delimiter() == Delimiter::Bracket => {
            Some(attribute)
        }
        _ => None,
    }
}

fn visit_macro_attributes(tokens: TokenStream, visit: &mut impl FnMut(TokenStream, usize)) {
    let mut tokens = tokens.into_iter().peekable();
    while let Some(token) = tokens.next() {
        match token {
            TokenTree::Punct(punct) if punct.as_char() == '#' => {
                tokens.next_if(
                    |token| matches!(token, TokenTree::Punct(punct) if punct.as_char() == '!'),
                );
                if let Some(TokenTree::Group(group)) =
                    tokens.next_if(|token| matches!(token, TokenTree::Group(group) if group.delimiter() == Delimiter::Bracket))
                {
                    visit(group.stream(), punct.span().start().line);
                }
            }
            TokenTree::Group(group) => visit_macro_attributes(group.stream(), visit),
            _ => {}
        }
    }
}

fn read(root: &Path, path: &str) -> Result<String> {
    fs::read_to_string(root.join(path)).map_err(|error| format!("{path}: {error}"))
}

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .map_err(|error| format!("git {}: {error}", args.join(" ")))?;
    if !output.status.success() {
        return Err(format!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    String::from_utf8(output.stdout).map_err(|error| format!("git output must be UTF-8: {error}"))
}

fn git_paths(root: &Path, args: &[&str]) -> Result<Vec<String>> {
    let mut paths = git(root, args)?
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn test_boundary(path: &str, bytes: &[u8], integration: bool, errors: &mut Vec<String>) {
    let in_tests_directory = path.starts_with("crates/") && path.split('/').nth(2) == Some("tests");
    if !in_tests_directory && !integration {
        return;
    }
    for (index, line) in String::from_utf8_lossy(bytes).lines().enumerate() {
        if let Some(forbidden) = ["ServerState", "emp_app::"]
            .into_iter()
            .find(|word| line.contains(*word))
        {
            errors.push(format!("[test-boundary] {path}:{}: {forbidden} 跨越黑盒边界；通过 EMP 二进制和 HTTP 观察行为，预期版本使用 env!(\"CARGO_PKG_VERSION\")", index + 1));
        }
    }
}

fn shared_test_module(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    if !path.ends_with(".rs")
        || !matches!(
            path.splitn(5, '/').collect::<Vec<_>>().as_slice(),
            ["crates", _, "tests", "support", _]
        )
    {
        return Ok(());
    }

    let file = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    check_shared_test_tokens(path, file.into_token_stream(), errors);
    Ok(())
}

fn check_shared_test_tokens(path: &str, tokens: TokenStream, errors: &mut Vec<String>) {
    let tokens: Vec<_> = tokens.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        let restriction = match &tokens[index..] {
            [TokenTree::Punct(hash), rest @ ..] if hash.as_char() == '#' => {
                let Some(attribute) = attribute_group(rest) else {
                    continue;
                };
                if !contains_ident(attribute.stream(), "test") {
                    continue;
                }
                "属性中禁止出现 test 标识符"
            }
            [
                TokenTree::Ident(name),
                TokenTree::Punct(bang),
                TokenTree::Ident(_),
                TokenTree::Group(_),
                ..,
            ] if name.unraw() == "macro_rules" && bang.as_char() == '!' => {
                "禁止定义 macro_rules! 宏"
            }
            [TokenTree::Group(group), ..] => {
                check_shared_test_tokens(path, group.stream(), errors);
                continue;
            }
            _ => continue,
        };
        let line = token.span().start().line;
        errors.push(format!(
            "[shared-test-module] {path}:{line}: {restriction}；请将用例移到独立的集成测试目标，辅助逻辑写成函数"
        ));
    }
}

fn contains_ident(tokens: TokenStream, expected: &str) -> bool {
    tokens.into_iter().any(|token| match token {
        TokenTree::Ident(name) => name.unraw() == expected,
        TokenTree::Group(group) => contains_ident(group.stream(), expected),
        _ => false,
    })
}

fn team_hooks_boundary(
    path: &str,
    source: &str,
    scopes: &test_scope::TestScopes,
    errors: &mut Vec<String>,
) -> Result {
    if !path.starts_with("crates/emp-app/src/") || !path.ends_with(".rs") || scopes.entire_file() {
        return Ok(());
    }
    let outside_modules = !path.starts_with("crates/emp-app/src/modules/");
    let outside_policy = path != "crates/emp-app/src/modules/legacy_v2/policy.rs";
    if !(outside_modules && source.contains("team_hooks")
        || outside_policy
            && ["capture_catalog", "team_projects"]
                .iter()
                .any(|name| source.contains(name)))
    {
        return Ok(());
    }
    let file = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    let mut pending = vec![file.into_token_stream()];
    let mut lines = BTreeSet::new();
    while let Some(tokens) = pending.pop() {
        for token in tokens {
            match token {
                TokenTree::Ident(name)
                    if outside_modules && name.unraw() == "team_hooks"
                        || outside_policy
                            && matches!(
                                name.unraw().to_string().as_str(),
                                "capture_catalog" | "team_projects"
                            ) =>
                {
                    let line = name.span().start().line;
                    if !scopes.contains(line) {
                        lines.insert(line);
                    }
                }
                TokenTree::Group(group) => pending.push(group.stream()),
                _ => {}
            }
        }
    }
    errors.extend(lines.into_iter().map(|line| {
        format!("[team-hooks-boundary] {path}:{line}: 通过 modules::legacy_policy 使用 Team 钩子")
    }));
    Ok(())
}

fn team_access_snapshot(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    use syn::visit::{self, Visit};

    if !path.starts_with("crates/emp-app/src/modules/legacy_v2/policy/")
        && ![
            "crates/emp-app/src/modules/legacy_v2/policy.rs",
            "crates/emp-app/src/modules/legacy_v2/team/budget.rs",
            "crates/emp-app/src/modules/legacy_v2/team/transport.rs",
        ]
        .contains(&path)
    {
        return Ok(());
    }

    struct LiveLookup(Vec<usize>);

    impl LiveLookup {
        fn check(&mut self, signature: &syn::Signature, body: &syn::Block) {
            let inputs = signature.inputs.to_token_stream().to_string();
            if ["AccessContext", "BudgetOwner", "V2Handle"]
                .iter()
                .any(|name| inputs.contains(name))
            {
                self.visit_block(body);
            }
        }
    }

    impl<'ast> Visit<'ast> for LiveLookup {
        fn visit_item_fn(&mut self, function: &'ast syn::ItemFn) {
            self.check(&function.sig, &function.block);
        }

        fn visit_impl_item_fn(&mut self, function: &'ast syn::ImplItemFn) {
            self.check(&function.sig, &function.block);
        }

        fn visit_expr_field(&mut self, field: &'ast syn::ExprField) {
            if let syn::Member::Named(name) = &field.member
                && name == "registry"
            {
                self.0.push(name.span().start().line);
            }
            visit::visit_expr_field(self, field);
        }

        fn visit_expr_call(&mut self, call: &'ast syn::ExprCall) {
            if let syn::Expr::Path(function) = call.func.as_ref()
                && let Some(name) = function.path.segments.last()
                && matches!(
                    name.ident.to_string().as_str(),
                    "active"
                        | "active_module"
                        | "team_worker"
                        | "live_worker"
                        | "request"
                        | "policy"
                )
            {
                self.0.push(name.ident.span().start().line);
            }
            visit::visit_expr_call(self, call);
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            if matches!(
                call.method.to_string().as_str(),
                "registry"
                    | "team_active"
                    | "legacy_active"
                    | "call_hooks"
                    | "call_hooks_for"
                    | "v2"
            ) {
                self.0.push(call.method.span().start().line);
            }
            visit::visit_expr_method_call(self, call);
        }
    }

    let file = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    let mut lookup = LiveLookup(Vec::new());
    lookup.visit_file(&file);
    errors.extend(lookup.0.into_iter().map(|line| {
        format!("[team-access-snapshot] {path}:{line}: 通过 AccessContext 使用本次调用的 Team 快照")
    }));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn team_catalog_protocol_is_private_to_policy() {
        let source = "fn snapshot() { capture_catalog(); team_projects(); }";
        let scopes = test_scope::TestScopes::default();
        let mut errors = Vec::new();
        let policy = "crates/emp-app/src/modules/legacy_v2/policy.rs";
        team_hooks_boundary(policy, source, &scopes, &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        for path in [
            "crates/emp-app/src/services/catalog.rs",
            "crates/emp-app/src/modules/catalog_hook.rs",
        ] {
            for name in ["capture_catalog", "team_projects"] {
                let source = format!("fn snapshot() {{ {name}(); }}");
                team_hooks_boundary(path, &source, &scopes, &mut errors).unwrap();
                assert_eq!(errors.len(), 1, "{path} {name}: {errors:?}");
                assert!(errors.pop().unwrap().starts_with("[team-hooks-boundary]"));
            }
        }
    }

    #[test]
    fn team_access_snapshot_checks_each_direct_registry_lookup() {
        let path = "crates/emp-app/src/modules/legacy_v2/policy.rs";
        let source = r#"
impl Policy {
    fn use_snapshot(&self, context: &AccessContext<'_, '_>) {
        context.team_owns_budget(self.state);
        team::active(self.state);
        self.state.registry.get("team");
    }

    fn status(&self) {
        team::active(self.state);
    }
}

fn candidate(state: &ServerState, _context: &AccessContext<'_, '_>) {
    team::active(state);
}
"#;
        let mut errors = Vec::new();
        team_access_snapshot(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[0].contains(&format!("{path}:5:")));
        assert!(errors[1].contains(&format!("{path}:6:")));
        assert!(errors[2].contains(&format!("{path}:15:")));

        for (path, signature) in [
            ("policy.rs", "owner: &BudgetOwner"),
            ("policy/v2_team.rs", "owner: &BudgetOwner"),
            ("policy/other.rs", "context: &AccessContext<'_, '_>"),
            ("team/budget.rs", "worker: &V2Handle"),
            ("team/transport.rs", "worker: &V2Handle"),
        ] {
            let path = format!("crates/emp-app/src/modules/legacy_v2/{path}");
            let source = format!(
                "fn budget({signature}) {{\n    state.backend.modules.v2(Module::Team);\n    live_worker(state);\n    request(state);\n}}"
            );
            let mut errors = Vec::new();
            team_access_snapshot(&path, &source, &mut errors).unwrap();
            assert_eq!(errors.len(), 3, "{errors:?}");
            assert!(errors[0].contains(&format!("{path}:2:")));
            assert!(errors[1].contains(&format!("{path}:3:")));
            assert!(errors[2].contains(&format!("{path}:4:")));
        }
    }

    #[test]
    fn legacy_v2_imports_reports_every_violating_line() {
        let path = "crates/emp-app/src/modules/probe.rs";
        let source = "use emp_modules::manifest;\nuse emp_modules::Module;\nfn ok() {}\njson!(emp_modules::team);\n";
        let mut errors = Vec::new();
        legacy_v2_imports::check(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {path}:2:")));
        assert!(errors[1].starts_with(&format!("[legacy-v2-imports] {path}:4:")));
    }

    #[test]
    fn legacy_v2_imports_rejects_team_host_dependency_on_api2() {
        for path in [
            "crates/emp-app/src/modules/team.rs",
            "crates/emp-app/src/modules/team/subscriptions/upload.rs",
        ] {
            let mut errors = Vec::new();
            legacy_v2_imports::check(
                path,
                "use crate::modules::{legacy_v2::legacy_policy, host::TEAM};",
                &mut errors,
            )
            .unwrap();
            assert_eq!(errors.len(), 1, "{errors:?}");
            assert!(errors[0].contains("Team 宿主不得依赖"));
        }
    }

    #[test]
    fn legacy_v2_imports_requires_explicit_sdk_permissions() {
        let app = "crates/emp-app/src/modules/probe.rs";
        let module = "crates/emp-app/src/services/modules.rs";
        let sdk = "crates/emp-modules/src/handshake.rs";
        let root = "crates/emp-modules/src/lib.rs";
        for (path, source) in [
            (app, "fn inspect<'a>(_: &'a ::emp_modules::Module) {}"),
            (app, "emit!(use emp_modules as sdk);"),
            (app, "use emp_modules as sdk;"),
            (app, "extern crate emp_modules as sdk;"),
            (app, "use emp_modules::{self as sdk, handshake};"),
            (app, "use emp_modules::*;"),
            (app, "use emp_modules::unknown;"),
            (app, "use emp_modules::{manifest, worker};"),
            (app, "emit!(use emp_modules::{manifest worker});"),
            (
                app,
                "emit!(use emp_modules::{manifest::ModuleManifest worker});",
            ),
            (app, "use emp_modules::{manifest::{ModuleManifest} worker};"),
            (root, "pub fn old_runner() -> impl Copy { worker }"),
            (root, "fn enabled(team: bool) -> bool { true }"),
            (
                app,
                "use {::emp_modules::legacy_v2::Hello, std::fmt::Debug};",
            ),
            (
                app,
                "assert_eq!({ use emp_modules as sdk; sdk::legacy_v2::HOST_API }, 2);",
            ),
            (app, "json!(emp_modules::Module::Team);"),
            (app, "json!(other::emp_modules::Module);"),
            (app, "json!(score > ::emp_modules::legacy_v2::HOST_API);"),
            (app, "use emp_modules::legacy_v2::{};"),
            (
                module,
                "pub(crate) type CompatHello = emp_modules::legacy_v2::Hello;",
            ),
            (
                module,
                "pub(crate) type CompatHello = Id<emp_modules::legacy_v2::Hello>;",
            ),
            (
                module,
                "use emp_modules::legacy_v2::*; pub(crate) use Hello as CompatHello;",
            ),
            (
                "crates/emp-mod-decision/src/api3.rs",
                "pub use emp_modules::legacy_v2::*;",
            ),
            (sdk, "assert_eq!(crate::legacy_v2::HOST_API, 2);"),
            (sdk, "use crate::Module;"),
            (sdk, "use super::worker;"),
            (sdk, "mod inner { use super::super::team; }"),
            (sdk, "use self::{peer, Module};"),
            (sdk, "use crate::*;"),
            (sdk, "use super::{*, peer};"),
            (
                root,
                "pub mod compat { pub use crate::legacy_v2 as workspace; }",
            ),
            (root, "pub use crate::manifest as workspace;"),
            (root, "pub use crate::legacy_v2::worker as other;"),
            (root, "pub struct GatewayIdentity;"),
            (root, "unsafe extern \"C\" { pub fn workspace(); }"),
            (root, "unsafe extern \"C\" { pub static workspace: u32; }"),
        ] {
            let mut errors = Vec::new();
            legacy_v2_imports::check(path, source, &mut errors).unwrap();
            assert_eq!(errors.len(), 1, "{path}: {source}: {errors:?}");
            assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {path}:1:")));
        }
        for (path, source) in [
            (
                app,
                "use emp_modules::{handshake, peer::{Peer, Message as Rpc}};",
            ),
            (app, "use super::modules::*;"),
            (app, "json!(legacy_v2);"),
            (module, "use emp_modules::{Module, manifest};"),
            (app, "use emp_modules::{manifest::*, peer::Peer as P};"),
            (
                "crates/emp-mod-decision/src/main.rs",
                "pub use emp_modules::legacy_v2::*;",
            ),
            (
                "crates/emp-modules/src/legacy_v2/worker.rs",
                "use crate::Module;",
            ),
        ] {
            let mut errors = Vec::new();
            legacy_v2_imports::check(path, source, &mut errors).unwrap();
            assert!(errors.is_empty(), "{path}: {source}: {errors:?}");
        }
    }

    #[test]
    fn repository_has_no_unapproved_api2_references() {
        let root = crate::project_root();
        let mut files = ["crates", "tests", "xtask/src"]
            .map(|path| root.join(path))
            .to_vec();
        let mut errors = Vec::new();
        while let Some(file) = files.pop() {
            if file.is_dir() {
                files.extend(
                    fs::read_dir(file)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
            } else if file.extension().is_some_and(|extension| extension == "rs") {
                let path = file
                    .strip_prefix(&root)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .replace('\\', "/");
                legacy_v2_imports::check(&path, &fs::read_to_string(file).unwrap(), &mut errors)
                    .unwrap();
            }
        }
        errors.sort();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    #[test]
    fn checks_relative_markdown_link_targets() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let path = "docs/guide.md".to_owned();
        fs::create_dir(root.join("docs")).unwrap();
        fs::write(root.join("implementation.rs"), "").unwrap();
        fs::write(
            root.join(&path),
            "[file](../implementation.rs#section) [directory](.)\n\
             [missing](../missing.rs)\n\
             [web](https://example.com/help) [mail](mailto:help@example.com) [section](#local)\n\
             \n```md\n[example](../example.rs)\n```\n",
        )
        .unwrap();
        let mut errors = Vec::new();

        doc_links::check(root, &[path], &mut errors).unwrap();

        assert_eq!(
            errors,
            ["[doc-links] docs/guide.md:2: ../missing.rs 不存在"]
        );
    }

    #[test]
    fn checks_decoded_markdown_url_paths() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let path = "docs/guide.md".to_owned();
        fs::create_dir_all(root.join("docs/assets")).unwrap();
        for file in ["assets/x.gif", "a b.md", "a#b.md", "%zz"] {
            fs::write(root.join("docs").join(file), "").unwrap();
        }
        fs::write(
            root.join(&path),
            "[image](assets/x.gif?raw=1) [space](a%20b.md) [hash](a%23b.md?raw=1#section)\n\
             [missing](missing.md?x=1)\n\
             [invalid](%zz)\n",
        )
        .unwrap();
        let mut errors = Vec::new();

        doc_links::check(root, &[path], &mut errors).unwrap();

        assert_eq!(
            errors,
            [
                "[doc-links] docs/guide.md:2: missing.md 不存在",
                "[doc-links] docs/guide.md:3: %zz 不存在",
            ]
        );
    }

    #[test]
    fn rejects_markdown_links_outside_the_repository() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let paths = ["README.md".to_owned(), "docs/a/b.md".to_owned()];
        fs::create_dir_all(root.join("docs/a")).unwrap();
        fs::write(root.join("docs/c.md"), "").unwrap();
        fs::write(root.join(&paths[0]), "[encoded](%2E%2E/)\n[plain](../)\n").unwrap();
        fs::write(root.join(&paths[1]), "[inside](../c.md)\n").unwrap();
        let mut errors = Vec::new();

        doc_links::check(root, &paths, &mut errors).unwrap();

        assert_eq!(
            errors,
            [
                "[doc-links] README.md:1: %2E%2E/ 不存在",
                "[doc-links] README.md:2: ../ 不存在",
            ]
        );
    }

    #[test]
    fn checks_markdown_footnote_links() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let path = "guide.md".to_owned();
        fs::write(root.join("implementation.rs"), "").unwrap();
        fs::write(
            root.join(&path),
            "参见说明[^src]和示例[^example]。\n\n\
             [^src]: [实现](missing.rs)\n\n\
             [^example]: [示例](implementation.rs)\n",
        )
        .unwrap();
        let mut errors = Vec::new();

        doc_links::check(root, &[path], &mut errors).unwrap();

        assert_eq!(errors, ["[doc-links] guide.md:3: missing.rs 不存在"]);
    }

    #[test]
    fn skips_source_baselines_when_a_source_fails_to_parse() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let paths = [
            "crates/emp-router/src/lib.rs",
            "crates/emp-router/src/request_policy.rs",
        ]
        .map(str::to_owned);
        fs::create_dir_all(root.join("crates/emp-router/src")).unwrap();
        fs::write(root.join(&paths[0]), "mod request_policy;").unwrap();
        fs::write(root.join(&paths[1]), "#[cfg(test)] mod tests {").unwrap();

        let mut errors = Vec::new();
        check_sources(root, &paths, &test_scope::Index::default(), &mut errors).unwrap();

        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with("[module-paths] crates/emp-router/src/request_policy.rs:"));
        assert_eq!(
            errors[1],
            "存在无法解析的源文件，已跳过基线计数检查；修复语法错误后重新运行"
        );
    }

    #[test]
    fn rejects_uppercase_rust_extensions() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let root = directory.path();
        let paths = ["helpers.RS", "lower/helpers.rs", "notes.rst"].map(str::to_owned);
        fs::create_dir(root.join("lower")).unwrap();
        for path in &paths {
            fs::write(root.join(path), "").unwrap();
        }
        let mut errors = Vec::new();
        check_files(root, &paths, &test_scope::Index::default(), &mut errors).unwrap();
        assert_eq!(
            errors,
            ["[rust-extension-case] helpers.RS: Rust 源文件后缀必须是小写 .rs"]
        );
    }

    #[test]
    fn rule_table_matches_diagnostic_prefixes() {
        let prefix = regex::Regex::new(r#""\[([a-z][a-z0-9-]*)\](?: |")"#).unwrap();
        let source = project_root().join("xtask/src");
        let mut paths = vec![source.join("check.rs"), source.join("check")];
        let mut rules = BTreeSet::new();
        while let Some(path) = paths.pop() {
            if path.is_dir() {
                paths.extend(
                    fs::read_dir(path)
                        .unwrap()
                        .map(|entry| entry.unwrap().path()),
                );
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let contents = fs::read_to_string(path).unwrap();
                for line in contents
                    .lines()
                    .take_while(|line| !line.trim_start().starts_with("#[cfg(test)]"))
                {
                    rules.extend(
                        prefix
                            .captures_iter(line)
                            .map(|capture| capture[1].to_owned()),
                    );
                }
            }
        }
        assert_eq!(rules.iter().map(String::as_str).collect::<Vec<_>>(), RULES);
    }

    #[test]
    fn rejects_test_attributes_only_in_shared_integration_modules() {
        let source = r##"#[test]
fn sync_case() {}
mod nested {
    #[tokio::test(flavor = "current_thread")]
    async fn async_case() {}
}
const TEXT: &str = "#[test]";
"##;
        let mut errors = Vec::new();
        for path in [
            "crates/example/tests/suite.rs",
            "crates/example/tests/support.rs",
        ] {
            shared_test_module(path, source, &mut errors).unwrap();
        }
        assert!(errors.is_empty());

        let path = "crates/example/tests/support/nested/wire.rs";
        shared_test_module(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 2);
        assert!(errors[0].starts_with(&format!("[shared-test-module] {path}:1:")));
        assert!(errors[1].starts_with(&format!("[shared-test-module] {path}:4:")));
    }

    #[test]
    fn rejects_test_tokens_and_macro_definitions_in_shared_modules() {
        let source = r#"#![cfg(test)]
macro_rules! cases {
    (#[cfg_attr($p:meta, test)] $item:item) => {
        #[cfg_attr($p, $extra, test)]
        $item
    };
}
macro_rules! helper { () => {} }
#[cfg_attr(unix, allow(dead_code), cfg(any(unix, r#test)))]
fn gated() {}
"#;
        let path = "crates/example/tests/support/cases.rs";
        let mut errors = Vec::new();
        shared_test_module(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 6, "{errors:?}");
        for (error, line) in errors.iter().zip([1, 2, 3, 4, 8, 9]) {
            assert!(
                error.starts_with(&format!("[shared-test-module] {path}:{line}:")),
                "{error}"
            );
        }
    }

    #[test]
    fn allows_helper_functions_and_non_test_attributes_in_shared_modules() {
        let source = r##"#[allow(dead_code)]
#[cfg(feature = "test")]
fn test() {
    trace!("#[test]");
}
"##;
        let path = "crates/example/tests/support/cases.rs";
        let mut errors = Vec::new();
        shared_test_module(path, source, &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn test_boundary_checks_binary_and_http_access() {
        let cases: &[(&[u8], usize)] = &[
            (b"Command::new(binary); http.get(\"/api/config\");", 0),
            (b"let state: ServerState;\nemp_app::VERSION;", 2),
        ];
        for &(contents, count) in cases {
            let mut errors = Vec::new();
            test_boundary("crates/emp-app/src/e2e.rs", contents, true, &mut errors);
            assert_eq!(errors.len(), count);
            if count > 0 {
                assert!(errors[0].contains("e2e.rs:1: ServerState"));
                assert!(errors[1].contains("e2e.rs:2: emp_app::"));
            }
        }
    }

    #[test]
    fn test_boundary_checks_node_contracts_in_the_tests_directory() {
        let path = "crates/emp-app/tests/frontend_contract.cjs";
        let source = br#"const backend = readFileSync("../src/server.rs", "utf8");
assert.match(backend, /ServerState/);"#;
        let mut errors = Vec::new();
        test_boundary(path, source, false, &mut errors);
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].contains(&format!("[test-boundary] {path}:2: ServerState")));
    }
}
