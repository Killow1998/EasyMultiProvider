use regex::Regex;
use std::sync::LazyLock;

static FACTORY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bwindow\s*\[[^\]]*factory[^\]]*\]").expect("factory pattern")
});
static LOADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)/assets/module-(?:(?:aero|aggregate|decision|gateway|team)\.js|\$\{|['"`])|\bimport\s*\([^)]*\b(?:panel|moduleAsset)\b|\bscript\s*\.\s*src\s*=[^;\n]*\b(?:panel|moduleAsset)\b"#,
    )
    .expect("module script loading pattern")
});
static MODULE_ID_BRANCH: LazyLock<Regex> = LazyLock::new(|| {
    let id = r#"['"](?:aggregate|aero|decision|gateway|team)['"]"#;
    let field = r"\b(?:moduleId|module|row(?:\?\.|\.)id)\b";
    Regex::new(&format!(
        r"(?:{field}\s*[!=]==?\s*{id}|{id}\s*[!=]==?\s*{field}|\bmoduleSettings\.(?:rowFor|active|configurable)\(\s*{id}\s*\))"
    ))
    .expect("module ID branch")
});

pub(super) fn check(path: &str, source: &str, errors: &mut Vec<String>) {
    let Some(file) = path.strip_prefix("crates/emp-app/web/") else {
        return;
    };
    if file.starts_with("legacy-v2/")
        || !(file.ends_with(".js") || file.ends_with(".mjs") || file.ends_with(".html"))
    {
        return;
    }
    let loads = LOADER
        .find_iter(source)
        .filter(|_| file != "module-panel.js");
    let boundaries = FACTORY.find_iter(source).chain(loads).map(|found| {
        (
            found,
            "通过 <emp-module-panel> 打开模组面板，旧 factory 只允许在 web/legacy-v2/",
        )
    });
    let branches = MODULE_ID_BRANCH
        .find_iter(source)
        .map(|found| (found, "根据模组声明或操作结果驱动宿主行为"));
    for (found, hint) in boundaries.chain(branches) {
        let line = source[..found.start()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        errors.push(format!("[module-panel-boundary] {path}:{line}: {hint}"));
    }
}

static CONFIG_COPY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bcloneState\s*\(").expect("whole config clone call"));

pub(super) fn whole_config_draft(path: &str, source: &str, errors: &mut Vec<String>) {
    if !path.starts_with("crates/emp-app/web/") {
        return;
    }
    for found in CONFIG_COPY.find_iter(source) {
        let line = source[..found.start()]
            .bytes()
            .filter(|byte| *byte == b'\n')
            .count()
            + 1;
        errors.push(format!(
            "[whole-config-draft] {path}:{line}: 渲染时通过 draftFor 绑定整份配置草稿"
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn whole_config_copy_calls_are_rejected_in_host_views() {
        let mut errors = Vec::new();
        whole_config_draft(
            "crates/emp-app/web/legacy-v2/panel.js",
            "const copy = draft.copy();\nconst stale = cloneState ();",
            &mut errors,
        );
        assert_eq!(errors.len(), 1);
        assert!(
            errors[0].contains("[whole-config-draft] crates/emp-app/web/legacy-v2/panel.js:2:")
        );
    }

    #[test]
    fn whole_config_draft_allows_the_frozen_factory_property_and_external_calls() {
        let mut errors = Vec::new();
        whole_config_draft(
            "crates/emp-app/web/legacy-v2/panel.js",
            "const context = {cloneState: () => draft.copy()};",
            &mut errors,
        );
        whole_config_draft(
            "crates/emp-mod-aggregate/web/aggregate-settings.js",
            "const stale = cloneState();",
            &mut errors,
        );
        assert!(errors.is_empty(), "{errors:?}");
    }
}
