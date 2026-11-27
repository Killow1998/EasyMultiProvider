use super::Result;
use std::collections::BTreeSet;
use syn::{
    ext::IdentExt as _,
    visit::{self, Visit},
};

const APP: &str = "crates/emp-app/src/";
const LEGACY: &str = "modules/legacy_v2/";
const POLICY: &str = "modules/legacy_v2/policy/v2_team.rs";

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) -> Result {
    let Some(file) = path.strip_prefix(APP) else {
        return Ok(());
    };
    if file.starts_with("modules/legacy_v2/team/")
        || file == POLICY
        || !file.ends_with(".rs")
        || !source.contains("team")
    {
        return Ok(());
    }
    let mut module: Vec<_> = file.trim_end_matches(".rs").split('/').collect();
    if module.last() == Some(&"mod") {
        module.pop();
    }
    let syntax = syn::parse_file(source).map_err(|error| format!("{path}: {error}"))?;
    let mut uses = LegacyTeamUses {
        module: module.into_iter().map(str::to_owned).collect(),
        lines: BTreeSet::new(),
    };
    uses.visit_file(&syntax);
    errors.extend(uses.lines.into_iter().map(|line| {
        format!(
            "[legacy-team-boundary] {path}:{line}: 通过 legacy_policy 的 API2 入口访问旧版 Team"
        )
    }));
    Ok(())
}

struct LegacyTeamUses {
    module: Vec<String>,
    lines: BTreeSet<usize>,
}

impl LegacyTeamUses {
    fn use_tree(&mut self, mut parents: Vec<String>, tree: &syn::UseTree) {
        let name = match tree {
            syn::UseTree::Path(path) => {
                parents.push(path.ident.unraw().to_string());
                self.path(&parents, &path.ident);
                self.use_tree(parents, &path.tree);
                return;
            }
            syn::UseTree::Name(name) => &name.ident,
            syn::UseTree::Rename(rename) => &rename.ident,
            syn::UseTree::Group(group) => {
                for item in &group.items {
                    self.use_tree(parents.clone(), item);
                }
                return;
            }
            syn::UseTree::Glob(_) => return,
        };
        parents.push(name.unraw().to_string());
        self.path(&parents, name);
    }

    fn path(&mut self, parts: &[String], name: &syn::Ident) {
        if name.unraw() != "team" {
            return;
        }
        let mut resolved = self.module.clone();
        for part in parts {
            match part.as_str() {
                "crate" => resolved.clear(),
                "self" => {}
                "super" => {
                    resolved.pop();
                }
                _ => resolved.push(part.clone()),
            }
        }
        if resolved.join("/") == format!("{LEGACY}team")
            || parts.windows(2).any(|pair| pair == ["legacy_v2", "team"])
        {
            self.lines.insert(name.span().start().line);
        }
    }
}

impl<'ast> Visit<'ast> for LegacyTeamUses {
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.use_tree(Vec::new(), &item.tree);
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let mut parts = Vec::new();
        for segment in &path.segments {
            parts.push(segment.ident.unraw().to_string());
            self.path(&parts, &segment.ident);
        }
        visit::visit_path(self, path);
    }

    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        self.module.push(item.ident.unraw().to_string());
        visit::visit_item_mod(self, item);
        self.module.pop();
    }

    fn visit_expr_field(&mut self, field: &'ast syn::ExprField) {
        if let syn::Member::Named(name) = &field.member
            && name.unraw() == "legacy_team_state"
        {
            self.lines.insert(name.span().start().line);
        }
        visit::visit_expr_field(self, field);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_api2_policy_can_use_legacy_team_directly() {
        let source = r#"
use crate::modules::{legacy_v2::{team as api2}, team::Profile};
use super::super::team::TeamState;
fn budget() {
    crate::modules::legacy_v2::team::access();
    state.backend.team.legacy_team_state.use_budget();
    crate::modules::legacy_policy(state).check_legacy_route();
}
"#;
        let mut errors = Vec::new();
        check(&format!("{APP}{POLICY}"), source, &mut errors).unwrap();
        check(&format!("{APP}{LEGACY}team/access.rs"), source, &mut errors).unwrap();
        assert!(errors.is_empty(), "{errors:?}");
        let path = format!("{APP}{LEGACY}policy/other.rs");
        check(&path, source, &mut errors).unwrap();
        assert_eq!(errors.len(), 4, "{errors:?}");
        for (error, line) in errors.iter().zip([2, 3, 5, 6]) {
            assert!(error.contains(&format!("{path}:{line}:")), "{error}");
        }
    }
}
