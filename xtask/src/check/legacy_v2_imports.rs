//! 非许可文件引用 API2 或宿主重导出的旧入口时，报告文件和行号。
//! 检查 use 树（含别名、通配、嵌套和 crate/self/super 相对路径）、限定表达式和
//! 类型路径、宏参数中的 Rust 路径，以及可见的 type 别名和 pub use 重导出。
//! 许可文件的导出只允许登记模块按登记来源和名称声明。
//! 过程宏生成的代码、include!、#[path] 和构建脚本生成的源码由其他规则或评审处理。

use super::{
    Result,
    imports::{Imports, type_path, use_paths},
};
use proc_macro2::{TokenStream, TokenTree};
use std::{collections::BTreeSet, sync::OnceLock};
use syn::{
    ext::IdentExt,
    parse::{ParseStream, Parser, discouraged::Speculative},
    visit::{self, Visit},
};

const SDK_ROOT: &str = "crates/emp-modules/src/lib.rs";
const HOST_ROOT: &str = "crates/emp-app/src/modules.rs";
const SDK_EXPORTS: &[&str] = &[
    "Command",
    "GatewayIdentity",
    "Module",
    "aggregate",
    "decision",
    "gateway",
    "team",
    "worker",
    "workspace",
];
const SDK: &[&str] = &["emp_modules"];
const HOST: &[&str] = &["emp_app", "modules"];
const HOST_EXPORTS: &[(&str, &str, &str)] = &[
    ("aero", "Call", "Call"),
    ("aero", "CallParent", "CallParent"),
    ("aero", "Callers", "Callers"),
    ("aero", "aero_callback", "aero_callback"),
    ("gateway", "GatewayClients", "GatewayClients"),
    ("policy", "legacy_policy", "legacy_policy"),
    ("runtime", "legacy_runtime", "legacy_runtime"),
    ("team", "RequestDenied", "TeamRequestDenied"),
    ("team", "TeamState", "TeamState"),
    ("url", "legacy_url", "legacy_url"),
];
const ENTRY_FILES: &[&str] = &[
    "crates/emp-app/src/api/compact.rs",
    "crates/emp-app/src/api/realtime/call.rs",
    "crates/emp-app/src/api/responses.rs",
    "crates/emp-app/src/api/search.rs",
    "crates/emp-app/src/api/websocket.rs",
    "crates/emp-app/src/app.rs",
    "crates/emp-app/src/lifecycle/startup.rs",
    "crates/emp-app/src/modules/registry.rs",
    "crates/emp-app/src/server/http/catalog.rs",
    "crates/emp-app/src/server/http/gateway.rs",
    "crates/emp-app/src/server/http/inference.rs",
    "crates/emp-app/src/server/http/migration.rs",
    "crates/emp-app/src/server/http/modules.rs",
    "crates/emp-app/src/server/http/proxy.rs",
    "crates/emp-app/src/server/http/stream.rs",
    "crates/emp-app/src/server/http/team.rs",
    "crates/emp-app/src/services/accounts.rs",
    "crates/emp-app/src/services/catalog.rs",
    "crates/emp-app/src/services/catalog/accounts/pipeline.rs",
    "crates/emp-app/src/services/catalog/sources.rs",
    "crates/emp-app/src/services/configuration/publication.rs",
    "crates/emp-app/src/services/configuration/settings.rs",
    "crates/emp-app/src/services/migration.rs",
    "crates/emp-app/src/services/modules.rs",
    "crates/emp-app/src/services/modules/packages.rs",
    "crates/emp-app/src/services/native/auth.rs",
    "crates/emp-app/src/services/native/images.rs",
    "crates/emp-app/src/services/native/images/routing.rs",
    "crates/emp-app/src/services/native/images/routing/selection.rs",
    "crates/emp-app/src/services/native_login/credentials.rs",
    "crates/emp-app/src/services/quota.rs",
    "crates/emp-app/src/services/quota/commands.rs",
    "crates/emp-app/src/services/request_outcome.rs",
    "crates/emp-app/src/services/request_outcome/recording.rs",
    "crates/emp-app/src/services/request_preparation.rs",
    "crates/emp-app/src/tests/module_process_contract/registry.rs",
    "crates/emp-app/src/tray/mod.rs",
];

const LEGACY_FILES: &[&str] = &[
    "crates/emp-app/src/server/http/tests.rs",
    "crates/emp-app/src/server/http/tests/catalog_writes.rs",
    "crates/emp-app/src/server/http/tests/drain.rs",
    "crates/emp-app/src/server/http/tests/inference.rs",
    "crates/emp-app/src/server/http/tests/lifecycle.rs",
    "crates/emp-app/src/server/http/tests/module_writes.rs",
    "crates/emp-app/src/server/http/tests/team_writes.rs",
    "crates/emp-app/src/services/quota/locks_tests.rs",
    "crates/emp-app/src/startup_recovery/tests.rs",
    "crates/emp-app/src/tests/catalog_api_contract/routes.rs",
    "crates/emp-mod-aggregate/src/lib.rs",
    "crates/emp-mod-aggregate/src/main.rs",
    "crates/emp-mod-decision/src/lib.rs",
    "crates/emp-mod-decision/src/main.rs",
    "crates/emp-mod-gateway/src/lib.rs",
    "crates/emp-mod-gateway/src/main.rs",
    "crates/emp-mod-team/src/lib.rs",
    "crates/emp-mod-team/src/main.rs",
    "crates/emp-mod-team/src/server/accounts.rs",
    "crates/emp-mod-team/src/server/audit.rs",
    "crates/emp-mod-team/src/server/backup.rs",
    "crates/emp-mod-team/src/server/enrollment.rs",
    "crates/emp-mod-team/src/server/mod.rs",
    "crates/emp-mod-team/src/server/profiles.rs",
    "crates/emp-mod-team/src/server/shares.rs",
    "crates/emp-mod-team/src/server/tests.rs",
    "crates/emp-mod-team/src/server/usage.rs",
    "crates/emp-mod-team/src/server/weekly_budget.rs",
    "xtask/src/package.rs",
    "xtask/src/release.rs",
    "xtask/src/smoke.rs",
];

type ModulePath = Vec<String>;
type ForwardedPaths = BTreeSet<ModulePath>;

enum Reference<'ast> {
    Path,
    Glob {
        public: bool,
    },
    Named {
        name: &'ast syn::Ident,
        public: bool,
    },
}

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    if !path.ends_with(".rs")
        || path.starts_with("crates/emp-app/src/modules/legacy_v2/")
        || path.starts_with("crates/emp-modules/src/legacy_v2/")
    {
        return Ok(());
    }
    static FORWARDED: OnceLock<Result<ForwardedPaths>> = OnceLock::new();
    let forwarded = FORWARDED
        .get_or_init(|| forwarded_paths(&crate::project_root()))
        .as_ref()
        .map_err(String::clone)?;
    check_with_forwarded(path, source, forwarded, errors)
}

fn check_with_forwarded(
    path: &str,
    source: &str,
    forwarded: &ForwardedPaths,
    errors: &mut Vec<String>,
) -> Result {
    let syntax = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    let mut visitor = LegacyImports::new(path, &syntax);
    visitor.forwarded = Some(forwarded);
    visitor.visit_file(&syntax);
    errors.extend(visitor.lines.into_iter().map(|line| {
        format!(
            "[legacy-v2-imports] {path}:{line}: API2 只能由兼容层和现有过渡入口引用，禁止新增引用或重导出"
        )
    }));
    Ok(())
}

fn forwarded_paths(root: &std::path::Path) -> Result<ForwardedPaths> {
    let mut declarations = Vec::new();
    for path in [SDK_ROOT, HOST_ROOT]
        .into_iter()
        .chain(ENTRY_FILES.iter().chain(LEGACY_FILES).copied())
    {
        if root.join(path).is_file() {
            let source = super::read(root, path)?;
            let syntax = syn::parse_file(&source).map_err(|error| format!("{path}: {error}"))?;
            let mut visitor = LegacyImports::new(path, &syntax);
            visitor.visit_file(&syntax);
            declarations.extend(visitor.declarations);
        }
    }
    Ok(legacy_exports(declarations))
}

fn legacy_exports(mut declarations: Vec<(ModulePath, ModulePath)>) -> ForwardedPaths {
    let mut forwarded = BTreeSet::new();
    loop {
        let count = forwarded.len();
        declarations.retain(|(export, source)| {
            if legacy_path(source, false, &forwarded) {
                forwarded.insert(export.clone());
                false
            } else {
                true
            }
        });
        if forwarded.len() == count {
            return forwarded;
        }
    }
}

fn legacy_path(path: &[String], entire_module: bool, forwarded: &ForwardedPaths) -> bool {
    module_tail(path, SDK).is_some_and(|tail| {
        tail.first().map_or(entire_module, |name| {
            name == "legacy_v2" || SDK_EXPORTS.contains(&name.as_str())
        })
    }) || module_tail(path, HOST).is_some_and(|tail| {
        tail.first().map_or(entire_module, |name| {
            name == "legacy_v2" || HOST_EXPORTS.iter().any(|&(_, _, alias)| alias == name)
        })
    }) || (1..=path.len()).any(|len| forwarded.contains(&path[..len]))
        || (entire_module
            && forwarded
                .iter()
                .any(|export| export.len() == path.len() + 1 && export.starts_with(path)))
}

fn module_tail<'path>(path: &'path [String], module: &[&str]) -> Option<&'path [String]> {
    (path.get(..module.len())? == module).then_some(&path[module.len()..])
}

fn approved_export(module: &[String], source: &[String], exported_as: &str) -> bool {
    if module == SDK
        && let Some([legacy, symbol]) = module_tail(source, SDK)
    {
        return legacy == "legacy_v2"
            && symbol == exported_as
            && SDK_EXPORTS.contains(&exported_as);
    }
    if module == HOST
        && let Some([legacy, submodule, symbol]) = module_tail(source, HOST)
    {
        return legacy == "legacy_v2"
            && HOST_EXPORTS.contains(&(submodule.as_str(), symbol.as_str(), exported_as));
    }
    false
}

struct LegacyImports<'source> {
    imports: Imports<'source>,
    crate_name: String,
    file: &'source str,
    allowed: bool,
    forwarding_entry: bool,
    forwarded: Option<&'source ForwardedPaths>,
    declarations: Vec<(ModulePath, ModulePath)>,
    lines: BTreeSet<usize>,
}

impl<'source> LegacyImports<'source> {
    fn new(path: &'source str, syntax: &syn::File) -> Self {
        let crate_name = match path.split('/').collect::<Vec<_>>().as_slice() {
            ["crates", name, "src", ..] | [name, "src", ..] => name.replace('-', "_"),
            _ => String::new(),
        };
        let forwarding_entry = matches!(path, SDK_ROOT | HOST_ROOT);
        Self {
            imports: Imports::file(path, &syntax.items),
            crate_name,
            file: path,
            allowed: forwarding_entry || LEGACY_FILES.contains(&path),
            forwarding_entry,
            forwarded: None,
            declarations: Vec::new(),
            lines: BTreeSet::new(),
        }
    }

    fn allowed_entry(&self, source: &[String]) -> bool {
        if !ENTRY_FILES.contains(&self.file) {
            return false;
        }
        if let Some([name, ..]) = module_tail(source, SDK) {
            return name == "Module";
        }
        match module_tail(source, HOST) {
            Some([name, ..]) => match name.as_str() {
                "aero_callback" | "legacy_policy" | "legacy_runtime" | "legacy_url" => true,
                "legacy_v2" => source.get(HOST.len() + 1..).is_some_and(|tail| {
                    tail == ["runtime", "ActiveWorker"]
                        && self.file == "crates/emp-app/src/modules/registry.rs"
                }),
                "Callers" | "GatewayClients" | "TeamState" => {
                    self.file == "crates/emp-app/src/app.rs"
                }
                "Call" | "CallParent" => self.file == "crates/emp-app/src/server/http/stream.rs",
                "TeamRequestDenied" => {
                    self.file == "crates/emp-app/src/services/request_preparation.rs"
                }
                _ => false,
            },
            _ => false,
        }
    }

    fn check_path(&mut self, path: &syn::Path, reference: Reference<'_>) {
        let (entire_module, public, export) = match reference {
            Reference::Path => (false, false, None),
            Reference::Glob { public } => (true, public, None),
            Reference::Named { name, public } => (public, public, Some(name)),
        };
        if self.forwarded.is_some() && self.allowed && !public {
            return;
        }
        let source = self
            .imports
            .qualify(path, &self.crate_name, &["emp_app", "emp_modules"]);
        let Some(forwarded) = self.forwarded else {
            if let Some(name) = export {
                let mut module = self.imports.module_path(&self.crate_name);
                module.push(name.unraw().to_string());
                self.declarations.push((module, source));
            }
            return;
        };
        if legacy_path(&source, entire_module, forwarded)
            && (public || !self.allowed_entry(&source))
            && !export.is_some_and(|name| {
                self.forwarding_entry
                    && approved_export(
                        &self.imports.module_path(&self.crate_name),
                        &source,
                        &name.unraw().to_string(),
                    )
            })
        {
            self.lines
                .insert(path.segments[0].ident.span().start().line);
        }
    }

    fn macro_tokens(&mut self, tokens: TokenStream) {
        let parse = |input: ParseStream| {
            while !input.is_empty() {
                let mut candidate = input.fork();
                let target = candidate.parse::<syn::TypePath>().or_else(|_| {
                    candidate = input.fork();
                    let expression = candidate.parse::<syn::ExprPath>()?;
                    Ok::<_, syn::Error>(syn::TypePath {
                        qself: expression.qself,
                        path: expression.path,
                    })
                });
                if let Ok(target) = target {
                    input.advance_to(&candidate);
                    if target.path.leading_colon.is_some() || target.path.segments.len() > 1 {
                        self.check_path(&target.path, Reference::Path);
                    }
                    if let Some(qualified) = &target.qself {
                        self.visit_type(&qualified.ty);
                    }
                    for segment in &target.path.segments {
                        self.visit_path_arguments(&segment.arguments);
                    }
                } else if let TokenTree::Group(group) = input.parse()? {
                    self.macro_tokens(group.stream());
                }
            }
            Ok(())
        };
        parse.parse2(tokens).expect("parser consumes every token");
    }
}

impl<'ast> Visit<'ast> for LegacyImports<'_> {
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let public = !matches!(item.vis, syn::Visibility::Inherited);
        use_paths(item, |path, name| {
            self.check_path(
                path,
                match name {
                    Some(name) => Reference::Named { name, public },
                    None => Reference::Glob { public },
                },
            );
        });
    }

    fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
        let public = !matches!(item.vis, syn::Visibility::Inherited);
        let name = item.rename.as_ref().map_or(&item.ident, |(_, alias)| alias);
        let mut path: syn::Path = item.ident.clone().into();
        path.leading_colon = Some(syn::Token![::](item.ident.span()));
        self.check_path(&path, Reference::Named { name, public });
    }

    fn visit_item_type(&mut self, item: &'ast syn::ItemType) {
        if let Some(target) = type_path(&item.ty) {
            self.check_path(
                &target.path,
                Reference::Named {
                    name: &item.ident,
                    public: !matches!(item.vis, syn::Visibility::Inherited),
                },
            );
        }
        if self.forwarded.is_some() {
            visit::visit_item_type(self, item);
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        if self.forwarded.is_some() && !self.allowed {
            self.check_path(path, Reference::Path);
            visit::visit_path(self, path);
        }
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if module.content.is_some() {
            self.imports.enter_module(module);
            visit::visit_item_mod(self, module);
            self.imports.leave_scope();
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        if self.forwarded.is_some() {
            self.imports.enter_block(block);
            visit::visit_block(self, block);
            self.imports.leave_scope();
        }
    }

    fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
        if self.forwarded.is_some() && !self.allowed {
            self.macro_tokens(invocation.tokens.clone());
            visit::visit_macro(self, invocation);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SDK_ROOT, check, check_with_forwarded, forwarded_paths};
    use std::fs;

    #[test]
    fn rejects_legacy_imports_and_qualified_paths() {
        let source = "use emp_modules::{handshake, r#legacy_v2::Hello};\n\
                      fn probe() { crate::modules::legacy_v2::worker::open(); }";
        let path = "crates/emp-app/src/modules/probe.rs";
        let mut errors = Vec::new();
        check(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {path}:1:")));
        assert!(errors[1].starts_with(&format!("[legacy-v2-imports] {path}:2:")));
    }

    #[test]
    fn allows_existing_protocol_fixtures_and_unrelated_sdk_imports() {
        let mut errors = Vec::new();
        check(
            "crates/emp-app/src/server/http/tests.rs",
            "use emp_modules::legacy_v2::{HOST_API, Hello};",
            &mut errors,
        )
        .unwrap();
        check(
            "crates/emp-app/src/modules/probe.rs",
            "use emp_modules::{handshake, manifest};",
            &mut errors,
        )
        .unwrap();
        check(
            super::SDK_ROOT,
            "pub use legacy_v2::{Command, Module};",
            &mut errors,
        )
        .unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn rejects_aliases_that_forward_legacy_exports() {
        let source = "use emp_modules::{self as sdk};\n\
                      pub use sdk::*;\n\
                      use sdk::legacy_v2 as wire;\n\
                      pub(crate) use wire::Hello;";
        let path = "crates/emp-app/src/server/http/tests.rs";
        let mut errors = Vec::new();
        check(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {path}:2:")));
        assert!(errors[1].starts_with(&format!("[legacy-v2-imports] {path}:4:")));
        check(
            super::SDK_ROOT,
            "pub use legacy_v2 as old_wire;",
            &mut errors,
        )
        .unwrap();
        assert_eq!(errors.len(), 3, "{errors:?}");
        assert!(errors[2].starts_with("[legacy-v2-imports] crates/emp-modules/src/lib.rs:1:"));
    }

    #[test]
    fn rejects_relative_api2_paths_and_parent_globs() {
        for (path, source, line) in [
            (
                "crates/emp-app/src/modules/hooks.rs",
                "use super::TeamState;",
                1,
            ),
            (
                "crates/emp-app/src/modules/hooks.rs",
                "use super::*;\nfn probe(_: TeamState) {}",
                1,
            ),
            (
                "crates/emp-app/src/modules/hooks.rs",
                "use super::{self as host};\nfn probe(_: host::TeamState) {}",
                2,
            ),
            (
                "crates/emp-app/src/modules/hooks.rs",
                "mod nested { use super::super::TeamState; }",
                1,
            ),
            (
                "crates/emp-app/src/lib.rs",
                "use self::modules::TeamState;",
                1,
            ),
            (
                "crates/emp-app/src/modules/hooks/mod.rs",
                "use super::TeamState;",
                1,
            ),
            (
                "crates/emp-modules/src/handshake.rs",
                "fn probe(_: crate::Module) {}",
                1,
            ),
        ] {
            let mut errors = Vec::new();
            check(path, source, &mut errors).unwrap();
            assert_eq!(errors.len(), 1, "{source}: {errors:?}");
            assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {path}:{line}:")));
        }
    }

    #[test]
    fn rejects_visible_type_aliases_and_their_consumers() {
        let directory = emp_test_support::fixture_dir().unwrap();
        let declaring = "crates/emp-app/src/services/modules.rs";
        let source = "pub(crate) type CompatHello = emp_modules::legacy_v2::Hello;";
        let file = directory.path().join(declaring);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, source).unwrap();

        let forwarded = forwarded_paths(directory.path()).unwrap();
        let mut errors = Vec::new();
        let consumer = "crates/emp-app/src/modules/hooks.rs";
        check_with_forwarded(declaring, source, &forwarded, &mut errors).unwrap();
        check_with_forwarded(
            consumer,
            "use crate::services::modules::CompatHello;",
            &forwarded,
            &mut errors,
        )
        .unwrap();
        assert_eq!(errors.len(), 2, "{errors:?}");
        assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {declaring}:1:")));
        assert!(errors[1].starts_with(&format!("[legacy-v2-imports] {consumer}:1:")));
    }

    #[test]
    fn matches_sdk_root_exports_by_module_source_and_name() {
        let source = "pub use crate::legacy_v2 as workspace;\n\
                      pub mod compat { pub use crate::legacy_v2::workspace; }\n\
                      pub mod wrong { pub use crate::legacy_v2 as workspace; }\n\
                      pub use crate::legacy_v2::worker as team;\n\
                      pub use crate::legacy_v2::{Command, Module};";
        let mut errors = Vec::new();
        check(SDK_ROOT, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 4, "{errors:?}");
        for (error, line) in errors.iter().zip(1..=4) {
            assert!(error.starts_with(&format!("[legacy-v2-imports] {SDK_ROOT}:{line}:")));
        }
    }

    #[test]
    fn checks_macro_paths_without_flagging_local_identifiers() {
        let source = "use emp_modules as sdk;\n\
                      fn probe(legacy_v2: bool) {\n\
                          json!(emp_modules::Module::Team);\n\
                          json!({\"module\": sdk::Module::Team});\n\
                          json!(legacy_v2);\n\
                          assert!(emp_modules::legacy_v2::HOST_API < 3);\n\
                      }";
        let path = "crates/emp-app/src/modules/hooks.rs";
        let mut errors = Vec::new();
        check(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 3, "{errors:?}");
        for (error, line) in errors.iter().zip([3, 4, 6]) {
            assert!(error.starts_with(&format!("[legacy-v2-imports] {path}:{line}:")));
        }
    }

    #[test]
    fn rejects_new_files_in_legacy_module_crates() {
        let path = "crates/emp-mod-decision/src/api3.rs";
        let mut errors = Vec::new();
        check(path, "pub use emp_modules::legacy_v2::*;", &mut errors).unwrap();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert!(errors[0].starts_with(&format!("[legacy-v2-imports] {path}:1:")));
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
                check(&path, &fs::read_to_string(file).unwrap(), &mut errors).unwrap();
            }
        }
        errors.sort();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }
}
