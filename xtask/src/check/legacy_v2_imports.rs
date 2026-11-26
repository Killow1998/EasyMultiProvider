use super::{Result, imports::Imports};
use proc_macro2::{TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::{
    ext::IdentExt,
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
const HOST_EXPORTS: &[&str] = &[
    "AeroEndpoint",
    "Call",
    "CallParent",
    "Callers",
    "DecisionDiscovery",
    "GatewayClients",
    "TeamCommand",
    "TeamFailure",
    "TeamRequestDenied",
    "TeamState",
    "Worker",
    "augment_aero_catalog",
    "augment_aero_public",
    "discover_decision",
    "execute_decision",
    "panel_entry",
    "relay_aero",
    "resolve_aggregate",
    "selected_aero_config",
    "serve_aero_websocket",
    "validate_aero_update",
    "validate_decision_headers",
];
const TRANSITION_FILES: &[&str] = &[
    "crates/emp-app/src/api/compact.rs",
    "crates/emp-app/src/api/responses.rs",
    "crates/emp-app/src/api/search.rs",
    "crates/emp-app/src/api/team.rs",
    "crates/emp-app/src/api/websocket.rs",
    "crates/emp-app/src/app.rs",
    "crates/emp-app/src/lifecycle/startup.rs",
    "crates/emp-app/src/server/http/catalog.rs",
    "crates/emp-app/src/server/http/inference.rs",
    "crates/emp-app/src/server/http/migration.rs",
    "crates/emp-app/src/server/http/modules.rs",
    "crates/emp-app/src/server/http/proxy.rs",
    "crates/emp-app/src/server/http/stream.rs",
    "crates/emp-app/src/server/http/team.rs",
    "crates/emp-app/src/server/http/tests.rs",
    "crates/emp-app/src/server/http/tests/catalog_writes.rs",
    "crates/emp-app/src/server/http/tests/drain.rs",
    "crates/emp-app/src/server/http/tests/inference.rs",
    "crates/emp-app/src/server/http/tests/lifecycle.rs",
    "crates/emp-app/src/server/http/tests/module_writes.rs",
    "crates/emp-app/src/server/http/tests/team_writes.rs",
    "crates/emp-app/src/server/team_discovery.rs",
    "crates/emp-app/src/services/catalog.rs",
    "crates/emp-app/src/services/configuration/publication.rs",
    "crates/emp-app/src/services/configuration/settings.rs",
    "crates/emp-app/src/services/modules.rs",
    "crates/emp-app/src/services/modules/packages.rs",
    "crates/emp-app/src/services/native/auth.rs",
    "crates/emp-app/src/services/native/images/routing.rs",
    "crates/emp-app/src/services/native/images/routing/selection.rs",
    "crates/emp-app/src/services/quota.rs",
    "crates/emp-app/src/services/quota/locks_tests.rs",
    "crates/emp-app/src/services/request_outcome/recording.rs",
    "crates/emp-app/src/services/request_preparation.rs",
    "crates/emp-app/src/startup_recovery/tests.rs",
    "crates/emp-app/src/tests/catalog_api_contract/routes.rs",
    "crates/emp-app/src/tests/native_api_contract/images.rs",
    "xtask/src/package.rs",
    "xtask/src/release.rs",
    "xtask/src/smoke.rs",
];

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    if !path.ends_with(".rs")
        || path.starts_with("crates/emp-app/src/modules/legacy_v2/")
        || path.starts_with("crates/emp-modules/src/legacy_v2/")
        || path.strip_prefix("crates/").is_some_and(|path| {
            matches!(
                path.split('/').next(),
                Some("emp-mod-aggregate" | "emp-mod-decision" | "emp-mod-gateway" | "emp-mod-team")
            )
        })
    {
        return Ok(());
    }
    let facade_exports = match path {
        SDK_ROOT => SDK_EXPORTS,
        HOST_ROOT => HOST_EXPORTS,
        _ => &[],
    };
    let syntax = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    let mut visitor = LegacyImports {
        imports: Imports::file(path, &syntax.items),
        allowed: !facade_exports.is_empty() || TRANSITION_FILES.contains(&path),
        facade_exports,
        lines: BTreeSet::new(),
    };
    visitor.visit_file(&syntax);
    errors.extend(visitor.lines.into_iter().map(|line| {
        format!(
            "[legacy-v2-imports] {path}:{line}: API2 只能由兼容层和现有过渡入口引用，禁止新增引用或重导出"
        )
    }));
    Ok(())
}

struct LegacyImports<'source> {
    imports: Imports<'source>,
    allowed: bool,
    facade_exports: &'static [&'static str],
    lines: BTreeSet<usize>,
}

impl LegacyImports<'_> {
    fn check_path(&mut self, path: &syn::Path, glob: bool, reexport: bool) {
        let path_names = self.imports.resolve(path);
        let names: Vec<_> = path_names.iter().map(String::as_str).collect();
        let (exports, tail) = match names.as_slice() {
            ["emp_modules", rest @ ..] => (SDK_EXPORTS, rest),
            ["crate", "modules", rest @ ..] | ["modules", rest @ ..] => (HOST_EXPORTS, rest),
            _ => (&[][..], &[][..]),
        };
        let exposes_root = !exports.is_empty() && tail.is_empty() && (glob || reexport);
        if (!self.allowed || glob || reexport)
            && (names.contains(&"legacy_v2")
                || exposes_root
                || tail.first().is_some_and(|name| exports.contains(name)))
        {
            self.lines
                .insert(path.segments[0].ident.span().start().line);
        }
    }

    fn use_tree(&mut self, tree: &syn::UseTree, path: &mut syn::Path, reexport: bool) {
        let (ident, exported_as) = match tree {
            syn::UseTree::Path(part) => {
                path.segments.push(part.ident.clone().into());
                self.use_tree(&part.tree, path, reexport);
                path.segments.pop();
                path.segments.pop_punct();
                return;
            }
            syn::UseTree::Group(group) => {
                for part in &group.items {
                    self.use_tree(part, path, reexport);
                }
                return;
            }
            syn::UseTree::Glob(_) => (None, None),
            syn::UseTree::Name(part) => (Some(&part.ident), Some(&part.ident)),
            syn::UseTree::Rename(part) => (Some(&part.ident), Some(&part.rename)),
        };
        let leaf = ident.filter(|ident| *ident != "self");
        if let Some(leaf) = leaf {
            path.segments.push(leaf.clone().into());
        }
        if !path.segments.is_empty() {
            let approved_export = exported_as.is_some_and(|name| {
                self.facade_exports
                    .contains(&name.unraw().to_string().as_str())
            });
            self.check_path(path, ident.is_none(), reexport && !approved_export);
        }
        if leaf.is_some() {
            path.segments.pop();
            path.segments.pop_punct();
        }
    }

    fn macro_tokens(&mut self, tokens: TokenStream) {
        for token in tokens {
            match token {
                TokenTree::Ident(ident) if ident.unraw() == "legacy_v2" => {
                    self.lines.insert(ident.span().start().line);
                }
                TokenTree::Group(group) => self.macro_tokens(group.stream()),
                _ => {}
            }
        }
    }
}

impl<'ast> Visit<'ast> for LegacyImports<'_> {
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        let mut path = syn::Path {
            leading_colon: item.leading_colon,
            segments: Default::default(),
        };
        self.use_tree(
            &item.tree,
            &mut path,
            !matches!(item.vis, syn::Visibility::Inherited),
        );
    }

    fn visit_item_extern_crate(&mut self, item: &'ast syn::ItemExternCrate) {
        self.check_path(
            &item.ident.clone().into(),
            false,
            !matches!(item.vis, syn::Visibility::Inherited),
        );
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.check_path(path, false, false);
        visit::visit_path(self, path);
    }

    fn visit_item_mod(&mut self, module: &'ast syn::ItemMod) {
        if module.content.is_some() {
            self.imports.enter_module(module);
            visit::visit_item_mod(self, module);
            self.imports.leave_scope();
        }
    }

    fn visit_block(&mut self, block: &'ast syn::Block) {
        self.imports.enter_block(block);
        visit::visit_block(self, block);
        self.imports.leave_scope();
    }

    fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
        if !self.allowed {
            self.macro_tokens(invocation.tokens.clone());
        }
        visit::visit_macro(self, invocation);
    }
}

#[cfg(test)]
mod tests {
    use super::check;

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
}
