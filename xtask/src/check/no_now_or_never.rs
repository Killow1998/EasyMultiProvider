//! Production Rust sources under `crates/` must not call or take a reference to
//! `now_or_never`. Tokio can defer an already-ready future when the task runs out
//! of cooperative budget, so synchronous decisions must read the state directly.
//! Tests are exempt. The rule matches method and path names in source, including
//! call syntax in macro inputs, without type resolution or macro expansion.

use super::{Result, test_scope::TestScopes};
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use syn::{
    ext::IdentExt as _,
    visit::{self, Visit},
};

pub(super) fn check(
    path: &str,
    source: &str,
    scopes: &TestScopes,
    errors: &mut Vec<String>,
) -> Result {
    if !path.starts_with("crates/")
        || !path.ends_with(".rs")
        || scopes.entire_file()
        || !source.contains("now_or_never")
    {
        return Ok(());
    }
    let syntax = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    Calls {
        path,
        scopes,
        errors,
    }
    .visit_file(&syntax);
    Ok(())
}

struct Calls<'a> {
    path: &'a str,
    scopes: &'a TestScopes,
    errors: &'a mut Vec<String>,
}

impl Calls<'_> {
    fn check_name(&mut self, name: &syn::Ident) {
        let line = name.span().start().line;
        if name.unraw() == "now_or_never" && !self.scopes.contains(line) {
            let path = self.path;
            self.errors.push(format!(
                "[no-now-or-never] {path}:{line}: 协作预算耗尽时 now_or_never 会返回 None，不能用来做同步状态判定，应直接读取状态"
            ));
        }
    }

    fn macro_tokens(&mut self, tokens: TokenStream) {
        let mut tokens = tokens.into_iter().peekable();
        let mut member = false;
        while let Some(token) = tokens.next() {
            match &token {
                TokenTree::Ident(name)
                    if member
                        || matches!(tokens.peek(), Some(TokenTree::Group(args)) if args.delimiter() == Delimiter::Parenthesis) =>
                {
                    self.check_name(name);
                }
                TokenTree::Group(group) => self.macro_tokens(group.stream()),
                _ => {}
            }
            member =
                matches!(token, TokenTree::Punct(punct) if matches!(punct.as_char(), '.' | ':'));
        }
    }
}

impl<'ast> Visit<'ast> for Calls<'_> {
    fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
        self.check_name(&call.method);
        visit::visit_expr_method_call(self, call);
    }

    fn visit_expr_path(&mut self, expr: &'ast syn::ExprPath) {
        if let Some(segment) = expr.path.segments.last() {
            self.check_name(&segment.ident);
        }
        visit::visit_expr_path(self, expr);
    }

    fn visit_macro(&mut self, invocation: &'ast syn::Macro) {
        self.macro_tokens(invocation.tokens.clone());
    }
}

#[test]
fn rejects_polling_a_future_in_production() {
    let path = "crates/emp-app/src/modules/probe.rs";
    let source = r#"
fn probe() {
    let _ = signal.cancelled().now_or_never();
    let _ = FutureExt::now_or_never(future);
    assert!(signal.cancelled().r#now_or_never().is_some());
}
"#;
    let scopes = super::test_scope::tests::fixture(path, source);
    let mut errors = Vec::new();
    check(path, source, &scopes, &mut errors).unwrap();
    assert_eq!(errors.len(), 3, "{errors:?}");
    for (line, error) in (3..=5).zip(errors) {
        assert!(error.starts_with(&format!("[no-now-or-never] {path}:{line}:")));
    }
}

#[test]
fn allows_reading_state_and_polling_futures_in_tests() {
    let path = "crates/emp-app/src/modules/probe.rs";
    let source = r#"
fn probe() -> bool { signal.cause().is_some() }
const EXAMPLE: &str = "future.now_or_never()";

#[cfg(test)]
mod tests {
    #[test]
    fn fixture() { assert!(future.now_or_never().is_some()); }
}
"#;
    let mut errors = Vec::new();
    let scopes = super::test_scope::tests::fixture(path, source);
    check(path, source, &scopes, &mut errors).unwrap();

    let source = r#"
fn probe() -> bool { signal.cause().is_some() }

#[::core::prelude::v1::test]
fn full_path() { assert!(future.now_or_never().is_some()); }

#[tokio::test]
async fn runtime() { assert!(future.now_or_never().is_some()); }
"#;
    let scopes = super::test_scope::tests::fixture(path, source);
    check(path, source, &scopes, &mut errors).unwrap();

    let path = "crates/emp-app/tests/probe.rs";
    let source = "fn fixture() { future.now_or_never(); }";
    let scopes = super::test_scope::tests::fixture(path, source);
    check(path, source, &scopes, &mut errors).unwrap();
    assert!(errors.is_empty(), "{errors:?}");
}
