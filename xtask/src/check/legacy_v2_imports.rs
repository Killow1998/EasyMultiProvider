//! API2 的单文件规则：crates/ 下非许可文件禁止直写 emp_modules 的旧入口，
//! 包括分组导入和宏 token；任意 Rust 文件均禁止给 emp_modules crate 取别名。
//! SDK 内部的旧路径按文件及内联模块的位置判定，兼容层内部除外。
//! SDK lib.rs 的九项公开导出须在根模块按登记的来源和名称重导出；
//! 其他公开名称不得来自 legacy_v2。许可只豁免第一条的路径限制。
//! 跨文件的名称及别名、通配导入带入的名字、类型别名的泛型实参、Cargo target、
//! 过程宏生成代码、include!、#[path] 和构建脚本生成源码不在规则范围内。
//! 宿主私有类型由 Rust 可见性约束，SDK 公开类型和旧模组由评审覆盖上述范围。

use super::Result;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::ToTokens as _;
use std::collections::BTreeSet;
use syn::{
    Ident, Item, Visibility,
    ext::IdentExt as _,
    parse::{ParseStream, Parser as _},
    visit::{self, Visit},
};

const SDK_SRC: &str = "crates/emp-modules/src/";
const SDK_ROOT: &str = "crates/emp-modules/src/lib.rs";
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
const LEGACY_FILES: &[&str] = &[
    "crates/emp-app/src/app.rs",
    "crates/emp-app/src/modules/registry.rs",
    "crates/emp-app/src/server/http/modules.rs",
    "crates/emp-app/src/services/configuration/publication.rs",
    "crates/emp-app/src/services/modules.rs",
    "crates/emp-app/src/services/modules/packages.rs",
    "crates/emp-app/src/server/http/tests.rs",
    "crates/emp-app/src/server/http/tests/catalog_writes.rs",
    "crates/emp-app/src/server/http/tests/drain.rs",
    "crates/emp-app/src/server/http/tests/module_writes.rs",
    "crates/emp-app/src/server/http/tests/team_writes.rs",
    "crates/emp-app/src/services/quota/locks_tests.rs",
    "crates/emp-app/src/server/http/tests/websocket.rs",
    "crates/emp-app/src/startup_recovery/tests.rs",
    "crates/emp-app/src/tests/catalog_api_contract/routes.rs",
    "crates/emp-app/src/tests/gateway_contract.rs",
    "crates/emp-app/src/tests/module_process_contract/registry.rs",
    "crates/emp-app/src/tests/native_api_contract/images.rs",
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
];

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    let Some(file) = path.strip_suffix(".rs") else {
        return Ok(());
    };
    let module = file
        .strip_prefix(SDK_SRC)
        .filter(|module| module.split('/').next() != Some("legacy_v2"));
    let mentions_sdk = source.contains("emp_modules");
    if module.is_none() && !mentions_sdk {
        return Ok(());
    }
    let syntax = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    let mut lines = BTreeSet::new();
    if mentions_sdk {
        let check_paths = path.starts_with("crates/")
            && !path.starts_with("crates/emp-app/src/modules/legacy_v2/")
            && !LEGACY_FILES.contains(&path);
        sdk_tokens(syntax.to_token_stream(), check_paths, &mut lines);
    }

    if let Some(module) = module {
        let mut depth = module.split('/').count();
        if path == SDK_ROOT || module.ends_with("/mod") {
            depth -= 1;
        }
        SdkPaths {
            depth,
            check_exports: path == SDK_ROOT,
            lines: &mut lines,
        }
        .visit_file(&syntax);
    }
    errors.extend(lines.into_iter().map(|line| {
        format!("[legacy-v2-imports] {path}:{line}: API2 路径、SDK crate 别名或 SDK 根导出不符合兼容层约定")
    }));
    Ok(())
}

fn registered(name: &Ident) -> bool {
    SDK_EXPORTS.contains(&name.unraw().to_string().as_str())
}

fn legacy_name(name: &Ident) -> bool {
    name.unraw() == "legacy_v2" || registered(name)
}

fn punct(token: &TokenTree, character: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == character)
}

fn after_colons(tokens: &[TokenTree]) -> Option<&[TokenTree]> {
    match tokens {
        [first, second, rest @ ..] if punct(first, ':') && punct(second, ':') => Some(rest),
        _ => None,
    }
}

fn follows_path_segment(tokens: &[TokenTree]) -> bool {
    let [.., base, first, second] = tokens else {
        return false;
    };
    punct(first, ':')
        && punct(second, ':')
        && matches!(base, TokenTree::Ident(name)
            if ["crate", "self", "super", "Self"].iter().any(|word| name == word)
                || syn::parse2::<Ident>(base.clone().into()).is_ok())
}

fn use_paths(
    tokens: &[TokenTree],
    path: &mut Vec<Ident>,
    visit: &mut impl FnMut(&[Ident], Option<&Ident>, bool),
) {
    match after_colons(tokens).unwrap_or(tokens) {
        [TokenTree::Group(group)] if group.delimiter() == Delimiter::Brace => {
            if group.stream().is_empty() {
                visit(path, None, false);
            }
            let members: Vec<_> = group.stream().into_iter().collect();
            for member in members.split(|token| punct(token, ',')) {
                use_paths(member, path, visit);
            }
        }
        [TokenTree::Ident(name), tail @ ..] => {
            if let Some(rest) = after_colons(tail) {
                path.push(name.clone());
                use_paths(rest, path, visit);
                path.pop();
            } else {
                let pushed = name != "self";
                if pushed {
                    path.push(name.clone());
                }
                if let [TokenTree::Ident(as_token), TokenTree::Ident(alias)] = tail
                    && as_token == "as"
                {
                    visit(path, Some(alias), true);
                } else if tail.is_empty() {
                    visit(path, path.last(), false);
                }
                if pushed {
                    path.pop();
                }
            }
        }
        [star] if punct(star, '*') => visit(path, None, false),
        _ => {}
    }
}

fn sdk_tokens(stream: TokenStream, check_paths: bool, lines: &mut BTreeSet<usize>) {
    let tokens: Vec<_> = stream.into_iter().collect();
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        let tail = &tokens[index + 1..];
        let before = &tokens[..index];
        match token {
            TokenTree::Group(group) => sdk_tokens(group.stream(), check_paths, lines),
            TokenTree::Ident(keyword) if keyword == "use" => {
                if let Some(end) = tail.iter().position(|token| punct(token, ';'))
                    && !tail.first().is_some_and(|token| punct(token, '<'))
                {
                    use_paths(&tail[..end], &mut Vec::new(), &mut |path, _, renamed| {
                        if let [sdk, rest @ ..] = path
                            && sdk.unraw() == "emp_modules"
                            && ((rest.is_empty() && renamed)
                                || (check_paths && rest.first().is_some_and(legacy_name)))
                        {
                            lines.insert(sdk.span().start().line);
                        }
                    });
                    index += end + 1;
                }
            }
            TokenTree::Ident(sdk) if sdk.unraw() == "emp_modules" => {
                let extern_alias = matches!(before, [.., TokenTree::Ident(extern_token), TokenTree::Ident(crate_token)] if extern_token == "extern" && crate_token == "crate")
                    && matches!(tail.first(), Some(TokenTree::Ident(as_token)) if as_token == "as");
                if extern_alias
                    || (check_paths
                        && !follows_path_segment(before)
                        && matches!(after_colons(tail), Some([TokenTree::Ident(name), ..]) if legacy_name(name)))
                {
                    lines.insert(sdk.span().start().line);
                }
            }
            _ => {}
        }
        index += 1;
    }
}

struct SdkPaths<'a> {
    depth: usize,
    check_exports: bool,
    lines: &'a mut BTreeSet<usize>,
}

impl SdkPaths<'_> {
    fn root_path<'a>(&self, path: &'a [Ident]) -> &'a [Ident] {
        match path {
            [prefix, rest @ ..] if prefix == "crate" => rest,
            _ => {
                let path = match path {
                    [prefix, rest @ ..] if prefix == "self" => rest,
                    _ => path,
                };
                let parents = path.iter().take_while(|name| *name == "super").count();
                if self.depth == parents {
                    &path[parents..]
                } else {
                    &[]
                }
            }
        }
    }

    fn imports(&mut self, tokens: TokenStream, public: bool) {
        let tokens: Vec<_> = tokens.into_iter().collect();
        use_paths(&tokens, &mut Vec::new(), &mut |source, name, _| {
            let root = self.root_path(source);
            let approved = self.check_exports
                && public
                && self.depth == 0
                && matches!((root, name), ([legacy, symbol], Some(name))
                    if legacy.unraw() == "legacy_v2" && symbol.unraw() == name.unraw() && registered(name));
            if !approved
                && (root.first().is_some_and(legacy_name)
                    || (self.check_exports && public && name.is_some_and(registered)))
                && let Some(first) = source.first()
            {
                self.lines.insert(first.span().start().line);
            }
        });
    }
}

impl<'ast> Visit<'ast> for SdkPaths<'_> {
    fn visit_item(&mut self, item: &'ast Item) {
        match item {
            Item::Use(item) => self.imports(
                item.tree.to_token_stream(),
                matches!(item.vis, Visibility::Public(_)),
            ),
            Item::Verbatim(tokens) => {
                let parse_import = |input: ParseStream| {
                    input.call(syn::Attribute::parse_outer)?;
                    let visibility = input.parse::<Visibility>()?;
                    input.parse::<syn::Token![use]>()?;
                    let tree: TokenStream = input.parse()?;
                    Ok((visibility, tree))
                };
                if let Ok((visibility, tree)) = parse_import.parse2(tokens.clone()) {
                    let mut tokens: Vec<_> = tree.into_iter().collect();
                    tokens.pop();
                    self.imports(
                        tokens.into_iter().collect(),
                        matches!(visibility, Visibility::Public(_)),
                    );
                }
            }
            Item::Macro(item)
                if self.check_exports
                    && item
                        .attrs
                        .iter()
                        .any(|attr| attr.path().is_ident("macro_export")) =>
            {
                if let Some(name) = &item.ident
                    && registered(name)
                {
                    self.lines.insert(name.span().start().line);
                }
            }
            _ => {
                let declared = match item {
                    Item::Const(item) => Some((&item.ident, &item.vis)),
                    Item::Enum(item) => Some((&item.ident, &item.vis)),
                    Item::ExternCrate(item) => Some((
                        item.rename.as_ref().map_or(&item.ident, |(_, alias)| alias),
                        &item.vis,
                    )),
                    Item::Fn(item) => Some((&item.sig.ident, &item.vis)),
                    Item::Mod(item) => Some((&item.ident, &item.vis)),
                    Item::Static(item) => Some((&item.ident, &item.vis)),
                    Item::Struct(item) => Some((&item.ident, &item.vis)),
                    Item::Trait(item) => Some((&item.ident, &item.vis)),
                    Item::TraitAlias(item) => Some((&item.ident, &item.vis)),
                    Item::Type(item) => Some((&item.ident, &item.vis)),
                    Item::Union(item) => Some((&item.ident, &item.vis)),
                    _ => None,
                };
                if self.check_exports
                    && let Some((name, Visibility::Public(_))) = declared
                    && registered(name)
                {
                    self.lines.insert(name.span().start().line);
                }
                visit::visit_item(self, item);
            }
        }
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if self.depth != 0 || item.ident.unraw() != "legacy_v2" {
            self.depth += 1;
            visit::visit_item_mod(self, item);
            self.depth -= 1;
        }
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let names: Vec<_> = path
            .segments
            .iter()
            .map(|segment| segment.ident.clone())
            .collect();
        if path.leading_colon.is_none() && self.root_path(&names).first().is_some_and(legacy_name) {
            self.lines.insert(names[0].span().start().line);
        }
        visit::visit_path(self, path);
    }
}

#[cfg(test)]
mod tests {
    use super::{SDK_ROOT, check};
    use std::fs;

    #[test]
    fn detects_sdk_paths_and_aliases_in_token_streams() {
        let source = r#"
use {::emp_modules::legacy_v2::Hello, std::fmt::Debug};
use emp_modules as sdk;
use emp_modules::{self as sdk_again, handshake};
extern crate emp_modules as external;
use other::{emp_modules::worker, Thing};
fn probe(legacy_v2: bool) {
    assert_eq!({ use emp_modules as sdk; sdk::legacy_v2::HOST_API }, 2);
    json!(emp_modules::Module::Team);
    json!(legacy_v2);
    json!(other::emp_modules::Module);
    json!(score > ::emp_modules::legacy_v2::HOST_API);
}
use emp_modules::legacy_v2::{};
"#;
        let path = "crates/emp-app/src/modules/probe.rs";
        let mut errors = Vec::new();
        check(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 8, "{errors:?}");
        for (error, line) in errors.iter().zip([2, 3, 4, 5, 8, 9, 12, 14]) {
            assert!(error.starts_with(&format!("[legacy-v2-imports] {path}:{line}:")));
        }
    }

    #[test]
    fn only_grandfathers_legacy_paths_in_listed_files() {
        for (path, source, expected) in [
            (
                "crates/emp-mod-decision/src/main.rs",
                "pub use emp_modules::legacy_v2::*;",
                0,
            ),
            (
                "crates/emp-mod-decision/src/api3.rs",
                "pub use emp_modules::legacy_v2::*;",
                1,
            ),
            (
                "crates/emp-mod-decision/src/main.rs",
                "extern crate emp_modules as sdk;",
                1,
            ),
            ("xtask/src/package.rs", "use emp_modules as sdk;", 1),
        ] {
            let mut errors = Vec::new();
            check(path, source, &mut errors).unwrap();
            assert_eq!(errors.len(), expected, "{path}: {errors:?}");
        }
    }

    #[test]
    fn checks_sdk_paths_relative_to_files_and_inline_modules() {
        let source =
            "use crate::Module;\nuse super::worker;\nmod inner { use super::super::team; }";
        let mut errors = Vec::new();
        let path = "crates/emp-modules/src/handshake.rs";
        check(path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 3, "{errors:?}");
        for (error, line) in errors.iter().zip(1..=3) {
            assert!(error.starts_with(&format!("[legacy-v2-imports] {path}:{line}:")));
        }
        errors.clear();
        check(
            "crates/emp-modules/src/legacy_v2/worker.rs",
            source,
            &mut errors,
        )
        .unwrap();
        assert!(errors.is_empty(), "{errors:?}");
    }

    #[test]
    fn matches_sdk_root_exports_by_module_source_and_name() {
        let source = "pub mod legacy_v2;\n\
                      pub use legacy_v2::{Command, Module};\n\
                      pub mod compat { pub use crate::legacy_v2 as workspace; }\n\
                      pub use crate::manifest as workspace;\n\
                      pub use crate::legacy_v2::worker as other;\n\
                      pub struct GatewayIdentity;";
        let mut errors = Vec::new();
        check(SDK_ROOT, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 4, "{errors:?}");
        for (error, line) in errors.iter().zip(3..=6) {
            assert!(error.starts_with(&format!("[legacy-v2-imports] {SDK_ROOT}:{line}:")));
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
                check(&path, &fs::read_to_string(file).unwrap(), &mut errors).unwrap();
            }
        }
        errors.sort();
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }
}
