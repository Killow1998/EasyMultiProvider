//! 逐文件检查 Rust token，宏参数、生命周期和外部块适用同一规则。
//! 每个 `emp_modules` 后必须是 `::` 加许可名称，或仅含许可名称的导入组。
//! MODULE_FILES 额外允许 Module，旧实现和 LEGACY_FILES 整文件豁免。
//! SDK 的 legacy_v2 实现之外，禁止 legacy_v2、经 crate/self/super 引用的旧根名称及相对根通配导入。
//! SDK lib.rs 中的旧根名称只允许出现在登记的模块声明和重导出里；局部变量或参数同名也报错，请改名。
//! 导入组的每个成员必须是完整路径：名称、`名称 as 别名`，或以 `::` 连接的路径（可以 `{...}` 或 `*` 结尾），多余 token 报错。
//! 使用显式路径和命名导入，保留 SDK 根的登记模块声明和重导出。检查不跟踪名称绑定或生成的代码。

use super::Result;
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::ext::IdentExt as _;

const SDK_SRC: &str = "crates/emp-modules/src/";
const API3: &[&str] = &[
    "aggregate_plan",
    "decision_plan",
    "gateway_plan",
    "handshake",
    "manifest",
    "peer",
    "reply_object",
    "team_hooks",
    "team_host",
];
const SDK_EXPORTS: &str = "Command , GatewayIdentity , Module , aggregate , decision , gateway , team , worker , workspace ,";
const MODULE_FILES: &[&str] = &[
    "crates/emp-app/src/app.rs",
    "crates/emp-app/src/modules/aggregate.rs",
    "crates/emp-app/src/modules/decision.rs",
    "crates/emp-app/src/modules/gateway.rs",
    "crates/emp-app/src/modules/planner.rs",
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
    let team = path == "crates/emp-app/src/modules/team.rs"
        || path.starts_with("crates/emp-app/src/modules/team/");
    if !path.ends_with(".rs")
        || path.starts_with("crates/emp-app/src/modules/legacy_v2/")
        || path.starts_with("crates/emp-modules/src/legacy_v2/")
        || LEGACY_FILES.contains(&path)
        || !(sdk || source.contains("emp_modules") || team && source.contains("legacy_v2"))
    {
        return Ok(());
    }
    let stream: TokenStream = source.parse().map_err(|error| format!("{path}: {error}"))?;
    let mut lines = BTreeSet::new();
    scan(stream, path, team, None, &mut lines);
    let guidance = if team {
        "Team 宿主不得依赖 crate::modules::legacy_v2，SDK 导入须使用明确的许可名称"
    } else {
        "使用明确的 SDK 许可名称，如 emp_modules::manifest 或 use emp_modules::{manifest, peer}。SDK 内使用显式命名导入，旧根名称仅可用于登记重导出"
    };
    errors.extend(
        lines
            .into_iter()
            .map(|line| format!("[legacy-v2-imports] {path}:{line}: {guidance}")),
    );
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
                [name, rest @ ..] => api3_name(name, module_allowed) && path_rest(rest),
                _ => false,
            })
        }
        [name, ..] => api3_name(name, module_allowed),
        _ => false,
    }
}

/// 名称之后的部分：空、`as 别名`，或 `::` 接下一段（名称、末尾的 `{...}` 或 `*`）。
fn path_rest(tokens: &[TokenTree]) -> bool {
    match tokens {
        [] => true,
        [TokenTree::Ident(keyword), TokenTree::Ident(_)] => keyword == "as",
        _ => match path_tail(tokens) {
            Some([TokenTree::Ident(_), rest @ ..]) => path_rest(rest),
            Some([TokenTree::Group(group)]) => group.delimiter() == Delimiter::Brace,
            Some([star]) => punct(star, '*'),
            _ => false,
        },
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

fn scan(
    stream: TokenStream,
    file: &str,
    team: bool,
    scope: Option<Delimiter>,
    lines: &mut BTreeSet<usize>,
) {
    let tokens: Vec<_> = stream.into_iter().collect();
    let root = file.strip_prefix(SDK_SRC) == Some("lib.rs");
    let sdk = file.starts_with(SDK_SRC);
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
            scan(group.stream(), file, team, Some(group.delimiter()), lines);
        } else if let TokenTree::Ident(name) = token {
            let word = name.unraw().to_string();
            let rest = &tokens[index..];
            let tail = path_tail(rest);
            let denied = match word.as_str() {
                "emp_modules" => {
                    !tail.is_some_and(|tail| allowed_path(tail, MODULE_FILES.contains(&file)))
                }
                "legacy_v2" => sdk || team,
                "crate" | "self" | "super" => sdk && tail.is_some_and(sdk_relative),
                _ => root && registered(&word),
            };
            if denied {
                lines.insert(name.span().start().line);
            }
        }
    }
}
