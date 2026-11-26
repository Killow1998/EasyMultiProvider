//! 逐文件检查 Rust token，宏参数、生命周期和外部块适用同一规则。
//! 每个 `emp_modules` 后必须是 `::` 加许可名称，或仅含许可名称的导入组。
//! MODULE_FILES 额外允许 Module，旧实现和 LEGACY_FILES 整文件豁免。
//! SDK 的 legacy_v2 实现之外，禁止 legacy_v2、经 crate/self/super 引用的旧根名称及相对根通配导入。
//! SDK lib.rs 中的旧根名称只允许用于登记重导出，普通函数的具名参数及作为整个函数体的单名参数引用除外。
//! 使用显式路径和命名导入，保留 SDK 根的登记模块声明和重导出。检查不跟踪名称绑定或生成的代码。

use super::Result;
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::ext::IdentExt as _;

const SDK_SRC: &str = "crates/emp-modules/src/";
const API3: &[&str] = &["handshake", "manifest", "peer", "reply_object"];
const SDK_EXPORTS: &str = "Command , GatewayIdentity , Module , aggregate , decision , gateway , team , worker , workspace ,";
const MODULE_FILES: &[&str] = &[
    "crates/emp-app/src/app.rs",
    "crates/emp-app/src/modules/registry.rs",
    "crates/emp-app/src/server/http/modules.rs",
    "crates/emp-app/src/services/configuration/publication.rs",
    "crates/emp-app/src/services/modules.rs",
    "crates/emp-app/src/services/modules/packages.rs",
];
const LEGACY_FILES: &[&str] = &[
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
    "xtask/src/package.rs",
    "xtask/src/release.rs",
    "xtask/src/smoke.rs",
];

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    let sdk = path.starts_with(SDK_SRC);
    if !path.ends_with(".rs")
        || path.starts_with("crates/emp-app/src/modules/legacy_v2/")
        || path.starts_with("crates/emp-modules/src/legacy_v2/")
        || LEGACY_FILES.contains(&path)
        || !sdk && !source.contains("emp_modules")
    {
        return Ok(());
    }
    let stream: TokenStream = source.parse().map_err(|error| format!("{path}: {error}"))?;
    let mut lines = BTreeSet::new();
    scan(stream, path, None, &mut lines);
    errors.extend(lines.into_iter().map(|line| format!(
        "[legacy-v2-imports] {path}:{line}: 使用明确的 SDK 许可名称，如 emp_modules::manifest 或 use emp_modules::{{manifest, peer}}。SDK 内使用显式命名导入，旧根名称仅可用于登记重导出"
    )));
    Ok(())
}

fn punct(token: &TokenTree, character: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == character)
}

fn path_tail(tokens: &[TokenTree]) -> Option<&[TokenTree]> {
    match tokens {
        [TokenTree::Punct(first), second, rest @ ..]
            if first.as_char() == ':'
                && first.spacing() == Spacing::Joint
                && punct(second, ':') =>
        {
            Some(rest)
        }
        _ => None,
    }
}

fn members(tokens: &[TokenTree]) -> impl Iterator<Item = &[TokenTree]> {
    let tokens = match tokens.split_last() {
        Some((last, rest)) if punct(last, ',') => rest,
        _ => tokens,
    };
    tokens.split(|token| punct(token, ','))
}

fn api3_name(token: &TokenTree, module_allowed: bool) -> bool {
    matches!(token, TokenTree::Ident(name)
        if API3.contains(&name.unraw().to_string().as_str()) || module_allowed && name.unraw() == "Module")
}

fn allowed_path(tokens: &[TokenTree], module_allowed: bool) -> bool {
    match tokens {
        [TokenTree::Group(group), ..] if group.delimiter() == Delimiter::Brace => {
            let tokens: Vec<_> = group.stream().into_iter().collect();
            members(&tokens).all(|member| match member {
                [name, rest @ ..] => api3_name(name, module_allowed)
                    && (rest.is_empty() || path_tail(rest).is_some_and(|tail| !tail.is_empty())
                        || matches!(rest, [TokenTree::Ident(keyword), TokenTree::Ident(_)] if keyword == "as")),
                _ => false,
            })
        }
        [name, ..] => api3_name(name, module_allowed),
        _ => false,
    }
}

fn registered(name: &str) -> bool {
    SDK_EXPORTS.split_whitespace().any(|export| export == name)
}

fn sdk_relative(tokens: &[TokenTree]) -> bool {
    match tokens {
        [TokenTree::Ident(name), ..] => registered(&name.unraw().to_string()),
        [TokenTree::Group(group), ..] if group.delimiter() == Delimiter::Brace => {
            let tokens: Vec<_> = group.stream().into_iter().collect();
            members(&tokens).any(sdk_relative)
        }
        [star, ..] => punct(star, '*'),
        _ => false,
    }
}

fn registered_statement(tokens: &[TokenTree]) -> Option<usize> {
    let end = tokens.iter().take(7).position(|token| punct(token, ';'))?;
    let statement: TokenStream = tokens[..end].iter().cloned().collect();
    let declaration = statement.to_string();
    (declaration == "pub mod legacy_v2"
        || declaration == format!("pub use legacy_v2 :: {{ {SDK_EXPORTS} }}"))
    .then_some(end + 1)
}

fn scan(stream: TokenStream, file: &str, scope: Option<Delimiter>, lines: &mut BTreeSet<usize>) {
    let tokens: Vec<_> = stream.into_iter().collect();
    let root = file.strip_prefix(SDK_SRC) == Some("lib.rs");
    let sdk = file.starts_with(SDK_SRC);
    let mut function = false;
    let mut index = 0;
    while let Some(token) = tokens.get(index) {
        if root
            && scope.is_none()
            && let Some(skip) = registered_statement(&tokens[index..])
        {
            index += skip;
            continue;
        }
        index += 1;
        if let TokenTree::Group(group) = token {
            let scope = if function {
                group.delimiter()
            } else {
                Delimiter::None
            };
            function &= scope != Delimiter::Brace;
            scan(group.stream(), file, Some(scope), lines);
        } else if let TokenTree::Ident(name) = token {
            let word = name.unraw().to_string();
            let rest = &tokens[index..];
            let tail = path_tail(rest);
            function |= root && scope.is_none() && word == "fn";
            let denied = match word.as_str() {
                "emp_modules" => {
                    !tail.is_some_and(|tail| allowed_path(tail, MODULE_FILES.contains(&file)))
                }
                "legacy_v2" => sdk,
                "crate" | "self" | "super" => sdk && tail.is_some_and(sdk_relative),
                _ => {
                    root && registered(&word)
                        && !(word.as_bytes()[0].is_ascii_lowercase()
                            && match (scope, rest) {
                                (Some(Delimiter::Parenthesis), [colon, ..]) => {
                                    punct(colon, ':') && tail.is_none()
                                }
                                (Some(Delimiter::Brace), []) => tokens.len() == 1,
                                _ => false,
                            })
                }
            };
            if denied {
                lines.insert(name.span().start().line);
            }
        } else if punct(token, ';') {
            function = false;
        }
    }
}
