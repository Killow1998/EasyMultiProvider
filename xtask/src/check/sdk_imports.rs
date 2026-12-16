//! 逐文件检查 Rust token，宏参数、生命周期和外部块适用同一规则。
//! 每个 `emp_modules` 后必须是 `::` 加 SDK 公开名称，或仅含公开名称的导入组；别名、通配导入和未知名称报错。
//! 导入组的每个成员必须是完整路径：名称、`名称 as 别名`，或以 `::` 连接的路径（可以 `{...}` 或 `*` 结尾），多余 token 报错。
//! 旧协议已从 Core 和 SDK 删除，任何 Rust 源码都不得再出现 `legacy_v2` 名称。检查不跟踪名称绑定或生成的代码。

use super::Result;
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::ext::IdentExt as _;

const PUBLIC: &[&str] = &[
    "Module",
    "aggregate_plan",
    "decision_plan",
    "gateway_plan",
    "handshake",
    "manifest",
    "peer",
    "reply_object",
    "team_hooks",
    "team_host",
    "workspace",
];

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    if !path.ends_with(".rs") || !(source.contains("emp_modules") || source.contains("legacy_v2")) {
        return Ok(());
    }
    let stream: TokenStream = source.parse().map_err(|error| format!("{path}: {error}"))?;
    let mut lines = BTreeSet::new();
    scan(stream, &mut lines);
    errors.extend(lines.into_iter().map(|line| {
        format!(
            "[sdk-imports] {path}:{line}: 使用明确的 SDK 公开名称，如 emp_modules::manifest 或 use emp_modules::{{manifest, peer}}；旧协议 legacy_v2 已删除"
        )
    }));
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

fn public_name(token: &TokenTree) -> bool {
    matches!(token, TokenTree::Ident(name) if PUBLIC.contains(&name.unraw().to_string().as_str()))
}

fn allowed_path(tokens: &[TokenTree]) -> bool {
    match tokens {
        [TokenTree::Group(group), ..] if group.delimiter() == Delimiter::Brace => {
            let tokens: Vec<_> = group.stream().into_iter().collect();
            members(&tokens).all(|member| match member {
                [name, rest @ ..] => public_name(name) && path_rest(rest),
                _ => false,
            })
        }
        [name, ..] => public_name(name),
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

fn scan(stream: TokenStream, lines: &mut BTreeSet<usize>) {
    let tokens: Vec<_> = stream.into_iter().collect();
    for (index, token) in tokens.iter().enumerate() {
        match token {
            TokenTree::Group(group) => scan(group.stream(), lines),
            TokenTree::Ident(name) => {
                let denied = match name.unraw().to_string().as_str() {
                    "emp_modules" => !path_tail(&tokens[index + 1..]).is_some_and(allowed_path),
                    "legacy_v2" => true,
                    _ => false,
                };
                if denied {
                    lines.insert(name.span().start().line);
                }
            }
            _ => {}
        }
    }
}
